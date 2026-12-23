// SPDX-License-Identifier: GPL-2.0-or-later
//! Passing a USB device on the host through to the guest (Linux, through
//! usbfs). The device is taken from its host drivers while the VM runs.
//!
//! Control transfers run synchronously; bulk and interrupt transfers are
//! submitted as URBs and answered NAK until a reaper thread collects them,
//! so a keyboard waiting for a key doesn't hold up the guest.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use innkeep_core::usb::{Kick, Setup, Speed, Transfer, UsbDevice};

const fn ioc(dir: u32, nr: u32, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u32) << 16) | ((b'U' as u32) << 8) | nr) as libc::c_ulong
}
const W: u32 = 1;
const R: u32 = 2;

#[repr(C)]
struct CtrlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut libc::c_void,
}

#[repr(C)]
struct SetInterface {
    interface: u32,
    altsetting: u32,
}

#[repr(C)]
struct Urb {
    kind: u8,
    endpoint: u8,
    status: i32,
    flags: u32,
    buffer: *mut libc::c_void,
    buffer_length: i32,
    actual_length: i32,
    start_frame: i32,
    number_of_packets: i32,
    error_count: i32,
    signr: u32,
    usercontext: *mut libc::c_void,
}

#[repr(C)]
struct DisconnectClaim {
    interface: u32,
    flags: u32,
    driver: [u8; 256],
}

const CONTROL: libc::c_ulong = ioc(R | W, 0, std::mem::size_of::<CtrlTransfer>());
const SETINTERFACE: libc::c_ulong = ioc(R, 4, std::mem::size_of::<SetInterface>());
const SETCONFIGURATION: libc::c_ulong = ioc(R, 5, 4);
const SUBMITURB: libc::c_ulong = ioc(R, 10, std::mem::size_of::<Urb>());
const DISCARDURB: libc::c_ulong = ioc(0, 11, 0);
const REAPURBNDELAY: libc::c_ulong = ioc(W, 13, std::mem::size_of::<*mut Urb>());
const RELEASEINTERFACE: libc::c_ulong = ioc(R, 16, 4);
const CLEAR_HALT: libc::c_ulong = ioc(R, 21, 4);
const DISCONNECT_CLAIM: libc::c_ulong = ioc(R, 27, std::mem::size_of::<DisconnectClaim>());
/// Claim even if a driver is bound: disconnect it first.
const DISCONNECT_CLAIM_EXCEPT_DRIVER: u32 = 0x02;

const URB_TYPE_INTERRUPT: u8 = 1;
const URB_TYPE_BULK: u8 = 3;
const CONTROL_TIMEOUT_MS: u32 = 5000;

