// SPDX-License-Identifier: GPL-2.0-or-later
//! The ACPI power-management timer: a free-running 3.579545 MHz counter
//! read through one I/O port. UEFI firmware uses it to time delays.

use std::time::Instant;

use crate::bus::{DeviceAction, PioDevice};

/// I/O port Cloud Hypervisor's OVMF build reads the timer from.
pub const ACPI_TIMER_PORT: u16 = 0x608;
pub const ACPI_TIMER_PORT_LEN: u16 = 4;
const FREQUENCY_HZ: u128 = 3_579_545;

pub struct AcpiTimer {
    start: Instant,
}

impl Default for AcpiTimer {
    fn default() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl AcpiTimer {
    pub fn new() -> Self {
        Self::default()
    }

    fn ticks(&self) -> u32 {
        (self.start.elapsed().as_nanos() * FREQUENCY_HZ / 1_000_000_000) as u32
    }
}

impl PioDevice for AcpiTimer {
    fn read(&mut self, offset: u16, size: u8) -> u32 {
        let v = self.ticks() >> (8 * u32::from(offset.min(3)));
        match size {
            1 => v & 0xFF,
            2 => v & 0xFFFF,
            _ => v,
        }
    }

    fn write(&mut self, _offset: u16, _size: u8, _value: u32) -> DeviceAction {
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_at_about_3_58_mhz() {
        let mut t = AcpiTimer::new();
        let start = std::time::Instant::now();
        let a = t.read(0, 4);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = t.read(0, 4);
        let elapsed = start.elapsed().as_secs_f64();
        let ticks = f64::from(b.wrapping_sub(a));
        // Compare against the time that really passed (busy CI hosts oversleep).
        let expected = elapsed * 3_579_545.0;
        assert!(
            ticks > expected * 0.8 && ticks < expected * 1.2,
            "{ticks} vs {expected}"
        );
    }
}
