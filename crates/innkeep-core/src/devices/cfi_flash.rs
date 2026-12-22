// SPDX-License-Identifier: GPL-2.0-or-later
//! A CFI flash chip (Intel command set, byte-wide) holding the UEFI
//! variables, saved to a file so boot entries and firmware settings survive
//! restarts. It behaves like QEMU's pflash as far as OVMF's flash driver
//! (QemuFlashFvbServicesRuntimeDxe) cares: read array, read and clear
//! status, single-byte program and 4 KiB block erase.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

use crate::bus::{DeviceAction, MmioDevice};

/// Where Innkeep's firmware build expects the variable flash.
pub const VARS_FLASH_BASE: u64 = 0xFFC0_0000;
/// Size of the variable store (variables, event log, fault-tolerant-write
/// working and spare areas) in that build.
pub const VARS_FLASH_SIZE: u64 = 0x84000;
const BLOCK: usize = 0x1000;

const CMD_PROGRAM: u8 = 0x10;
const CMD_PROGRAM_ALT: u8 = 0x40;
const CMD_ERASE: u8 = 0x20;
const CMD_CLEAR_STATUS: u8 = 0x50;
const CMD_READ_STATUS: u8 = 0x70;
const CMD_READ_ID: u8 = 0x90;
const CMD_ERASE_CONFIRM: u8 = 0xD0;
const CMD_READ_ARRAY: u8 = 0xFF;

const STATUS_READY: u8 = 0x80;

/// The start of an empty, formatted variable store: firmware volume header
/// and variable store header (edk2's OvmfPkg/Include/Fdf/VarStore.fdf.inc,
/// 4 MiB layout). The firmware only writes the volume header itself, so a
/// new store has to start like this, as OVMF_VARS.fd does.
const STORE_HEADER: [u8; 0x48 + 0x1C] = [
    // EFI_FIRMWARE_VOLUME_HEADER: zero vector
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    // FileSystemGuid: gEfiSystemNvDataFvGuid
    0x8D, 0x2B, 0xF1, 0xFF, 0x96, 0x76, 0x8B, 0x4C, 0xA9, 0x85, 0x27, 0x47, 0x07, 0x5B, 0x4F, 0x50,
    // FvLength 0x84000
    0x00, 0x40, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, // "_FVH", attributes
    0x5F, 0x46, 0x56, 0x48, 0xFF, 0xFE, 0x04, 0x00,
    // HeaderLength, checksum, ExtHeaderOffset, reserved, revision
    0x48, 0x00, 0xAF, 0xB8, 0x00, 0x00, 0x00, 0x02,
    // Block map: 0x84 blocks of 0x1000 bytes, then the end entry
    0x84, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0,
    // VARIABLE_STORE_HEADER: gEfiAuthenticatedVariableGuid
    0x78, 0x2C, 0xF3, 0xAA, 0x7B, 0x94, 0x9A, 0x43, 0xA1, 0x80, 0x2E, 0x14, 0x4E, 0xC3, 0x77, 0x92,
    // Size 0x3FFB8, formatted, healthy, reserved
    0xB8, 0xFF, 0x03, 0x00, 0x5A, 0xFE, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
/// The fault-tolerant-write working block header, at 0x41000.
const FTW_WORKING_OFFSET: usize = 0x41000;
const FTW_WORKING_HEADER: [u8; 32] = [
    // gEdkiiWorkingBlockSignatureGuid
    0x2B, 0x29, 0x58, 0x9E, 0x68, 0x7C, 0x7D, 0x49, 0xA0, 0xCE, 0x65, 0x00, 0xFD, 0x9F, 0x1B, 0x95,
    // CRC, valid flags
    0x2C, 0xAF, 0x2C, 0x64, 0xFE, 0xFF, 0xFF, 0xFF, // WriteQueueSize 0xFE0
    0xE0, 0x0F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// An empty, formatted variable store.
pub fn blank_store() -> Vec<u8> {
    let mut d = vec![0xFF; VARS_FLASH_SIZE as usize];
    d[..STORE_HEADER.len()].copy_from_slice(&STORE_HEADER);
    d[FTW_WORKING_OFFSET..FTW_WORKING_OFFSET + FTW_WORKING_HEADER.len()]
        .copy_from_slice(&FTW_WORKING_HEADER);
    d
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    ReadArray,
    ReadStatus,
    ReadId,
    /// The next write is the byte to program.
    Program,
    /// The next write should confirm an erase of this block.
    EraseSetup(usize),
}

pub struct CfiFlash {
    data: Vec<u8>,
    file: Option<File>,
    mode: Mode,
    status: u8,
}

impl CfiFlash {
    /// Opens (or creates, erased) the flash image at `path`.
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let mut data = std::fs::read(path)?;
        // A file that was never formatted (empty, or erased) starts over.
        if data.is_empty() || data.iter().all(|&b| b == 0xFF) {
            data.clear();
        }
        if data.len() != VARS_FLASH_SIZE as usize {
            if !data.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} is {} bytes; a variable store is {} bytes",
                        path.display(),
                        data.len(),
                        VARS_FLASH_SIZE
                    ),
                ));
            }
            data = blank_store();
            file.set_len(0)?;
            io::Write::write_all(&mut file, &data)?;
        }
        Ok(Self::with_data(data, Some(file)))
    }

    fn with_data(data: Vec<u8>, file: Option<File>) -> Self {
        Self {
            data,
            file,
            mode: Mode::ReadArray,
            status: 0,
        }
    }

    fn save(&self, offset: usize, len: usize) {
        if let Some(f) = &self.file {
            if let Err(e) =
                crate::virtio::block::write_at(f, &self.data[offset..offset + len], offset as u64)
            {
                eprintln!("[innkeep] cannot save UEFI variables: {e}");
            }
        }
    }

    fn read_byte(&self, offset: usize) -> u8 {
        match self.mode {
            Mode::ReadArray | Mode::EraseSetup(_) => self.data.get(offset).copied().unwrap_or(0xFF),
            Mode::ReadStatus | Mode::Program => self.status,
            // Manufacturer (Intel) and device codes.
            Mode::ReadId => match offset & 0xFF {
                0 => 0x89,
                1 => 0x18,
                _ => 0,
            },
        }
    }

    fn write_byte(&mut self, offset: usize, value: u8) {
        match self.mode {
            Mode::Program => {
                if let Some(b) = self.data.get_mut(offset) {
                    *b = value;
                    self.save(offset, 1);
                    self.status = STATUS_READY;
                } else {
                    self.status = STATUS_READY | 0x10; // program error
                }
                self.mode = Mode::ReadStatus;
            }
            Mode::EraseSetup(block) => {
                if value == CMD_ERASE_CONFIRM && block + BLOCK <= self.data.len() {
                    self.data[block..block + BLOCK].fill(0xFF);
                    self.save(block, BLOCK);
                    self.status = STATUS_READY;
                } else {
                    self.status = STATUS_READY | 0x30; // command sequence error
                }
                // Reads of an erased block should see 0xFF.
                self.mode = Mode::ReadArray;
            }
            _ => match value {
                CMD_PROGRAM | CMD_PROGRAM_ALT => self.mode = Mode::Program,
                CMD_ERASE => self.mode = Mode::EraseSetup(offset & !(BLOCK - 1)),
                CMD_CLEAR_STATUS => {
                    self.status = 0;
                    self.mode = Mode::ReadArray;
                }
                CMD_READ_STATUS => self.mode = Mode::ReadStatus,
                CMD_READ_ID => self.mode = Mode::ReadId,
                CMD_READ_ARRAY => self.mode = Mode::ReadArray,
                _ => self.mode = Mode::ReadArray,
            },
        }
    }
}

