// SPDX-License-Identifier: GPL-2.0-or-later
//! An i8042 keyboard controller with a PS/2 keyboard (no mouse port).
//! - Keys from the host ([`I8042Keyboard`]) arrive as scancode set 1, which
//!   is what the guest sees with the controller's translation on (the
//!   default that Linux, Windows and firmware keep).
//! - Data waiting for the guest raises IRQ 1 when the guest has enabled the
//!   keyboard interrupt.
//! - The "pulse reset line" command resets the machine, which is how Linux
//!   reboots with `reboot=k` (and after a panic).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::backend::IrqLine;
use crate::bus::{DeviceAction, PioDevice};
use crate::input::{set1_scancode, InputSink};

/// ISA interrupt of the keyboard.
pub const KEYBOARD_IRQ: u32 = 1;
/// Key bytes held for the guest at most (a real keyboard holds 16 keys).
const MAX_KEY_BYTES: usize = 64;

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
const KBD_CMD_ENABLE: u8 = 0xF4;
const KBD_CMD_DISABLE: u8 = 0xF5;
const KBD_CMD_SET_DEFAULT: u8 = 0xF6;
/// MF2 keyboard ID.
const KBD_ID: [u8; 2] = [0xAB, 0x83];

/// Controller configuration byte at reset: keyboard interrupt on, system
/// flag set, scancode translation on.
const CTR_DEFAULT: u8 = 0x45;
const CTR_KBD_INTERRUPT: u8 = 0x01;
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

pub struct I8042 {
    output: VecDeque<u8>,
    ctr: u8,
    expect: Expect,
    last_was_command: bool,
    /// The keyboard sends keys (commands F4/F5 turn this on and off).
    scanning: bool,
    irq: Option<(Arc<dyn IrqLine>, u32)>,
    irq_raised: bool,
}

impl Default for I8042 {
    fn default() -> Self {
        Self {
            output: VecDeque::new(),
            ctr: CTR_DEFAULT,
            expect: Expect::KeyboardCommand,
            last_was_command: false,
            scanning: true,
            irq: None,
            irq_raised: false,
        }
    }
}

impl I8042 {
    pub fn new() -> Self {
        Self::default()
    }

    /// Connects the keyboard interrupt to line `irq` (normally IRQ 1).
    pub fn with_irq(mut self, line: Arc<dyn IrqLine>, irq: u32) -> Self {
        self.irq = Some((line, irq));
        self
    }

    /// A key went down or up on the host keyboard.
    pub fn key(&mut self, key: u16, down: bool) {
        if !self.scanning || self.ctr & CTR_KBD_DISABLED != 0 {
            return;
        }
        let Some(bytes) = set1_scancode(key, down) else {
            return;
        };
        if self.output.len() + bytes.len() <= MAX_KEY_BYTES {
            self.output.extend(bytes);
            self.update_irq();
        }
    }

    fn update_irq(&mut self) {
        let Some((line, irq)) = &self.irq else { return };
        let want = !self.output.is_empty() && self.ctr & CTR_KBD_INTERRUPT != 0;
        if want != self.irq_raised {
            line.set_level(*irq, want);
            self.irq_raised = want;
        }
    }

    fn pop_output(&mut self) -> u8 {
        let byte = self.output.pop_front().unwrap_or(0);
        // The ISA interrupt is edge-triggered: drop the line so that the
        // next byte, if any, raises a fresh interrupt.
        if self.irq_raised {
            if let Some((line, irq)) = &self.irq {
                line.set_level(*irq, false);
            }
            self.irq_raised = false;
        }
        self.update_irq();
        byte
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
        let action = self.handle_command(cmd);
        self.update_irq();
        action
    }

    fn handle_command(&mut self, cmd: u8) -> DeviceAction {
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
        let action = self.handle_data(byte);
        self.update_irq();
        action
    }

    fn handle_data(&mut self, byte: u8) -> DeviceAction {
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
                    KBD_CMD_RESET => {
                        self.scanning = true;
                        self.output.push_back(KBD_SELF_TEST_PASSED);
                    }
                    KBD_CMD_ENABLE | KBD_CMD_SET_DEFAULT => self.scanning = true,
                    KBD_CMD_DISABLE => self.scanning = false,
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
            DATA_OFFSET => u32::from(self.pop_output()),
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

/// Feeds host keys to a shared [`I8042`].
pub struct I8042Keyboard(pub Arc<Mutex<I8042>>);

impl InputSink for I8042Keyboard {
    fn key(&self, key: u16, down: bool) {
        self.0.lock().expect("i8042 lock").key(key, down);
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

    struct RecordingIrq(Mutex<Vec<bool>>);
    impl IrqLine for RecordingIrq {
        fn set_level(&self, _irq: u32, high: bool) {
            self.0.lock().unwrap().push(high);
        }
    }

    #[test]
    fn keys_arrive_as_set1_with_interrupts() {
        let irq = Arc::new(RecordingIrq(Mutex::new(vec![])));
        let mut kbd = I8042::new().with_irq(irq.clone(), KEYBOARD_IRQ);
        kbd.key(30, true); // A
        kbd.key(103, false); // Up released
        assert_eq!(read_data(&mut kbd), Some(0x1E));
        assert_eq!(read_data(&mut kbd), Some(0xE0));
        assert_eq!(read_data(&mut kbd), Some(0xC8));
        assert_eq!(read_data(&mut kbd), None);
        // Raised for the first byte, then a fresh edge for each later one.
        assert_eq!(
            *irq.0.lock().unwrap(),
            vec![true, false, true, false, true, false]
        );
    }

    #[test]
    fn disabled_keyboard_drops_keys() {
        let mut kbd = I8042::new();
        kbd.write(DATA_OFFSET, 1, u32::from(KBD_CMD_DISABLE));
        assert_eq!(read_data(&mut kbd), Some(KBD_ACK));
        kbd.key(30, true);
        assert_eq!(read_data(&mut kbd), None);
        kbd.write(DATA_OFFSET, 1, u32::from(KBD_CMD_ENABLE));
        assert_eq!(read_data(&mut kbd), Some(KBD_ACK));
        kbd.key(30, true);
        assert_eq!(read_data(&mut kbd), Some(0x1E));
    }

    #[test]
    fn absent_mouse_reports_no_device() {
        let mut kbd = I8042::new();
        kbd.write(STATUS_OFFSET, 1, u32::from(CMD_WRITE_AUX));
        kbd.write(DATA_OFFSET, 1, 0xFF);
        assert_eq!(read_data(&mut kbd), Some(AUX_NO_DEVICE));
    }
}
