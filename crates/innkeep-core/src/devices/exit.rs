// SPDX-License-Identifier: GPL-2.0-or-later
//! A one-port "power off with exit code" device, so test guests can report
//! pass/fail to the host. Same idea as QEMU's `isa-debug-exit`.

use crate::bus::{DeviceAction, PioDevice};

/// The guest writes its exit code here.
pub const EXIT_PORT: u16 = 0x504;

#[derive(Debug, Default)]
pub struct ExitDevice;

impl PioDevice for ExitDevice {
    fn read(&mut self, _offset: u16, _size: u8) -> u32 {
        0
    }

    fn write(&mut self, _offset: u16, _size: u8, value: u32) -> DeviceAction {
        DeviceAction::PowerOff(value)
    }
}
