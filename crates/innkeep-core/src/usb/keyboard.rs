// SPDX-License-Identifier: GPL-2.0-or-later
//! A USB HID keyboard speaking the boot protocol, so UEFI firmware and boot
//! loaders (which only drive boot keyboards) can be typed into, as well as
//! every operating system.

use std::sync::{Arc, Mutex};

use super::{Descriptors, Kick, Setup, Speed, Transfer, UsbDevice};
use crate::input::InputSink;

const GET_REPORT: u8 = 0x01;
const GET_IDLE: u8 = 0x02;
const GET_PROTOCOL: u8 = 0x03;
const SET_REPORT: u8 = 0x09;
const SET_IDLE: u8 = 0x0A;
const SET_PROTOCOL: u8 = 0x0B;
const DESC_HID: u8 = 0x21;
const DESC_REPORT: u8 = 0x22;

/// The standard boot keyboard report: modifiers, reserved, six keys (and
/// five LEDs out).
const REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x06, // Usage (Keyboard)
    0xA1, 0x01, // Collection (Application)
    0x05, 0x07, //   Usage Page (Key Codes)
    0x19, 0xE0, 0x29, 0xE7, // Usage Minimum 224, Maximum 231
    0x15, 0x00, 0x25, 0x01, // Logical 0..1
    0x75, 0x01, 0x95, 0x08, // 8 x 1 bit
    0x81, 0x02, //   Input (Data, Var, Abs): modifiers
    0x95, 0x01, 0x75, 0x08, // 1 x 8 bits
    0x81, 0x01, //   Input (Const): reserved
    0x95, 0x05, 0x75, 0x01, // 5 x 1 bit
    0x05, 0x08, //   Usage Page (LEDs)
    0x19, 0x01, 0x29, 0x05, // Usage Minimum 1, Maximum 5
    0x91, 0x02, //   Output (Data, Var, Abs): LEDs
    0x95, 0x01, 0x75, 0x03, // 1 x 3 bits
    0x91, 0x01, //   Output (Const)
    0x95, 0x06, 0x75, 0x08, // 6 x 8 bits
    0x15, 0x00, 0x25, 0x65, // Logical 0..101
    0x05, 0x07, //   Usage Page (Key Codes)
    0x19, 0x00, 0x29, 0x65, // Usage Minimum 0, Maximum 101
    0x81, 0x00, //   Input (Data, Array): keys
    0xC0, // End Collection
];

/// Linux key code to HID usage (keyboard page); 0 for none.
fn usage(key: u16) -> u8 {
    const T: [u8; 128] = [
        0, 41, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 45, 46, 42, 43, // 0-15
        20, 26, 8, 21, 23, 28, 24, 12, 18, 19, 47, 48, 40, 0, 4, 22, // 16-31
        7, 9, 10, 11, 13, 14, 15, 51, 52, 53, 0, 49, 29, 27, 6, 25, // 32-47
        5, 17, 16, 54, 55, 56, 0, 85, 0, 44, 57, 58, 59, 60, 61, 62, // 48-63
        63, 64, 65, 66, 67, 83, 71, 95, 96, 97, 86, 92, 93, 94, 87, 89, // 64-79
        90, 91, 98, 99, 0, 0, 100, 68, 69, 0, 0, 0, 0, 0, 0, 0, // 80-95
        88, 0, 84, 70, 0, 0, 74, 82, 75, 80, 79, 77, 81, 78, 73, 76, // 96-111
        0, 0, 0, 0, 0, 0, 0, 72, 0, 0, 0, 0, 0, 0, 0, 101, // 112-127
    ];
    T.get(usize::from(key)).copied().unwrap_or(0)
}

/// Modifier bit for a Linux key code.
fn modifier(key: u16) -> u8 {
    match key {
        29 => 0x01,  // left ctrl
        42 => 0x02,  // left shift
        56 => 0x04,  // left alt
        125 => 0x08, // left meta
        97 => 0x10,  // right ctrl
        54 => 0x20,  // right shift
        100 => 0x40, // right alt
        126 => 0x80, // right meta
        _ => 0,
    }
}

#[derive(Default)]
struct State {
    modifiers: u8,
    keys: Vec<u8>,
    changed: bool,
}

/// The host side: feeds key presses to the keyboard.
#[derive(Clone)]
pub struct KeyboardFeed {
    state: Arc<Mutex<State>>,
    kick: Arc<Mutex<Option<Kick>>>,
}

impl InputSink for KeyboardFeed {
    fn key(&self, key: u16, down: bool) {
        {
            let mut s = self.state.lock().expect("keyboard lock");
            let m = modifier(key);
            if m != 0 {
                if down {
                    s.modifiers |= m;
                } else {
                    s.modifiers &= !m;
                }
            } else {
                let u = usage(key);
                if u == 0 {
                    return;
                }
                if down {
                    if !s.keys.contains(&u) {
                        s.keys.push(u);
                    }
                } else {
                    s.keys.retain(|&k| k != u);
                }
            }
            s.changed = true;
        }
        let k = self.kick.lock().expect("keyboard lock").clone();
        if let Some(k) = k {
            k();
        }
    }
}

pub struct Keyboard {
    desc: Descriptors,
    state: Arc<Mutex<State>>,
    kick: Arc<Mutex<Option<Kick>>>,
    protocol: u8,
    idle: u8,
}

