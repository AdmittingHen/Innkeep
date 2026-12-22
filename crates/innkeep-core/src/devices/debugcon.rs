// SPDX-License-Identifier: GPL-2.0-or-later
//! The Bochs/QEMU debug console at port 0x402: firmware (OVMF) writes its
//! debug log here, one byte at a time. Reading the port returns 0xE9, which
//! is how firmware tells that a debug console is present.

use std::io::Write;

use crate::bus::{DeviceAction, PioDevice};

pub const DEBUGCON_PORT: u16 = 0x402;

pub struct DebugCon {
    out: Box<dyn Write + Send>,
}

impl DebugCon {
    pub fn new(out: Box<dyn Write + Send>) -> Self {
        Self { out }
    }
}

impl PioDevice for DebugCon {
    fn read(&mut self, _offset: u16, _size: u8) -> u32 {
        0xE9
    }

    fn write(&mut self, _offset: u16, _size: u8, value: u32) -> DeviceAction {
        let b = value as u8;
        let _ = self.out.write_all(&[b]);
        if b == b'\n' {
            let _ = self.out.flush();
        }
        DeviceAction::Continue
    }
}