impl MmioDevice for CfiFlash {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        for (i, b) in data.iter_mut().enumerate() {
            *b = self.read_byte(offset as usize + i);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        if self.mode == Mode::Program {
            // A wide program writes every byte given.
            for (i, &b) in data.iter().enumerate() {
                self.mode = Mode::Program;
                self.write_byte(offset as usize + i, b);
            }
        } else if let Some(&b) = data.first() {
            self.write_byte(offset as usize, b);
        }
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rd(f: &mut CfiFlash, off: u64) -> u8 {
        let mut b = [0u8];
        f.read(off, &mut b);
        b[0]
    }

    fn wr(f: &mut CfiFlash, off: u64, v: u8) {
        f.write(off, &[v]);
    }

    #[test]
    fn blank_store_is_valid() {
        let d = blank_store();
        // The firmware volume header's 16-bit words sum to zero.
        let sum = d[..0x48].chunks(2).fold(0u16, |a, w| {
            a.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
        });
        assert_eq!(sum, 0);
        assert_eq!(&d[0x28..0x2C], b"_FVH");
        // Variable store size = 0x40000 - header length.
        assert_eq!(
            u32::from_le_bytes(d[0x58..0x5C].try_into().unwrap()),
            0x3FFB8
        );
        assert_eq!(d[FTW_WORKING_OFFSET], 0x2B);
        assert_eq!(d[0x1000], 0xFF);
    }

    /// The exact sequence OVMF uses to decide whether this is flash.
    #[test]
    fn ovmf_detects_writable_flash() {
        let mut data = vec![0xFF; VARS_FLASH_SIZE as usize];
        data[0] = 0x5A;
        let mut f = CfiFlash::with_data(data, None);
        let original = rd(&mut f, 0);
        assert!(![0x50, 0x70, 0x00].contains(&original));
        wr(&mut f, 0, CMD_CLEAR_STATUS);
        let probe = rd(&mut f, 0);
        assert_ne!(probe, CMD_CLEAR_STATUS); // not RAM
        wr(&mut f, 0, CMD_READ_STATUS);
        assert_eq!(rd(&mut f, 0), 0x00); // cleared status: flash
        wr(&mut f, 0, CMD_PROGRAM);
        wr(&mut f, 0, original);
        wr(&mut f, 0, CMD_READ_STATUS);
        assert_eq!(rd(&mut f, 0) & 0x10, 0); // no program error: writable
        wr(&mut f, 0, CMD_READ_ARRAY);
        assert_eq!(rd(&mut f, 0), 0x5A);
    }

    #[test]
    fn program_erase_and_persist() {
        let path = std::env::temp_dir().join(format!("innkeep-vars-{}.fd", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let mut f = CfiFlash::open(&path).unwrap();
            assert_eq!(rd(&mut f, 0x1234), 0xFF);
            for (i, b) in b"BOOT".iter().enumerate() {
                wr(&mut f, 0x1000 + i as u64, CMD_PROGRAM);
                wr(&mut f, 0x1000 + i as u64, *b);
            }
            wr(&mut f, 0x1003, CMD_READ_ARRAY);
            let mut back = [0u8; 4];
            f.read(0x1000, &mut back);
            assert_eq!(&back, b"BOOT");
        }
        // Reopened: still there.
        let mut f = CfiFlash::open(&path).unwrap();
        let mut back = [0u8; 4];
        f.read(0x1000, &mut back);
        assert_eq!(&back, b"BOOT");
        // Erase the block.
        wr(&mut f, 0x1800, CMD_ERASE);
        wr(&mut f, 0x1800, CMD_ERASE_CONFIRM);
        assert_eq!(rd(&mut f, 0x1000), 0xFF);
        std::fs::remove_file(path).unwrap();
    }
}