impl Keyboard {
    /// The device and the feed that drives it.
    pub fn new() -> (Self, KeyboardFeed) {
        let state = Arc::new(Mutex::new(State::default()));
        let kick = Arc::new(Mutex::new(None));
        let mut hid = vec![9, DESC_HID, 0x11, 0x01, 0, 1, DESC_REPORT];
        hid.extend_from_slice(&(REPORT_DESCRIPTOR.len() as u16).to_le_bytes());
        let config = Descriptors::config_descriptor(
            &[
                Descriptors::interface(0, 1, 3, 1, 1), // HID, boot keyboard
                hid,
                Descriptors::endpoint(0x81, 0x03, 8, 4),
            ],
            1,
            0xA0,
            50,
        );
        let kbd = Self {
            desc: Descriptors {
                device: Descriptors::device_descriptor(0x0627, 0x0002, 0, 64),
                config,
                strings: vec!["Innkeep".into(), "Innkeep USB Keyboard".into(), "43".into()],
                configuration: 0,
            },
            state: Arc::clone(&state),
            kick: Arc::clone(&kick),
            protocol: 1,
            idle: 0,
        };
        (kbd, KeyboardFeed { state, kick })
    }

    fn report(s: &mut State) -> [u8; 8] {
        s.changed = false;
        let mut r = [0u8; 8];
        r[0] = s.modifiers;
        if s.keys.len() > 6 {
            r[2..].fill(1); // ErrorRollOver
        } else {
            r[2..2 + s.keys.len()].copy_from_slice(&s.keys);
        }
        r
    }
}

impl UsbDevice for Keyboard {
    fn speed(&self) -> Speed {
        Speed::High
    }

    fn name(&self) -> String {
        "USB keyboard".into()
    }

    fn set_kick(&mut self, kick: Kick) {
        *self.kick.lock().expect("keyboard lock") = Some(kick);
    }

    fn control(&mut self, setup: &Setup, data: &mut Vec<u8>) -> Result<(), ()> {
        self.control_inner(setup, data)
    }

    fn data_in(&mut self, ep: u8, buf: &mut [u8]) -> Transfer {
        if ep != 1 {
            return Transfer::Stall;
        }
        let mut s = self.state.lock().expect("keyboard lock");
        if !s.changed {
            return Transfer::Nak;
        }
        let r = Self::report(&mut s);
        let n = r.len().min(buf.len());
        buf[..n].copy_from_slice(&r[..n]);
        Transfer::Done(n)
    }

    fn data_out(&mut self, _ep: u8, _data: &[u8]) -> Transfer {
        Transfer::Stall
    }
}

impl Keyboard {
    fn control_inner(&mut self, setup: &Setup, data: &mut Vec<u8>) -> Result<(), ()> {
        if setup.kind() == 0 && setup.recipient() == 1 && setup.request == super::GET_DESCRIPTOR {
            let bytes = match (setup.value >> 8) as u8 {
                DESC_REPORT => REPORT_DESCRIPTOR.to_vec(),
                DESC_HID => self.desc.config[18..27].to_vec(),
                _ => return Err(()),
            };
            data.clear();
            data.extend_from_slice(&bytes[..bytes.len().min(usize::from(setup.length))]);
            return Ok(());
        }
        if let Some(r) = self.desc.standard(setup, data) {
            return r;
        }
        match (setup.kind(), setup.request) {
            (1, GET_REPORT) => {
                let r = Self::report(&mut self.state.lock().expect("keyboard lock"));
                data.clear();
                data.extend_from_slice(&r[..r.len().min(usize::from(setup.length))]);
                Ok(())
            }
            (1, GET_IDLE) => {
                data.clear();
                data.push(self.idle);
                Ok(())
            }
            (1, GET_PROTOCOL) => {
                data.clear();
                data.push(self.protocol);
                Ok(())
            }
            (1, SET_IDLE) => {
                self.idle = (setup.value >> 8) as u8;
                Ok(())
            }
            (1, SET_PROTOCOL) => {
                self.protocol = setup.value as u8;
                Ok(())
            }
            // LEDs: nothing to light.
            (1, SET_REPORT) => Ok(()),
            _ => Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_modifiers_make_boot_reports() {
        let (mut k, feed) = Keyboard::new();
        let mut buf = [0u8; 8];
        assert_eq!(k.data_in(1, &mut buf), Transfer::Nak);
        feed.key(42, true); // left shift
        feed.key(30, true); // A
        assert_eq!(k.data_in(1, &mut buf), Transfer::Done(8));
        assert_eq!(buf, [0x02, 0, 4, 0, 0, 0, 0, 0]);
        feed.key(30, false);
        feed.key(28, true); // Enter
        assert_eq!(k.data_in(1, &mut buf), Transfer::Done(8));
        assert_eq!(buf, [0x02, 0, 40, 0, 0, 0, 0, 0]);
        assert_eq!(k.data_in(1, &mut buf), Transfer::Nak);
        // Arrows, Escape, F-keys.
        assert_eq!(usage(103), 82);
        assert_eq!(usage(108), 81);
        assert_eq!(usage(1), 41);
        assert_eq!(usage(59), 58);
        assert_eq!(usage(88), 69);
        assert_eq!(usage(57), 44);
        assert_eq!(usage(11), 39);
        assert_eq!(usage(44), 29);
    }
}
