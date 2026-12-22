// SPDX-License-Identifier: GPL-2.0-or-later
//! virtio-blk on a raw disk image file (virtio 1.x, section 5.2).
//!
//! Requests are served synchronously on the vCPU thread that notified the
//! queue. Asynchronous I/O and qcow2-style images come later.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

use super::{read_config_bytes, DescriptorChain, Queue, VirtioDevice, TYPE_BLOCK};
use crate::memory::GuestMemory;

pub const SECTOR_SIZE: u64 = 512;

const F_RO: u64 = 1 << 5;
const F_FLUSH: u64 = 1 << 9;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;

const S_OK: u8 = 0;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;

const QUEUE_SIZE: u16 = 256;
const ID_LEN: usize = 20;
/// Largest data transfer accepted in one request.
const MAX_REQUEST: u64 = 16 << 20;

#[cfg(unix)]
pub(crate) fn read_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, off)
}

#[cfg(unix)]
pub(crate) fn write_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}

#[cfg(windows)]
pub(crate) fn read_at(f: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_read(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn write_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

pub struct VirtioBlock {
    file: File,
    sectors: u64,
    read_only: bool,
    id: [u8; ID_LEN],
}

impl VirtioBlock {
    /// Opens a raw disk image. Its size is rounded down to whole sectors.
    pub fn open(path: &Path, read_only: bool) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let sectors = file.metadata()?.len() / SECTOR_SIZE;
        let mut id = [0u8; ID_LEN];
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let n = name.len().min(ID_LEN);
        id[..n].copy_from_slice(&name.as_bytes()[..n]);
        Ok(Self {
            file,
            sectors,
            read_only,
            id,
        })
    }

    pub fn sectors(&self) -> u64 {
        self.sectors
    }

    /// Handles one request; returns (status, bytes written to the guest
    /// before the status byte).
    fn handle(&mut self, chain: &DescriptorChain, mem: &GuestMemory) -> (u8, u32) {
        let mut header = [0u8; 16];
        let Some(first) = chain.descriptors.first() else {
            return (S_IOERR, 0);
        };
        if first.writable || first.len < 16 || mem.read(first.addr, &mut header).is_err() {
            return (S_IOERR, 0);
        }
        let kind = u32::from_le_bytes(header[0..4].try_into().expect("4 bytes"));
        let sector = u64::from_le_bytes(header[8..16].try_into().expect("8 bytes"));
        // Data buffers sit between the header and the 1-byte status buffer.
        let n = chain.descriptors.len();
        let data = if n >= 2 {
            &chain.descriptors[1..n - 1]
        } else {
            &[][..]
        };
        let total: u64 = data.iter().map(|d| u64::from(d.len)).sum();

        let in_range = |total: u64| {
            total <= MAX_REQUEST
                && total % SECTOR_SIZE == 0
                && sector
                    .checked_add(total / SECTOR_SIZE)
                    .is_some_and(|end| end <= self.sectors)
        };

        match kind {
            T_IN => {
                if !in_range(total) || data.iter().any(|d| !d.writable) {
                    return (S_IOERR, 0);
                }
                let mut off = sector * SECTOR_SIZE;
                for d in data {
                    let mut buf = vec![0u8; d.len as usize];
                    if read_at(&self.file, &mut buf, off).is_err()
                        || mem.write(d.addr, &buf).is_err()
                    {
                        return (S_IOERR, 0);
                    }
                    off += u64::from(d.len);
                }
                (S_OK, total as u32)
            }
            T_OUT => {
                if self.read_only {
                    return (S_IOERR, 0);
                }
                if !in_range(total) || data.iter().any(|d| d.writable) {
                    return (S_IOERR, 0);
                }
                let mut off = sector * SECTOR_SIZE;
                for d in data {
                    let mut buf = vec![0u8; d.len as usize];
                    if mem.read(d.addr, &mut buf).is_err()
                        || write_at(&self.file, &buf, off).is_err()
                    {
                        return (S_IOERR, 0);
                    }
                    off += u64::from(d.len);
                }
                (S_OK, 0)
            }
            T_FLUSH => match self.file.sync_data() {
                Ok(()) => (S_OK, 0),
                Err(_) => (S_IOERR, 0),
            },
            T_GET_ID => match data.first() {
                Some(d) if d.writable => {
                    let n = (d.len as usize).min(ID_LEN);
                    match mem.write(d.addr, &self.id[..n]) {
                        Ok(()) => (S_OK, n as u32),
                        Err(_) => (S_IOERR, 0),
                    }
                }
                _ => (S_IOERR, 0),
            },
            _ => (S_UNSUPP, 0),
        }
    }
}

impl VirtioDevice for VirtioBlock {
    fn device_type(&self) -> u32 {
        TYPE_BLOCK
    }

    fn features(&self) -> u64 {
        let mut f = super::F_VERSION_1 | F_FLUSH;
        if self.read_only {
            f |= F_RO;
        }
        f
    }

    fn queue_max_sizes(&self) -> Vec<u16> {
        vec![QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // struct virtio_blk_config starts with `le64 capacity` (in sectors).
        read_config_bytes(&self.sectors.to_le_bytes(), offset, data);
    }

    fn process_queue(&mut self, index: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        let mut used = false;
        let Some(queue) = queues.get_mut(index) else {
            return false;
        };
        while let Some(chain) = queue.pop(mem) {
            let (status, written) = self.handle(&chain, mem);
            if let Some(last) = chain.descriptors.last().filter(|d| d.writable) {
                let _ = mem.write_u8(last.addr, status);
            }
            queue.add_used(mem, chain.head, written + 1);
            used = true;
        }
        used
    }
}

#[cfg(test)]
mod tests {
    use super::super::queue::tests::TestDriver;
    use super::*;

    fn request(mem: &GuestMemory, at: u64, kind: u32, sector: u64) {
        let mut h = [0u8; 16];
        h[0..4].copy_from_slice(&kind.to_le_bytes());
        h[8..16].copy_from_slice(&sector.to_le_bytes());
        mem.write(at, &h).unwrap();
    }

    #[test]
    fn reads_writes_flushes_and_rejects_out_of_range() {
        let dir = std::env::temp_dir().join(format!("innkeep-blk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disk.img");
        let mut image = vec![0u8; 8 * 512];
        image[512..517].copy_from_slice(b"hello");
        std::fs::write(&path, &image).unwrap();

        let mut blk = VirtioBlock::open(&path, false).unwrap();
        assert_eq!(blk.sectors(), 8);
        let mem = GuestMemory::new(1 << 20).unwrap();
        let mut drv = TestDriver::new(0x1000, 0x2000, 0x3000, 16);
        let mut queues = vec![drv.queue()];

        // Read sector 1.
        request(&mem, 0x10000, T_IN, 1);
        drv.post(
            &mem,
            &[
                (0x10000, 16, false),
                (0x20000, 512, true),
                (0x30000, 1, true),
            ],
        );
        // Write sector 7.
        request(&mem, 0x10100, T_OUT, 7);
        mem.write(0x21000, &[0xAB; 512]).unwrap();
        drv.post(
            &mem,
            &[
                (0x10100, 16, false),
                (0x21000, 512, false),
                (0x30001, 1, true),
            ],
        );
        // Flush.
        request(&mem, 0x10200, T_FLUSH, 0);
        drv.post(&mem, &[(0x10200, 16, false), (0x30002, 1, true)]);
        // Read past the end.
        request(&mem, 0x10300, T_IN, 8);
        drv.post(
            &mem,
            &[
                (0x10300, 16, false),
                (0x22000, 512, true),
                (0x30003, 1, true),
            ],
        );
        // Unknown request type.
        request(&mem, 0x10400, 99, 0);
        drv.post(&mem, &[(0x10400, 16, false), (0x30004, 1, true)]);

        assert!(blk.process_queue(0, &mut queues, &mem));
        assert_eq!(drv.used_idx(&mem), 5);
        let mut got = [0u8; 5];
        mem.read(0x20000, &mut got).unwrap();
        assert_eq!(&got, b"hello");
        assert_eq!(drv.used_entry(&mem, 0).1, 513);
        let statuses: Vec<u8> = (0..5).map(|i| mem.read_u8(0x30000 + i).unwrap()).collect();
        assert_eq!(statuses, vec![S_OK, S_OK, S_OK, S_IOERR, S_UNSUPP]);
        let disk = std::fs::read(&path).unwrap();
        assert_eq!(&disk[7 * 512..8 * 512], &[0xAB; 512][..]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_only_disks_refuse_writes() {
        let dir = std::env::temp_dir().join(format!("innkeep-blk-ro-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ro.img");
        std::fs::write(&path, vec![0u8; 1024]).unwrap();
        let mut blk = VirtioBlock::open(&path, true).unwrap();
        assert_ne!(blk.features() & F_RO, 0);
        let mem = GuestMemory::new(1 << 20).unwrap();
        let mut drv = TestDriver::new(0x1000, 0x2000, 0x3000, 16);
        let mut queues = vec![drv.queue()];
        request(&mem, 0x10000, T_OUT, 0);
        drv.post(
            &mem,
            &[
                (0x10000, 16, false),
                (0x20000, 512, false),
                (0x30000, 1, true),
            ],
        );
        blk.process_queue(0, &mut queues, &mem);
        assert_eq!(mem.read_u8(0x30000).unwrap(), S_IOERR);
        std::fs::remove_dir_all(&dir).ok();
    }
}
