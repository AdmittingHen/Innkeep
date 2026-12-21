// SPDX-License-Identifier: GPL-2.0-or-later
//! TAP network backend for Linux hosts.
//!
//! A TAP device is a virtual Ethernet interface on the host: frames the
//! guest sends come out of it, and frames the host sends into it reach the
//! guest. Bridge it, or route/NAT it, to put the VM on a network.
//!
//! Creating a TAP device needs `CAP_NET_ADMIN`; the usual setup is to make
//! one for your user once: `sudo ip tuntap add innkeep0 mode tap user $USER`.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;

use super::net::NetBackend;

const TUNSETIFF: libc::c_ulong = 0x4004_54CA;
const IFF_TAP: libc::c_short = 0x0002;
const IFF_NO_PI: libc::c_short = 0x1000;
const IFNAMSIZ: usize = 16;

#[repr(C)]
struct IfReq {
    name: [libc::c_char; IFNAMSIZ],
    flags: libc::c_short,
    _pad: [u8; 22],
}

pub struct Tap {
    file: File,
    name: String,
}

impl Tap {
    /// Attaches to (or creates) the TAP interface `name`.
    pub fn open(name: &str) -> io::Result<Self> {
        if name.is_empty() || name.len() >= IFNAMSIZ {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("TAP name `{name}` must be 1-15 characters"),
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/net/tun")?;
        let mut req = IfReq {
            name: [0; IFNAMSIZ],
            flags: IFF_TAP | IFF_NO_PI,
            _pad: [0; 22],
        };
        for (dst, src) in req.name.iter_mut().zip(name.bytes()) {
            *dst = src as libc::c_char;
        }
        // SAFETY: TUNSETIFF reads and writes a `struct ifreq`, which `IfReq`
        // matches in layout and size (40 bytes); the fd is open.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), TUNSETIFF as _, &mut req) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return Err(io::Error::new(
                e.kind(),
                format!(
                    "cannot attach to TAP `{name}`: {e} (create it first with \
                     `sudo ip tuntap add {name} mode tap user $USER`)"
                ),
            ));
        }
        Ok(Self {
            file,
            name: name.to_string(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// A second handle for a thread that receives frames.
    pub fn reader(&self) -> io::Result<TapReader> {
        Ok(TapReader(self.file.try_clone()?))
    }
}

impl NetBackend for Tap {
    fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        self.file.write_all(frame)
    }
}

pub struct TapReader(File);

impl TapReader {
    /// Blocks until a frame arrives; returns its length.
    pub fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ifreq_matches_kernel_layout() {
        assert_eq!(std::mem::size_of::<super::IfReq>(), 40);
    }

    #[test]
    fn rejects_bad_names() {
        assert!(super::Tap::open("").is_err());
        assert!(super::Tap::open("this-name-is-too-long").is_err());
    }
}
