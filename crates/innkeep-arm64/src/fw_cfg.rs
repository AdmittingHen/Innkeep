// SPDX-License-Identifier: GPL-2.0-or-later
//! QEMU's firmware configuration interface (fw_cfg), memory-mapped as on
//! the `virt` board: a selector picks an item, the data register streams its
//! bytes. edk2's ArmVirtQemu expects the device to exist, and reads named
//! files from it (boot order and, later, ACPI tables). Only the plain
//! (non-DMA) interface is offered.
//!
//! Registers: data at 0x0 (any width, bytes in order), selector at 0x8
//! (16-bit big-endian).

use innkeep_core::bus::{DeviceAction, MmioDevice};

const KEY_SIGNATURE: u16 = 0x0000;
const KEY_ID: u16 = 0x0001;
const KEY_FILE_DIR: u16 = 0x0019;
const FIRST_FILE_KEY: u16 = 0x0020;

pub struct FwCfg {
    files: Vec<(String, Vec<u8>)>,
    selected: Vec<u8>,
    offset: usize,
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
            selected: Vec::new(),
            offset: 0,
        }
    }

    /// Forgets all named files.
    pub fn clear_files(&mut self) {
        self.files.clear();
    }

    /// Adds a named file (like QEMU's `-fw_cfg name=...`).
    pub fn add_file(&mut self, name: &str, data: Vec<u8>) {
        self.files.push((name.to_string(), data));
    }

    fn item(&self, key: u16) -> Vec<u8> {
        match key {
            KEY_SIGNATURE => b"QEMU".to_vec(),
            // Traditional interface only (no DMA).
            KEY_ID => 1u32.to_le_bytes().to_vec(),
            KEY_FILE_DIR => {
                let mut d = (self.files.len() as u32).to_be_bytes().to_vec();
                for (i, (name, data)) in self.files.iter().enumerate() {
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
                .map(|f| f.1.clone())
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
        } else {
            data.fill(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        if offset == 8 && data.len() >= 2 {
            let key = u16::from_be_bytes([data[0], data[1]]);
            self.selected = self.item(key);
            self.offset = 0;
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
}
