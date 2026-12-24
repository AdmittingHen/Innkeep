// SPDX-License-Identifier: GPL-2.0-or-later
//! QEMU's firmware configuration interface (fw_cfg), memory-mapped as on
//! the `virt` board: a selector picks an item, the data register streams its
//! bytes. edk2's ArmVirtQemu expects the device to exist, and reads named
//! files from it (ACPI tables), and writes a few (ramfb's framebuffer
//! settings).
//!
//! Registers: data at 0x0 (any width, bytes in order), selector at 0x8
//! (16-bit big-endian), and the DMA address at 0x10 (64-bit big-endian;
//! writing it, or its low half at 0x14, runs the request there).

use std::sync::Arc;

use innkeep_core::bus::{DeviceAction, MmioDevice};
use innkeep_core::memory::GuestMemory;

const KEY_SIGNATURE: u16 = 0x0000;
const KEY_ID: u16 = 0x0001;
const KEY_FILE_DIR: u16 = 0x0019;
const FIRST_FILE_KEY: u16 = 0x0020;

// DMA control bits.
const DMA_ERROR: u32 = 1;
const DMA_READ: u32 = 2;
const DMA_SKIP: u32 = 4;
const DMA_SELECT: u32 = 8;
const DMA_WRITE: u32 = 0x10;

/// Called with a writable file's new contents after the guest writes it.
pub type WriteHook = Box<dyn FnMut(&[u8]) + Send>;

struct File {
    name: String,
    data: Vec<u8>,
    hook: Option<WriteHook>,
}

pub struct FwCfg {
    files: Vec<File>,
    key: u16,
    selected: Vec<u8>,
    offset: usize,
    memory: Option<Arc<GuestMemory>>,
    dma_high: u32,
}

impl Default for FwCfg {
    fn default() -> Self {
        Self::new()
    }
}

impl FwCfg {
    pub fn new() -> Self {
        Self {
            files: Vec::new(),
            key: 0,
            selected: Vec::new(),
            offset: 0,
            memory: None,
            dma_high: 0,
        }
    }

    /// Gives the device guest memory, which turns on the DMA interface.
    pub fn set_memory(&mut self, memory: Arc<GuestMemory>) {
        self.memory = Some(memory);
    }

    /// Forgets all named files.
    pub fn clear_files(&mut self) {
        self.files.clear();
    }

    /// Adds a named file (like QEMU's `-fw_cfg name=...`).
    pub fn add_file(&mut self, name: &str, data: Vec<u8>) {
        self.files.push(File {
            name: name.to_string(),
            data,
            hook: None,
        });
    }

    /// Adds a file of `size` bytes the guest can write (through DMA);
    /// `hook` sees its contents after each write.
    pub fn add_writable_file(&mut self, name: &str, size: usize, hook: WriteHook) {
        self.files.push(File {
            name: name.to_string(),
            data: vec![0; size],
            hook: Some(hook),
        });
    }

    fn select(&mut self, key: u16) {
        self.key = key;
        self.selected = self.item(key);
        self.offset = 0;
    }

    /// Runs the DMA request at guest address `addr`.
    fn dma(&mut self, addr: u64) {
        let Some(mem) = self.memory.clone() else {
            return;
        };
        let mut req = [0u8; 16];
        if mem.read(addr, &mut req).is_err() {
            return;
        }
        let control = u32::from_be_bytes(req[0..4].try_into().expect("4"));
        let length = u32::from_be_bytes(req[4..8].try_into().expect("4")) as usize;
        let target = u64::from_be_bytes(req[8..16].try_into().expect("8"));
        if control & DMA_SELECT != 0 {
            self.select((control >> 16) as u16);
        }
        let mut ok = true;
        if control & DMA_READ != 0 {
            let mut buf = vec![0u8; length];
            let start = self.offset.min(self.selected.len());
            let n = (self.selected.len() - start).min(length);
            buf[..n].copy_from_slice(&self.selected[start..start + n]);
            ok = mem.write(target, &buf).is_ok();
            self.offset += length;
        } else if control & DMA_WRITE != 0 {
            let mut buf = vec![0u8; length];
            ok = mem.read(target, &mut buf).is_ok();
            let file = usize::from(self.key.wrapping_sub(FIRST_FILE_KEY));
            match self.files.get_mut(file) {
                Some(f) if ok && self.key >= FIRST_FILE_KEY && f.hook.is_some() => {
                    let end = (self.offset + length).min(f.data.len());
                    if self.offset < end {
                        f.data[self.offset..end].copy_from_slice(&buf[..end - self.offset]);
                    }
                    let data = f.data.clone();
                    if let Some(h) = &mut f.hook {
                        h(&data);
                    }
                    self.selected = data;
                }
                _ => ok = false,
            }
            self.offset += length;
        } else if control & DMA_SKIP != 0 {
            self.offset += length;
        }
        let status: u32 = if ok { 0 } else { DMA_ERROR };
        let _ = mem.write(addr, &status.to_be_bytes());
    }

