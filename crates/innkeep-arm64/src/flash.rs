// SPDX-License-Identifier: GPL-2.0-or-later
//! CFI NOR flash, as on QEMU's `virt` board: two banks of 64 MiB, each made
//! of two 16-bit Intel/Sharp (command set 1) chips side by side, so the bus
//! is 32 bits wide and commands come doubled (`0x00FF_00FF`). Flash 0 holds
//! the UEFI firmware and is read-only; flash 1 holds its variables, which
//! the firmware writes with block-erase and (buffered) program commands and
//! which can be kept in a file between runs.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use innkeep_core::bus::{DeviceAction, MmioDevice};

use crate::FLASH_SIZE;

/// Erase blocks: 256 KiB across the pair of chips.
const BLOCK: u64 = 256 << 10;
/// Status register: ready, no errors (both chips).
const STATUS_READY: u32 = 0x0080_0080;

/// Where the variables in flash 1 come from and go.
#[derive(Default)]
pub struct VarStore {
    /// Kept in this file (created when missing). None: start blank and
    /// forget the variables when the VM stops.
    pub path: Option<PathBuf>,
    /// Starting contents when the file doesn't exist yet (`AAVMF_VARS.fd`).
    pub template: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    ReadArray,
    Status,
    /// CFI query or device identifier: reads give zero (no CFI table).
    Query,
    /// Block erase or lock commands waiting for their confirm write.
    Confirm(u8),
    /// Word program: the next write is the data.
    Program,
    /// Buffered program: the next write is the word count.
    BufferCount,
    /// Buffered program: this many data words still to come.
    BufferData(u32),
}

pub struct Flash {
    data: Vec<u8>,
    mode: Mode,
    writable: bool,
    file: Option<File>,
}

impl Flash {
    /// A read-only bank holding `contents` (padded to 64 MiB).
    pub fn new(mut contents: Vec<u8>, file: Option<File>) -> Self {
        contents.resize(FLASH_SIZE as usize, 0);
        Self {
            data: contents,
            mode: Mode::ReadArray,
            writable: file.is_some(),
            file,
        }
    }

    /// The variables bank.
    pub fn new_vars(store: &mut VarStore) -> Result<Self, String> {
        let mut data = Vec::new();
        let mut file = None;
        if let Some(path) = &store.path {
            let exists = path.exists();
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            if exists {
                f.read_to_end(&mut data)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
            } else if let Some(t) = store.template.take() {
                data = t;
            }
            if data.len() as u64 > FLASH_SIZE {
                return Err(format!(
                    "{}: larger than the 64 MiB variable flash",
                    path.display()
                ));
            }
            data.resize(FLASH_SIZE as usize, 0xFF);
            if !exists {
                f.write_all(&data)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
            }
            file = Some(f);
        } else if let Some(t) = store.template.take() {
            data = t;
        }
        if data.len() as u64 > FLASH_SIZE {
            return Err("the variable store is larger than the 64 MiB flash".into());
        }
        data.resize(FLASH_SIZE as usize, 0xFF);
        Ok(Self {
            data,
            mode: Mode::ReadArray,
            writable: true,
            file,
        })
    }

    /// Machine reset: back to reading the array.
    pub fn reset(&mut self) {
        self.mode = Mode::ReadArray;
    }

    fn store(&mut self, offset: u64, bytes: &[u8]) {
        if !self.writable {
            return;
        }
        let start = offset as usize;
        let Some(dst) = self.data.get_mut(start..start + bytes.len()) else {
            return;
        };
        dst.copy_from_slice(bytes);
        self.persist(start, bytes.len());
    }

    fn persist(&mut self, start: usize, len: usize) {
        if let Some(f) = &mut self.file {
            let ok = f.seek(SeekFrom::Start(start as u64)).is_ok()
                && f.write_all(&self.data[start..start + len]).is_ok();
            if !ok {
                eprintln!("[innkeep] cannot save the UEFI variables");
            }
        }
    }

    fn erase(&mut self, offset: u64) {
        if !self.writable {
            return;
        }
        let start = (offset & !(BLOCK - 1)) as usize;
        let end = (start + BLOCK as usize).min(self.data.len());
        self.data[start..end].fill(0xFF);
        self.persist(start, end - start);
    }
}

impl MmioDevice for Flash {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match self.mode {
            Mode::ReadArray => {
                let start = offset as usize;
                match self.data.get(start..start + data.len()) {
                    Some(src) => data.copy_from_slice(src),
                    None => data.fill(0xFF),
                }
            }
            Mode::Query => data.fill(0),
            _ => {
                let b = STATUS_READY.to_le_bytes();
                for (i, d) in data.iter_mut().enumerate() {
                    *d = b[(offset as usize + i) % 4];
                }
            }
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        let cmd = data.first().copied().unwrap_or(0xFF);
        self.mode = match self.mode {
            Mode::Program => {
                self.store(offset, data);
                Mode::Status
            }
            Mode::BufferCount => {
                let mut b = [0u8; 2];
                for (d, s) in b.iter_mut().zip(data) {
                    *d = *s;
                }
                Mode::BufferData(u32::from(u16::from_le_bytes(b)) + 1)
            }
            Mode::BufferData(n) if n > 0 => {
                self.store(offset, data);
                Mode::BufferData(n - 1)
            }
            Mode::BufferData(_) => Mode::Status, // the 0xD0 confirm
            Mode::Confirm(0x20) if cmd == 0xD0 => {
                self.erase(offset);
                Mode::Status
            }
            Mode::Confirm(_) => Mode::Status,
            _ => match cmd {
                0xFF => Mode::ReadArray,
                0x70 => Mode::Status,
                0x50 => Mode::ReadArray,
                0x90 | 0x98 => Mode::Query,
                0x20 | 0x60 => Mode::Confirm(cmd),
                0x40 | 0x10 => Mode::Program,
                0xE8 => Mode::BufferCount,
                _ => self.mode,
            },
        };
        DeviceAction::Continue
    }
}
