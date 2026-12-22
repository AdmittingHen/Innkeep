// SPDX-License-Identifier: GPL-2.0-or-later
//! Disk images: raw files and qcow2 (growable, with backing files).
//!
//! Every disk device (virtio-blk, SATA) reads and writes through
//! [`DiskImage`], so each format works with every controller.

pub mod qcow2;

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

/// Backing chains deeper than this are refused (they're almost certainly a
/// loop, and each level costs a file handle).
pub const MAX_CHAIN: usize = 32;

/// A virtual disk. Offsets and lengths are in bytes; callers keep accesses
/// within [`DiskImage::size`].
pub trait DiskImage: Send + Sync {
    /// The disk's size as the guest sees it.
    fn size(&self) -> u64;
    fn read_only(&self) -> bool;
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()>;
    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()>;
    /// Makes completed writes durable.
    fn flush(&self) -> io::Result<()>;
    /// The format's name, for messages.
    fn format(&self) -> Format;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Raw,
    Qcow2,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::Raw => "raw",
            Format::Qcow2 => "qcow2",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "raw" => Some(Format::Raw),
            "qcow2" => Some(Format::Qcow2),
            _ => None,
        }
    }
}

/// Works out an image's format from its first bytes.
pub fn detect(path: &Path) -> io::Result<Format> {
    let mut magic = [0u8; 4];
    let mut f = File::open(path)?;
    let n = f.read(&mut magic)?;
    Ok(if n == 4 && magic == qcow2::MAGIC {
        Format::Qcow2
    } else {
        Format::Raw
    })
}

/// Opens a disk image of any supported format.
pub fn open(path: &Path, read_only: bool) -> io::Result<Box<dyn DiskImage>> {
    open_chain(path, None, read_only, 0)
}

pub(crate) fn open_chain(
    path: &Path,
    format: Option<Format>,
    read_only: bool,
    depth: usize,
) -> io::Result<Box<dyn DiskImage>> {
    if depth > MAX_CHAIN {
        return Err(invalid(format!(
            "{}: backing file chain is longer than {MAX_CHAIN} (a loop?)",
            path.display()
        )));
    }
    let detected = detect(path)?;
    let format = format.unwrap_or(detected);
    if format == Format::Raw && detected == Format::Qcow2 && depth > 0 {
        // A backing file declared raw but holding a qcow2 header: reading it
        // raw would expose the qcow2 metadata. QEMU allows this; we refuse it.
        return Err(invalid(format!(
            "{}: declared raw but is a qcow2 image",
            path.display()
        )));
    }
    match format {
        Format::Raw => Ok(Box::new(RawDisk::open(path, read_only)?)),
        Format::Qcow2 => Ok(Box::new(qcow2::Qcow2::open(path, read_only, depth)?)),
    }
}

pub(crate) fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// A raw image: guest byte N is file byte N.
pub struct RawDisk {
    file: File,
    size: u64,
    read_only: bool,
}

impl RawDisk {
    pub fn open(path: &Path, read_only: bool) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            file,
            size,
            read_only,
        })
    }
}

impl DiskImage for RawDisk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        read_at(&self.file, buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        if self.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        write_at(&self.file, buf, off)
    }

    fn flush(&self) -> io::Result<()> {
        if self.read_only {
            Ok(())
        } else {
            self.file.sync_data()
        }
    }

    fn format(&self) -> Format {
        Format::Raw
    }
}

/// Reads exactly `buf.len()` bytes at `off`; bytes past the end of the file
/// read as zeros (images may be shorter than their nominal size).
pub fn read_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = pread(f, &mut buf[done..], off + done as u64)?;
        if n == 0 {
            buf[done..].fill(0);
            break;
        }
        done += n;
    }
    Ok(())
}

pub fn write_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = pwrite(f, buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, off)
}

#[cfg(unix)]
fn pwrite(f: &File, buf: &[u8], off: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(f, buf, off)
}

#[cfg(windows)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(f, buf, off)
}

#[cfg(windows)]
fn pwrite(f: &File, buf: &[u8], off: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(f, buf, off)
}

/// Grows an image (raw or qcow2) to `new_size` bytes.
pub fn grow(path: &Path, new_size: u64) -> io::Result<()> {
    match detect(path)? {
        Format::Raw => {
            let f = OpenOptions::new().write(true).open(path)?;
            if new_size < f.metadata()?.len() {
                return Err(invalid("disks can only grow".into()));
            }
            f.set_len(new_size)
        }
        Format::Qcow2 => qcow2::Qcow2::open(path, false, 0)?.grow(new_size),
    }
}

/// Copies `src` into a new image at `dst`, skipping all-zero stretches so
/// the result stays sparse. Calls `progress(done, total)` as it goes.
pub fn convert(
    src: &dyn DiskImage,
    dst: &Path,
    format: Format,
    progress: &mut dyn FnMut(u64, u64),
) -> io::Result<()> {
    let size = src.size();
    let out: Box<dyn DiskImage> = match format {
        Format::Raw => {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(dst)?;
            f.set_len(size)?;
            drop(f);
            Box::new(RawDisk::open(dst, false)?)
        }
        Format::Qcow2 => {
            qcow2::create(dst, size, None)?;
            Box::new(qcow2::Qcow2::open(dst, false, 0)?)
        }
    };
    const CHUNK: u64 = 1 << 20;
    let mut buf = vec![0u8; CHUNK as usize];
    let mut off = 0;
    while off < size {
        let n = CHUNK.min(size - off) as usize;
        src.read_at(&mut buf[..n], off)?;
        // Write 64 KiB pieces that hold data, so zero areas stay unallocated.
        for (i, piece) in buf[..n].chunks(64 << 10).enumerate() {
            if piece.iter().any(|&b| b != 0) {
                out.write_at(piece, off + (i as u64) * (64 << 10))?;
            }
        }
        off += n as u64;
        progress(off, size);
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_reads_past_end_as_zeros() {
        let path = std::env::temp_dir().join(format!("innkeep-raw-{}.img", std::process::id()));
        std::fs::write(&path, [7u8; 100]).unwrap();
        let d = open(&path, false).unwrap();
        assert_eq!(d.format(), Format::Raw);
        let mut b = [1u8; 8];
        d.read_at(&mut b, 96).unwrap();
        assert_eq!(b, [7, 7, 7, 7, 0, 0, 0, 0]);
        d.write_at(&[9], 0).unwrap();
        d.read_at(&mut b[..1], 0).unwrap();
        assert_eq!(b[0], 9);
        std::fs::remove_file(path).unwrap();
    }
}
