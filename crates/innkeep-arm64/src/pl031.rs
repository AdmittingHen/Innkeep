// SPDX-License-Identifier: GPL-2.0-or-later
//! An ARM PL031 real-time clock: seconds since 1970, from the host's clock,
//! plus whatever offset the guest sets. The alarm interrupt is not wired.

use std::time::{SystemTime, UNIX_EPOCH};

use innkeep_core::bus::{DeviceAction, MmioDevice};

const ID: [u8; 8] = [0x31, 0x10, 0x14, 0x00, 0x0D, 0xF0, 0x05, 0xB1];

#[derive(Default)]
pub struct Pl031 {
    /// Guest time minus host time, in seconds.
    offset: i64,
    match_value: u32,
    imsc: u32,
}

impl Pl031 {
    pub fn new() -> Self {
        Self::default()
    }

    /// A clock starting `offset` seconds ahead of the host's UTC time.
    pub fn with_offset(offset: i64) -> Self {
        Self {
            offset,
            ..Self::default()
        }
    }

    fn now(&self) -> u32 {
        let host = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        (host + self.offset) as u32
    }
}

impl MmioDevice for Pl031 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let v = match offset {
            0x00 => self.now(),
            0x04 => self.match_value,
            0x08 => self.now(),
            0x0C => 1, // started
            0x10 => self.imsc,
            0x14 | 0x18 => 0,
            0xFE0..=0xFFC => u32::from(ID[((offset - 0xFE0) / 4) as usize]),
            _ => 0,
        };
        let b = v.to_le_bytes();
        let n = data.len().min(4);
        data[..n].copy_from_slice(&b[..n]);
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        let mut b = [0u8; 4];
        let n = data.len().min(4);
        b[..n].copy_from_slice(&data[..n]);
        let v = u32::from_le_bytes(b);
        match offset {
            0x04 => self.match_value = v,
            0x08 => {
                let host = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                self.offset = i64::from(v) - host;
            }
            0x10 => self.imsc = v & 1,
            _ => {}
        }
        DeviceAction::Continue
    }
}