/// A host device to pass through, as the user names it.
pub fn find(spec: &str) -> Result<PathBuf, String> {
    let root = Path::new("/sys/bus/usb/devices");
    let entries = std::fs::read_dir(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let read = |dir: &Path, f: &str| {
        std::fs::read_to_string(dir.join(f))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    let mut matches = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        // Interfaces are named like 1-1:1.0; devices have no colon.
        if name.contains(':') || name.starts_with("usb") {
            continue;
        }
        let dir = e.path();
        let id = format!("{}:{}", read(&dir, "idVendor"), read(&dir, "idProduct"));
        if name == spec || id.eq_ignore_ascii_case(spec) {
            matches.push(dir);
        }
    }
    match matches.len() {
        0 => Err(format!(
            "no USB device `{spec}` (give VENDOR:PRODUCT as lsusb shows it, or the bus-port name under /sys/bus/usb/devices)"
        )),
        1 => Ok(matches.remove(0)),
        _ => Err(format!(
            "several USB devices match `{spec}`; name one by bus-port: {}",
            matches
                .iter()
                .map(|m| m.file_name().unwrap_or_default().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

enum EpState {
    Idle,
    InFlight,
    Done(Result<Vec<u8>, i32>),
}

struct Pending {
    urb: Urb,
    buf: Vec<u8>,
    endpoint: u8,
}

// SAFETY: the raw pointers in `urb` point into `buf`, which the Pending
// owns; it moves between threads only as a whole, under the lock.
unsafe impl Send for Pending {}

struct Shared {
    endpoints: HashMap<u8, EpState>,
    /// Submitted URBs by address (boxed, so the kernel's pointer stays put).
    pending: HashMap<usize, Box<Pending>>,
    kick: Option<Kick>,
}

pub struct HostDevice {
    file: Arc<File>,
    name: String,
    speed: Speed,
    /// Endpoint address -> URB type.
    ep_types: HashMap<u8, u8>,
    interfaces: Vec<u8>,
    shared: Arc<Mutex<Shared>>,
    config: u8,
}

impl HostDevice {
    pub fn open(sysfs: &Path) -> Result<Self, String> {
        let read = |f: &str| {
            std::fs::read_to_string(sysfs.join(f))
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let bus: u32 = read("busnum")
            .parse()
            .map_err(|_| "no bus number".to_string())?;
        let dev: u32 = read("devnum")
            .parse()
            .map_err(|_| "no device number".to_string())?;
        let node = format!("/dev/bus/usb/{bus:03}/{dev:03}");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&node)
            .map_err(|e| format!("{node}: {e} (you need write access to it, e.g. a udev rule)"))?;
        let speed = match read("speed").as_str() {
            "1.5" => Speed::Low,
            "12" => Speed::Full,
            "480" => Speed::High,
            _ => Speed::Super,
        };
        let product = read("product");
        let name = format!(
            "host device {}:{} {}",
            read("idVendor"),
            read("idProduct"),
            if product.is_empty() { "" } else { &product }
        );
        let config: u8 = read("bConfigurationValue").parse().unwrap_or(1);
        let descriptors = std::fs::read(sysfs.join("descriptors")).unwrap_or_default();
        let (ep_types, interfaces) = parse_descriptors(&descriptors);
        let shared = Arc::new(Mutex::new(Shared {
            endpoints: HashMap::new(),
            pending: HashMap::new(),
            kick: None,
        }));
        let me = Self {
            file: Arc::new(file),
            name: name.trim().to_string(),
            speed,
            ep_types,
            interfaces,
            shared,
            config,
        };
        me.claim_all()?;
        me.start_reaper();
        Ok(me)
    }

    fn ioctl<T>(&self, req: libc::c_ulong, arg: *mut T) -> std::io::Result<i32> {
        // SAFETY: each request is paired with the argument type its
        // kernel definition expects, and `arg` lives for the call.
        let r = unsafe { libc::ioctl(self.file.as_raw_fd(), req as _, arg) };
        if r < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(r)
        }
    }

    fn claim_all(&self) -> Result<(), String> {
        for &i in &self.interfaces {
            let mut c = DisconnectClaim {
                interface: u32::from(i),
                flags: DISCONNECT_CLAIM_EXCEPT_DRIVER,
                driver: [0; 256],
            };
            // "Except driver usbfs": take it from anyone but ourselves.
            c.driver[..5].copy_from_slice(b"usbfs");
            self.ioctl(DISCONNECT_CLAIM, &mut c)
                .map_err(|e| format!("cannot claim interface {i} of the {}: {e}", self.name))?;
        }
        Ok(())
    }

    fn release_all(&self) {
        for &i in &self.interfaces {
            let mut n = u32::from(i);
            let _ = self.ioctl(RELEASEINTERFACE, &mut n);
        }
    }

    fn start_reaper(&self) {
        let file = Arc::clone(&self.file);
        let shared = Arc::downgrade(&self.shared);
        std::thread::Builder::new()
            .name("usb-host".into())
            .spawn(move || loop {
                let mut pfd = libc::pollfd {
                    fd: file.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // SAFETY: one valid pollfd.
                let r = unsafe { libc::poll(&mut pfd, 1, 200) };
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                if r < 0 || pfd.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                    if pfd.revents & libc::POLLHUP != 0 {
                        eprintln!("[innkeep] USB host device unplugged");
                        return;
                    }
                    continue;
                }
                let mut kicked = false;
                loop {
                    let mut urb: *mut Urb = std::ptr::null_mut();
                    // SAFETY: the kernel writes back a pointer we submitted.
                    let r = unsafe { libc::ioctl(file.as_raw_fd(), REAPURBNDELAY as _, &mut urb) };
                    if r < 0 || urb.is_null() {
                        break;
                    }
                    let mut s = shared.lock().expect("usb host lock");
                    if let Some(p) = s.pending.remove(&(urb as usize)) {
                        let result = if p.urb.status == 0 {
                            let n = (p.urb.actual_length.max(0) as usize).min(p.buf.len());
                            Ok(p.buf[..n].to_vec())
                        } else {
                            Err(p.urb.status)
                        };
                        // A discarded URB (port reset) leaves nothing behind.
                        if p.urb.status != -libc::ENOENT && p.urb.status != -libc::ECONNRESET {
                            s.endpoints.insert(p.endpoint, EpState::Done(result));
                            kicked = true;
                        } else {
                            s.endpoints.insert(p.endpoint, EpState::Idle);
                        }
                    }
                }
                if kicked {
                    let k = shared.lock().expect("usb host lock").kick.clone();
                    if let Some(k) = k {
                        k();
                    }
                }
            })
            .expect("usb host thread");
    }

    /// Bulk/interrupt transfer on `endpoint` (with the direction bit).
    fn transfer(&mut self, endpoint: u8, len: usize, out: Option<&[u8]>) -> Transfer {
        let Some(&kind) = self.ep_types.get(&endpoint) else {
            return Transfer::Stall;
        };
        let mut s = self.shared.lock().expect("usb host lock");
        match s.endpoints.remove(&endpoint).unwrap_or(EpState::Idle) {
            EpState::InFlight => {
                s.endpoints.insert(endpoint, EpState::InFlight);
                Transfer::Nak
            }
            EpState::Done(Ok(data)) => {
                if out.is_some() {
                    return Transfer::Done(data.len());
                }
                // Data for an IN TD; the caller copies from `last_in`.
                s.endpoints.insert(endpoint, EpState::Done(Ok(data)));
                Transfer::Done(0)
            }
            EpState::Done(Err(status)) => {
                if status == -libc::EPIPE {
                    Transfer::Stall
                } else {
                    // Errors other than a stall: report nothing moved.
                    Transfer::Done(0)
                }
            }
            EpState::Idle => {
                let mut buf = match out {
                    Some(d) => d.to_vec(),
                    None => vec![0u8; len],
                };
                let mut p = Box::new(Pending {
                    urb: Urb {
                        kind,
                        endpoint,
                        status: 0,
                        flags: 0,
                        buffer: buf.as_mut_ptr().cast(),
                        buffer_length: buf.len() as i32,
                        actual_length: 0,
                        start_frame: 0,
                        number_of_packets: 0,
                        error_count: 0,
                        signr: 0,
                        usercontext: std::ptr::null_mut(),
                    },
                    buf,
                    endpoint,
                });
                // The Vec's heap buffer doesn't move when the Box is
                // stored, so the pointer above stays valid.
                let ptr: *mut Urb = &mut p.urb;
                s.pending.insert(ptr as usize, p);
                s.endpoints.insert(endpoint, EpState::InFlight);
                drop(s);
                if let Err(e) = self.ioctl(SUBMITURB, ptr) {
                    let mut s = self.shared.lock().expect("usb host lock");
                    s.pending.remove(&(ptr as usize));
                    s.endpoints.insert(endpoint, EpState::Idle);
                    return if e.raw_os_error() == Some(libc::EPIPE) {
                        Transfer::Stall
                    } else {
                        eprintln!("[innkeep] USB transfer on endpoint {endpoint:#x} failed: {e}");
                        Transfer::Done(0)
                    };
                }
                Transfer::Nak
            }
        }
    }

    fn cancel_all(&mut self) {
        let s = self.shared.lock().expect("usb host lock");
        let ptrs: Vec<usize> = s.pending.keys().copied().collect();
        drop(s);
        for p in ptrs {
            let _ = self.ioctl(DISCARDURB, p as *mut Urb);
        }
    }
}

impl Drop for HostDevice {
    fn drop(&mut self) {
        self.cancel_all();
        self.release_all();
    }
}

/// Endpoint types (by address) and interface numbers of the active
/// configuration, from sysfs's `descriptors` file (device descriptor, then
/// the configurations).
fn parse_descriptors(d: &[u8]) -> (HashMap<u8, u8>, Vec<u8>) {
    let mut eps = HashMap::new();
    let mut ifaces = Vec::new();
    let mut i = 0;
    while i + 2 <= d.len() {
        let len = usize::from(d[i]);
        if len < 2 || i + len > d.len() {
            break;
        }
        match d[i + 1] {
            4 if len >= 9 => {
                if !ifaces.contains(&d[i + 2]) {
                    ifaces.push(d[i + 2]);
                }
            }
            5 if len >= 7 => {
                let kind = match d[i + 3] & 3 {
                    2 => Some(URB_TYPE_BULK),
                    3 => Some(URB_TYPE_INTERRUPT),
                    _ => None, // isochronous: not supported yet
                };
                if let Some(k) = kind {
                    eps.insert(d[i + 2], k);
                }
            }
            _ => {}
        }
        i += len;
    }
    (eps, ifaces)
}

impl UsbDevice for HostDevice {
    fn speed(&self) -> Speed {
        self.speed
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    fn set_kick(&mut self, kick: Kick) {
        self.shared.lock().expect("usb host lock").kick = Some(kick);
    }

    fn reset(&mut self) {
        self.cancel_all();
        self.shared.lock().expect("usb host lock").endpoints.clear();
    }

    fn control(&mut self, setup: &Setup, data: &mut Vec<u8>) -> Result<(), ()> {
        // Requests the host kernel must see go through its own calls.
        if setup.kind() == 0 {
            match (setup.recipient(), setup.request) {
                (0, innkeep_core::usb::SET_CONFIGURATION) => {
                    let value = setup.value as u8;
                    if value == self.config {
                        return Ok(());
                    }
                    self.release_all();
                    let mut v = u32::from(value);
                    let r = self.ioctl(SETCONFIGURATION, &mut v);
                    let _ = self.claim_all();
                    self.config = value;
                    return r.map(|_| ()).map_err(|_| ());
                }
                (1, innkeep_core::usb::SET_INTERFACE) => {
                    let mut si = SetInterface {
                        interface: u32::from(setup.index),
                        altsetting: u32::from(setup.value),
                    };
                    return self
                        .ioctl(SETINTERFACE, &mut si)
                        .map(|_| ())
                        .map_err(|_| ());
                }
                (2, innkeep_core::usb::CLEAR_FEATURE) if setup.value == 0 => {
                    let mut ep = u32::from(setup.index & 0xFF);
                    self.shared
                        .lock()
                        .expect("usb host lock")
                        .endpoints
                        .remove(&(setup.index as u8));
                    return self.ioctl(CLEAR_HALT, &mut ep).map(|_| ()).map_err(|_| ());
                }
                _ => {}
            }
        }
        if setup.is_in() {
            data.clear();
            data.resize(usize::from(setup.length), 0);
        } else {
            data.resize(usize::from(setup.length).min(data.len()), 0);
        }
        let mut c = CtrlTransfer {
            request_type: setup.request_type,
            request: setup.request,
            value: setup.value,
            index: setup.index,
            length: data.len() as u16,
            timeout: CONTROL_TIMEOUT_MS,
            data: data.as_mut_ptr().cast(),
        };
        match self.ioctl(CONTROL, &mut c) {
            Ok(n) => {
                if setup.is_in() {
                    data.truncate(n.max(0) as usize);
                }
                Ok(())
            }
            Err(_) => Err(()),
        }
    }

    fn data_in(&mut self, ep: u8, buf: &mut [u8]) -> Transfer {
        let addr = 0x80 | ep;
        match self.transfer(addr, buf.len(), None) {
            Transfer::Done(_) => {
                let mut s = self.shared.lock().expect("usb host lock");
                match s.endpoints.remove(&addr) {
                    Some(EpState::Done(Ok(data))) => {
                        let n = data.len().min(buf.len());
                        buf[..n].copy_from_slice(&data[..n]);
                        Transfer::Done(n)
                    }
                    _ => Transfer::Done(0),
                }
            }
            other => other,
        }
    }

    fn data_out(&mut self, ep: u8, data: &[u8]) -> Transfer {
        self.transfer(ep, data.len(), Some(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_the_kernel_headers() {
        // Values from <linux/usbdevice_fs.h> on 64-bit Linux.
        assert_eq!(CONTROL, 0xC018_5500);
        assert_eq!(SETINTERFACE, 0x8008_5504);
        assert_eq!(SETCONFIGURATION, 0x8004_5505);
        assert_eq!(SUBMITURB, 0x8038_550A);
        assert_eq!(DISCARDURB, 0x0000_550B);
        assert_eq!(REAPURBNDELAY, 0x4008_550D);
        assert_eq!(RELEASEINTERFACE, 0x8004_5510);
        assert_eq!(CLEAR_HALT, 0x8004_5515);
        assert_eq!(DISCONNECT_CLAIM, 0x8108_551B);
    }

    #[test]
    fn finds_endpoints_in_descriptors() {
        // Device descriptor, then a config with one interface and two
        // bulk endpoints.
        let mut d = vec![18, 1];
        d.extend([0u8; 16]);
        d.extend([9, 2, 32, 0, 1, 1, 0, 0x80, 50]);
        d.extend([9, 4, 0, 0, 2, 8, 6, 0x50, 0]);
        d.extend([7, 5, 0x81, 2, 0, 2, 0]);
        d.extend([7, 5, 0x02, 2, 0, 2, 0]);
        let (eps, ifaces) = parse_descriptors(&d);
        assert_eq!(ifaces, vec![0]);
        assert_eq!(eps.get(&0x81), Some(&URB_TYPE_BULK));
        assert_eq!(eps.get(&0x02), Some(&URB_TYPE_BULK));
    }
}
