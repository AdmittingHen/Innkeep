// SPDX-License-Identifier: GPL-2.0-or-later
//! A minimal i8042 keyboard controller: no keyboard yet, but it answers
//! probes sensibly and turns the "pulse reset line" command into a machine
//! reset, which is how Linux reboots with `reboot=k` (and after a panic).

use crate::bus::{DeviceAction, PioDevice};

/// Data port; the command/status port is at `I8042_DATA_PORT + 4`.
pub const I8042_DATA_PORT: u16 = 0x60;
/// Mapped length covering 0x60-0x64.
pub const I8042_PORT_LEN: u16 = 5;

const STATUS_OFFSET: u16 = 4;
const CMD_PULSE_RESET: u8 = 0xFE;

#[derive(Debug, Default)]
pub struct I8042;

impl PioDevice for I8042 {
    fn read(&mut self, offset: u16, _size: u8) -> u32 {
        match offset {
            // Status: output buffer empty, input buffer empty, self-test ok.
            STATUS_OFFSET => 0x04,
            _ => 0,
        }
    }

    fn write(&mut self, offset: u16, _size: u8, value: u32) -> DeviceAction {
        if offset == STATUS_OFFSET && value as u8 == CMD_PULSE_RESET {
            DeviceAction::Reset
        } else {
            DeviceAction::Continue
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_command_resets() {
        let mut kbd = I8042;
        assert_eq!(kbd.write(STATUS_OFFSET, 1, 0xFE), DeviceAction::Reset);
        assert_eq!(kbd.write(STATUS_OFFSET, 1, 0xAA), DeviceAction::Continue);
        assert_eq!(kbd.read(STATUS_OFFSET, 1) & 0x03, 0);
    }
}
