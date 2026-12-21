// SPDX-License-Identifier: GPL-2.0-or-later
//! An i8042 keyboard controller with a keyboard that answers commands but
//! has no keys yet. It is here so that:
//! - Linux's i8042 and atkbd drivers probe successfully and quickly;
//! - the "pulse reset line" command resets the machine, which is how Linux
//!   reboots with `reboot=k` (and after a panic).
//!
//! The guest reads responses by polling the status register; the keyboard
//! interrupt (IRQ 1) and real key input arrive with the graphical console.

use std::collections::VecDeque;

use crate::bus::{DeviceAction, PioDevice};

/// Data port; the command/status port is at `I8042_DATA_PORT + 4`.
pub const I8042_DATA_PORT: u16 = 0x60;
/// Mapped length covering 0x60-0x64.
pub const I8042_PORT_LEN: u16 = 5;

const DATA_OFFSET: u16 = 0;
const STATUS_OFFSET: u16 = 4;

// Status register bits.
const STATUS_OUTPUT_FULL: u8 = 0x01;
const STATUS_SYSTEM_FLAG: u8 = 0x04;
const STATUS_LAST_WAS_COMMAND: u8 = 0x08;
const STATUS_NOT_INHIBITED: u8 = 0x10; // keylock off

// Controller commands (written to the command port).
const CMD_READ_CTR: u8 = 0x20;
const CMD_WRITE_CTR: u8 = 0x60;
const CMD_DISABLE_AUX: u8 = 0xA7;
const CMD_ENABLE_AUX: u8 = 0xA8;
const CMD_TEST_AUX: u8 = 0xA9;
const CMD_SELF_TEST: u8 = 0xAA;
const CMD_TEST_KBD: u8 = 0xAB;
const CMD_DISABLE_KBD: u8 = 0xAD;
const CMD_ENABLE_KBD: u8 = 0xAE;
const CMD_WRITE_OUTPUT: u8 = 0xD1;
const CMD_WRITE_AUX: u8 = 0xD4;
const CMD_PULSE_RESET: u8 = 0xFE;

const SELF_TEST_OK: u8 = 0x55;
const PORT_TEST_OK: u8 = 0x00;
/// "No device" answer to bytes sent to the (absent) mouse port.
const AUX_NO_DEVICE: u8 = 0xFE;

// Keyboard commands (written to the data port) and replies.
const KBD_ACK: u8 = 0xFA;
const KBD_SELF_TEST_PASSED: u8 = 0xAA;
const KBD_CMD_IDENTIFY: u8 = 0xF2;
const KBD_CMD_RESET: u8 = 0xFF;
const KBD_CMD_SET_LEDS: u8 = 0xED;
const KBD_CMD_SET_RATE: u8 = 0xF3;
const KBD_CMD_SET_SCANCODE: u8 = 0xF0;
/// MF2 keyboard ID.
const KBD_ID: [u8; 2] = [0xAB, 0x83];

/// Controller configuration byte at reset: keyboard interrupt on, system
/// flag set, scancode translation on.
const CTR_DEFAULT: u8 = 0x45;
const CTR_KBD_DISABLED: u8 = 0x10;
const CTR_AUX_DISABLED: u8 = 0x20;

/// What the next data-port write means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    KeyboardCommand,
    Ctr,
    OutputPort,
    AuxByte,
    /// Argument byte of a keyboard command (LEDs, typematic rate, scancode set).
    KeyboardArgument,
}

#[derive(Debug)]
pub struct I8042 {
    output: VecDeque<u8>,
    ctr: u8,
    expect: Expect,
    last_was_command: bool,
}

impl Default for I8042 {
    fn default() -> Self {
        Self {
            output: VecDeque::new(),
            ctr: CTR_DEFAULT,
            expect: Expect::KeyboardCommand,
            last_was_command: false,
        }
    }
}

impl I8042 {
    pub fn new() -> Self {
        Self::default()
    }

    fn status(&self) -> u8 {
        let mut s = STATUS_SYSTEM_FLAG | STATUS_NOT_INHIBITED;
        if !self.output.is_empty() {
            s |= STATUS_OUTPUT_FULL;
        }
        if self.last_was_command {
            s |= STATUS_LAST_WAS_COMMAND;
        }
        s
    }

    fn command(&mut self, cmd: u8) -> DeviceAction {
        self.last_was_command = true;
        match cmd {
            CMD_READ_CTR => self.output.push_back(self.ctr),
            CMD_WRITE_CTR => self.expect = Expect::Ctr,
            CMD_SELF_TEST => {
                self.ctr = CTR_DEFAULT;
                self.output.push_back(SELF_TEST_OK);
            }
            CMD_TEST_KBD | CMD_TEST_AUX => self.output.push_back(PORT_TEST_OK),
            CMD_WRITE_OUTPUT => self.expect = Expect::OutputPort,
            CMD_WRITE_AUX => self.expect = Expect::AuxByte,
            CMD_PULSE_RESET => return DeviceAction::Reset,
            // Enabling and disabling a port shows up in the configuration
            // byte, which Linux reads back to check.
            CMD_DISABLE_AUX => self.ctr |= CTR_AUX_DISABLED,
            CMD_ENABLE_AUX => self.ctr &= !CTR_AUX_DISABLED,
            CMD_DISABLE_KBD => self.ctr |= CTR_KBD_DISABLED,
            CMD_ENABLE_KBD => self.ctr &= !CTR_KBD_DISABLED,
            _ => {}
        }
        DeviceAction::Continue
    }