    fn item(&self, key: u16) -> Vec<u8> {
        match key {
            KEY_SIGNATURE => b"QEMU".to_vec(),
            // Traditional interface, plus DMA once there's memory for it.
            KEY_ID => (if self.memory.is_some() { 3u32 } else { 1 })
                .to_le_bytes()
                .to_vec(),
            KEY_FILE_DIR => {
                let mut d = (self.files.len() as u32).to_be_bytes().to_vec();
                for (i, File { name, data, .. }) in self.files.iter().enumerate() {
                    d.extend_from_slice(&(data.len() as u32).to_be_bytes());
                    d.extend_from_slice(&(FIRST_FILE_KEY + i as u16).to_be_bytes());
                    d.extend_from_slice(&0u16.to_be_bytes());
                    let mut n = [0u8; 56];
                    let b = name.as_bytes();
                    let len = b.len().min(55);
                    n[..len].copy_from_slice(&b[..len]);
                    d.extend_from_slice(&n);
                }
                d
            }
            k if k >= FIRST_FILE_KEY => self
                .files
                .get(usize::from(k - FIRST_FILE_KEY))
                .map(|f| f.data.clone())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }
}

impl MmioDevice for FwCfg {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if offset < 8 {
            for d in data.iter_mut() {
                *d = self.selected.get(self.offset).copied().unwrap_or(0);
                self.offset += 1;
            }
        } else if (0x10..0x18).contains(&offset) && self.memory.is_some() {
            // The DMA register reads as "QEMU CFG".
            let sig = b"QEMU CFG";
            for (k, d) in data.iter_mut().enumerate() {
                *d = sig.get(offset as usize - 0x10 + k).copied().unwrap_or(0);
            }
        } else {
            data.fill(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        match (offset, data.len()) {
            (8, n) if n >= 2 => self.select(u16::from_be_bytes([data[0], data[1]])),
            (0x10, 8) => self.dma(u64::from_be_bytes(data.try_into().expect("8"))),
            (0x10, 4) => self.dma_high = u32::from_be_bytes(data.try_into().expect("4")),
            (0x14, 4) => {
                let low = u32::from_be_bytes(data.try_into().expect("4"));
                self.dma((u64::from(self.dma_high) << 32) | u64::from(low));
            }
            _ => {}
        }
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_and_file_directory() {
        let mut f = FwCfg::new();
        f.add_file("opt/test", b"hello".to_vec());
        f.write(8, &KEY_SIGNATURE.to_be_bytes());
        let mut sig = [0u8; 4];
        f.read(0, &mut sig);
        assert_eq!(&sig, b"QEMU");
        f.write(8, &KEY_FILE_DIR.to_be_bytes());
        let mut count = [0u8; 4];
        f.read(0, &mut count);
        assert_eq!(u32::from_be_bytes(count), 1);
        let mut entry = [0u8; 64];
        for b in entry.chunks_mut(8) {
            f.read(0, b);
        }
        assert_eq!(u32::from_be_bytes(entry[0..4].try_into().unwrap()), 5);
        let key = u16::from_be_bytes(entry[4..6].try_into().unwrap());
        assert_eq!(&entry[8..16], b"opt/test");
        f.write(8, &key.to_be_bytes());
        let mut d = [0u8; 5];
        f.read(0, &mut d);
        assert_eq!(&d, b"hello");
    }

    #[test]
    fn dma_reads_and_writes_files() {
        let mem = Arc::new(GuestMemory::new_at(0x4000_0000, 1 << 16).unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = Arc::clone(&seen);
        let mut f = FwCfg::new();
        f.set_memory(Arc::clone(&mem));
        f.add_file("opt/a", b"abcdef".to_vec());
        f.add_writable_file(
            "etc/w",
            4,
            Box::new(move |d| *s2.lock().unwrap() = d.to_vec()),
        );
        // Select opt/a (key 0x20), skip 2, read 3 bytes to 0x4000_1000.
        let req = |control: u32, len: u32, addr: u64| {
            let mut r = control.to_be_bytes().to_vec();
            r.extend_from_slice(&len.to_be_bytes());
            r.extend_from_slice(&addr.to_be_bytes());
            r
        };
        mem.write(0x4000_0000, &req(0x0020_0000 | DMA_SELECT | DMA_SKIP, 2, 0))
            .unwrap();
        f.write(0x10, &0x4000_0000u64.to_be_bytes());
        mem.write(0x4000_0000, &req(DMA_READ, 3, 0x4000_1000))
            .unwrap();
        f.write(0x10, &0u32.to_be_bytes());
        f.write(0x14, &0x4000_0000u32.to_be_bytes());
        let mut out = [0u8; 3];
        mem.read(0x4000_1000, &mut out).unwrap();
        assert_eq!(&out, b"cde");
        let mut status = [0u8; 4];
        mem.read(0x4000_0000, &mut status).unwrap();
        assert_eq!(status, [0; 4]);
        // Write the writable file (key 0x21).
        mem.write(0x4000_2000, b"WXYZ").unwrap();
        mem.write(
            0x4000_0000,
            &req(0x0021_0000 | DMA_SELECT | DMA_WRITE, 4, 0x4000_2000),
        )
        .unwrap();
        f.write(0x10, &0x4000_0000u64.to_be_bytes());
        assert_eq!(&*seen.lock().unwrap(), b"WXYZ");
        // Writing a read-only file fails.
        mem.write(
            0x4000_0000,
            &req(0x0020_0000 | DMA_SELECT | DMA_WRITE, 4, 0x4000_2000),
        )
        .unwrap();
        f.write(0x10, &0x4000_0000u64.to_be_bytes());
        mem.read(0x4000_0000, &mut status).unwrap();
        assert_eq!(u32::from_be_bytes(status), DMA_ERROR);
    }
}
