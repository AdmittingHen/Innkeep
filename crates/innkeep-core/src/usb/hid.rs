// SPDX-License-Identifier: GPL-2.0-or-later
//! A USB HID tablet: an absolute pointer (three buttons and a wheel) that
//! every OS drives with its built-in HID driver, so the guest pointer
//! follows the host's exactly, in Windows too.

use std::sync::{Arc, Mutex};

use super::{Descriptors, Kick, Setup, Speed, Transfer, UsbDevice};
use crate::input::InputSink;

const GET_REPORT: u8 = 0x01;
const SET_IDLE: u8 = 0x0A;
const SET_PROTOCOL: u8 = 0x0B;
const DESC_HID: u8 = 0x21;
const DESC_REPORT: u8 = 0x22;
/// Coordinates are 0..=MAX on each axis.
const MAX: u32 = 0x7FFF;

/// Buttons (3), X and Y (absolute, 16 bits), wheel (relative, 8 bits).
const REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Buttons)
    0x19, 0x01, 0x29, 0x03, // Usage Minimum 1, Maximum 3
    0x15, 0x00, 0x25, 0x01, // Logical 0..1
    0x95, 0x03, 0x75, 0x01, // 3 x 1 bit
    0x81, 0x02, //     Input (Data, Var, Abs)
    0x95, 0x01, 0x75, 0x05, // padding: 1 x 5 bits
    0x81, 0x01, //     Input (Const)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, 0x09, 0x31, // Usage X, Y
    0x15, 0x00, 0x26, 0xFF, 0x7F, // Logical 0..32767
    0x35, 0x00, 0x46, 0xFF, 0x7F, // Physical 0..32767
    0x75, 0x10, 0x95, 0x02, // 2 x 16 bits
    0x81, 0x02, //     Input (Data, Var, Abs)
    0x09, 0x38, //     Usage (Wheel)
    0x15, 0x81, 0x25, 0x7F, // Logical -127..127
    0x35, 0x00, 0x45, 0x00, // Physical 0..0
    0x75, 0x08, 0x95, 0x01, // 1 x 8 bits
    0x81, 0x06, //     Input (Data, Var, Rel)
    0xC0, //   End Collection
    0xC0, // End Collection
];

#[derive(Default)]
struct State {
    x: u16,
    y: u16,
    buttons: u8,
    wheel: i32,
    changed: bool,
}

/// The host side: feeds pointer events to the tablet.
#[derive(Clone)]
pub struct TabletFeed {
    state: Arc<Mutex<State>>,
    kick: Arc<Mutex<Option<Kick>>>,
}

impl TabletFeed {
    fn changed(&self) {
        let k = self.kick.lock().expect("tablet lock").clone();
        if let Some(k) = k {
            k();
        }
    }
}

impl InputSink for TabletFeed {
    fn pointer(&self, x: u32, y: u32, width: u32, height: u32, buttons: u8) {
        {
            let mut s = self.state.lock().expect("tablet lock");
            let scale = |v: u32, size: u32| {
                (u64::from(v.min(size.saturating_sub(1))) * u64::from(MAX)
                    / u64::from(size.saturating_sub(1).max(1))) as u16
            };
            s.x = scale(x, width);
            s.y = scale(y, height);
            s.buttons = buttons & 7;
            s.changed = true;
        }
        self.changed();
    }

    fn wheel(&self, steps: i32) {
        {
            let mut s = self.state.lock().expect("tablet lock");
            s.wheel += steps;
            s.changed = true;
        }
        self.changed();
    }
}

pub struct Tablet {
    desc: Descriptors,
    state: Arc<Mutex<State>>,
    kick: Arc<Mutex<Option<Kick>>>,
}