    fn data(&mut self, byte: u8) -> DeviceAction {
        self.last_was_command = false;
        match std::mem::replace(&mut self.expect, Expect::KeyboardCommand) {
            Expect::Ctr => self.ctr = byte,
            Expect::OutputPort => {
                // Bit 0 of the output port is the CPU reset line (active low).
                if byte & 0x01 == 0 {
                    return DeviceAction::Reset;
                }
            }
            Expect::AuxByte => self.output.push_back(AUX_NO_DEVICE),
            Expect::KeyboardArgument => self.output.push_back(KBD_ACK),
            Expect::KeyboardCommand => {
                self.output.push_back(KBD_ACK);
                match byte {
                    KBD_CMD_RESET => self.output.push_back(KBD_SELF_TEST_PASSED),
                    KBD_CMD_IDENTIFY => self.output.extend(KBD_ID),
                    KBD_CMD_SET_LEDS | KBD_CMD_SET_RATE | KBD_CMD_SET_SCANCODE => {
                        self.expect = Expect::KeyboardArgument;
                    }
                    _ => {}
                }
            }
        }
        DeviceAction::Continue
    }
}

impl PioDevice for I8042 {
    fn read(&mut self, offset: u16, _size: u8) -> u32 {
        match offset {
            DATA_OFFSET => u32::from(self.output.pop_front().unwrap_or(0)),
            STATUS_OFFSET => u32::from(self.status()),
            _ => 0xFF,
        }
    }

    fn write(&mut self, offset: u16, _size: u8, value: u32) -> DeviceAction {
        match offset {
            DATA_OFFSET => self.data(value as u8),
            STATUS_OFFSET => self.command(value as u8),
            _ => DeviceAction::Continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_data(kbd: &mut I8042) -> Option<u8> {
        (kbd.read(STATUS_OFFSET, 1) as u8 & STATUS_OUTPUT_FULL != 0)
            .then(|| kbd.read(DATA_OFFSET, 1) as u8)
    }

    #[test]
    fn reset_commands_reset() {
        let mut kbd = I8042::new();
        assert_eq!(kbd.write(STATUS_OFFSET, 1, 0xFE), DeviceAction::Reset);
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_WRITE_OUTPUT));
        assert_eq!(kbd.write(DATA_OFFSET, 1, 0xFE), DeviceAction::Reset);
    }

    #[test]
    fn controller_configuration_round_trips() {
        let mut kbd = I8042::new();
        assert_eq!(read_data(&mut kbd), None);
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_READ_CTR));
        assert_eq!(read_data(&mut kbd), Some(CTR_DEFAULT));
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_WRITE_CTR));
        kbd.write(DATA_OFFSET, 1, 0x20);
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_READ_CTR));
        assert_eq!(read_data(&mut kbd), Some(0x20));
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_SELF_TEST));
        assert_eq!(read_data(&mut kbd), Some(SELF_TEST_OK));
    }

    #[test]
    fn keyboard_answers_like_an_mf2_keyboard() {
        let mut kbd = I8042::new();
        kbd.write(DATA_OFFSET, 1, u32::from(KBD_CMD_IDENTIFY));
        assert_eq!(read_data(&mut kbd), Some(KBD_ACK));
        assert_eq!(read_data(&mut kbd), Some(0xAB));
        assert_eq!(read_data(&mut kbd), Some(0x83));
        kbd.write(DATA_OFFSET, 1, u32::from(KBD_CMD_SET_LEDS));
        kbd.write(DATA_OFFSET, 1, 0x07);
        assert_eq!(read_data(&mut kbd), Some(KBD_ACK));
        assert_eq!(read_data(&mut kbd), Some(KBD_ACK));
        assert_eq!(read_data(&mut kbd), None);
    }

    #[test]
    fn port_enable_and_disable_show_in_configuration() {
        let mut kbd = I8042::new();
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_DISABLE_AUX));
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_READ_CTR));
        assert_eq!(
            read_data(&mut kbd).unwrap() & CTR_AUX_DISABLED,
            CTR_AUX_DISABLED
        );
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_ENABLE_AUX));
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_READ_CTR));
        assert_eq!(read_data(&mut kbd).unwrap() & CTR_AUX_DISABLED, 0);
        assert_ne!(kbd.read(STATUS_OFFSET, 1) as u8 & STATUS_NOT_INHIBITED, 0);
    }

    #[test]
    fn absent_mouse_reports_no_device() {
        let mut kbd = I8042::new();
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_WRITE_AUX));
        kbd.write(DATA_OFFSET, 1, 0xFF);
        assert_eq!(read_data(&mut kbd), Some(AUX_NO_DEVICE));
    }
}