impl Tablet {
    /// The device and the feed that drives it.
    pub fn new() -> (Self, TabletFeed) {
        let state = Arc::new(Mutex::new(State::default()));
        let kick = Arc::new(Mutex::new(None));
        let mut hid = vec![9, DESC_HID, 0x11, 0x01, 0, 1, DESC_REPORT];
        hid.extend_from_slice(&(REPORT_DESCRIPTOR.len() as u16).to_le_bytes());
        let config = Descriptors::config_descriptor(
            &[
                Descriptors::interface(0, 1, 3, 0, 0), // HID, no boot protocol
                hid,
                Descriptors::endpoint(0x81, 0x03, 8, 4), // interrupt IN, every 1 ms (high speed: 2^(4-1) microframes)
            ],
            1,
            0xA0, // bus powered, remote wakeup
            50,
        );
        let tablet = Self {
            desc: Descriptors {
                device: Descriptors::device_descriptor(0x0627, 0x0001, 0, 64),
                config,
                strings: vec!["Innkeep".into(), "Innkeep USB Tablet".into(), "42".into()],
                configuration: 0,
            },
            state: Arc::clone(&state),
            kick: Arc::clone(&kick),
        };
        (tablet, TabletFeed { state, kick })
    }

    fn report(&self, s: &mut State) -> [u8; 6] {
        let w = s.wheel.clamp(-127, 127);
        s.wheel -= w;
        s.changed = s.wheel != 0;
        let x = s.x.to_le_bytes();
        let y = s.y.to_le_bytes();
        [s.buttons, x[0], x[1], y[0], y[1], w as i8 as u8]
    }
}

impl UsbDevice for Tablet {
    fn speed(&self) -> Speed {
        Speed::High
    }

    fn name(&self) -> String {
        "USB tablet".into()
    }

    fn set_kick(&mut self, kick: Kick) {
        *self.kick.lock().expect("tablet lock") = Some(kick);
    }

    fn control(&mut self, setup: &Setup, data: &mut Vec<u8>) -> Result<(), ()> {
        // HID class descriptors are fetched with a standard GET_DESCRIPTOR
        // to the interface.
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
                let mut s = self.state.lock().expect("tablet lock");
                let r = self.report(&mut s);
                data.clear();
                data.extend_from_slice(&r[..r.len().min(usize::from(setup.length))]);
                Ok(())
            }
            (1, SET_IDLE) | (1, SET_PROTOCOL) => Ok(()),
            _ => Err(()),
        }
    }

    fn data_in(&mut self, ep: u8, buf: &mut [u8]) -> Transfer {
        if ep != 1 {
            return Transfer::Stall;
        }
        let mut s = self.state.lock().expect("tablet lock");
        if !s.changed {
            return Transfer::Nak;
        }
        let r = self.report(&mut s);
        let n = r.len().min(buf.len());
        buf[..n].copy_from_slice(&r[..n]);
        Transfer::Done(n)
    }

    fn data_out(&mut self, _ep: u8, _data: &[u8]) -> Transfer {
        Transfer::Stall
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_follow_the_pointer() {
        let (mut t, feed) = Tablet::new();
        let mut buf = [0u8; 8];
        assert_eq!(t.data_in(1, &mut buf), Transfer::Nak);
        feed.pointer(1023, 0, 1024, 768, 1);
        assert_eq!(t.data_in(1, &mut buf), Transfer::Done(6));
        assert_eq!(&buf[..6], &[1, 0xFF, 0x7F, 0, 0, 0]);
        assert_eq!(t.data_in(1, &mut buf), Transfer::Nak);
        feed.wheel(-1);
        assert_eq!(t.data_in(1, &mut buf), Transfer::Done(6));
        assert_eq!(buf[5], 0xFF);
        // The report descriptor is served to the interface.
        let setup = Setup {
            request_type: 0x81,
            request: super::super::GET_DESCRIPTOR,
            value: (u16::from(DESC_REPORT)) << 8,
            index: 0,
            length: 255,
        };
        let mut data = Vec::new();
        t.control(&setup, &mut data).unwrap();
        assert_eq!(data, REPORT_DESCRIPTOR);
        // The configuration holds the HID descriptor at the right place.
        assert_eq!(t.desc.config[19], DESC_HID);
    }
}
