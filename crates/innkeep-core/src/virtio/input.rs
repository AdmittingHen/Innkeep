// SPDX-License-Identifier: GPL-2.0-or-later
//! virtio-input (virtio 1.x, section 5.8) devices:
//! - a tablet (absolute pointer): the guest's pointer follows the host's
//!   exactly, with no acceleration or drift, unlike a relative PS/2 mouse;
//! - a keyboard, which UEFI firmware (OVMF's VirtioInputDxe) can use.
//!
//! Linux drives them with `virtio_input`; Windows with the virtio-win drivers.

use std::collections::VecDeque;

use super::{read_config_bytes, Queue, VirtioDevice, F_VERSION_1};
use crate::memory::GuestMemory;

pub const TYPE_INPUT: u32 = 18;

const EVENT_QUEUE: usize = 0;
const STATUS_QUEUE: usize = 1;
const QUEUE_SIZE: u16 = 64;

// Configuration selectors.
const CFG_ID_NAME: u8 = 0x01;
const CFG_ID_SERIAL: u8 = 0x02;
const CFG_ID_DEVIDS: u8 = 0x03;
const CFG_PROP_BITS: u8 = 0x10;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

// Linux input event types and codes.
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const REL_WHEEL: u16 = 0x08;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;

/// Range of the absolute axes.
pub const ABS_MAX: u32 = 0x7FFF;
/// Highest key code the keyboard reports.
const MAX_KEY: u16 = 127;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Tablet,
    Keyboard,
}
/// Events held while the guest has no buffers posted.
const MAX_PENDING: usize = 1024;

/// One `virtio_input_event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub kind: u16,
    pub code: u16,
    pub value: u32,
}

impl Event {
    fn bytes(self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[0..2].copy_from_slice(&self.kind.to_le_bytes());
        b[2..4].copy_from_slice(&self.code.to_le_bytes());
        b[4..8].copy_from_slice(&self.value.to_le_bytes());
        b
    }
}

/// Kept under its old name: most uses are the tablet.
pub type VirtioTablet = VirtioInput;

pub struct VirtioInput {
    kind: Kind,
    select: u8,
    subsel: u8,
    pending: VecDeque<Event>,
    buttons: u8,
    last: Option<(u32, u32)>,
}

fn bitmap(codes: &[u16]) -> Vec<u8> {
    let len = codes
        .iter()
        .map(|&c| usize::from(c) / 8 + 1)
        .max()
        .unwrap_or(0);
    let mut b = vec![0u8; len];
    for &c in codes {
        b[usize::from(c) / 8] |= 1 << (c % 8);
    }
    b
}

impl VirtioInput {
    /// An absolute pointing device.
    pub fn new() -> Self {
        Self::with_kind(Kind::Tablet)
    }

    pub fn keyboard() -> Self {
        Self::with_kind(Kind::Keyboard)
    }

    fn with_kind(kind: Kind) -> Self {
        Self {
            kind,
            select: 0,
            subsel: 0,
            pending: VecDeque::new(),
            buttons: 0,
            last: None,
        }
    }

    /// The `u` union for the current selection (empty: not supported).
    fn selected(&self) -> Vec<u8> {
        if self.kind == Kind::Keyboard {
            return match (self.select, self.subsel) {
                (CFG_ID_NAME, _) => b"Innkeep Keyboard".to_vec(),
                (CFG_ID_SERIAL, _) => b"0".to_vec(),
                (CFG_ID_DEVIDS, _) => [6u16, 0x1AF4, 0x1101, 1]
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect(),
                (CFG_EV_BITS, s) if u16::from(s) == EV_KEY => {
                    bitmap(&(1..=MAX_KEY).collect::<Vec<_>>())
                }
                _ => Vec::new(),
            };
        }
        match (self.select, self.subsel) {
            (CFG_ID_NAME, _) => b"Innkeep Tablet".to_vec(),
            (CFG_ID_SERIAL, _) => b"0".to_vec(),
            (CFG_ID_DEVIDS, _) => {
                // Bus type virtual (6), vendor/product/version.
                [6u16, 0x1AF4, 0x1100, 1]
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect()
            }
            (CFG_PROP_BITS, _) => Vec::new(),
            (CFG_EV_BITS, s) => match u16::from(s) {
                EV_KEY => bitmap(&[BTN_LEFT, BTN_RIGHT, BTN_MIDDLE]),
                EV_REL => bitmap(&[REL_WHEEL]),
                EV_ABS => bitmap(&[ABS_X, ABS_Y]),
                _ => Vec::new(),
            },
            (CFG_ABS_INFO, s) if u16::from(s) == ABS_X || u16::from(s) == ABS_Y => {
                // min, max, fuzz, flat, res
                [0u32, ABS_MAX, 0, 0, 0]
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    fn push(&mut self, kind: u16, code: u16, value: u32) {
        if self.pending.len() < MAX_PENDING {
            self.pending.push_back(Event { kind, code, value });
        }
    }

    /// Queues a pointer position (scaled to the screen) and button state.
    pub fn pointer(&mut self, x: u32, y: u32, width: u32, height: u32, buttons: u8) {
        let scale = |v: u32, size: u32| {
            if size <= 1 {
                0
            } else {
                (u64::from(v.min(size - 1)) * u64::from(ABS_MAX) / u64::from(size - 1)) as u32
            }
        };
        let pos = (scale(x, width), scale(y, height));
        if self.last != Some(pos) {
            self.push(EV_ABS, ABS_X, pos.0);
            self.push(EV_ABS, ABS_Y, pos.1);
            self.last = Some(pos);
        }
        for (bit, code) in [(0, BTN_LEFT), (1, BTN_MIDDLE), (2, BTN_RIGHT)] {
            let (was, now) = (self.buttons >> bit & 1, buttons >> bit & 1);
            if was != now {
                self.push(EV_KEY, code, u32::from(now));
            }
        }
        self.buttons = buttons;
        self.push(EV_SYN, SYN_REPORT, 0);
    }

    /// Queues a key press or release (Linux key code).
    pub fn key(&mut self, key: u16, down: bool) {
        if self.kind == Kind::Keyboard && (1..=MAX_KEY).contains(&key) {
            self.push(EV_KEY, key, u32::from(down));
            self.push(EV_SYN, SYN_REPORT, 0);
        }
    }

    /// Queues wheel steps (positive is up).
    pub fn wheel(&mut self, steps: i32) {
        self.push(EV_REL, REL_WHEEL, steps as u32);
        self.push(EV_SYN, SYN_REPORT, 0);
    }

    /// Moves pending events into the guest's buffers. Returns whether any
    /// buffer was used (so the guest should be interrupted).
    pub fn flush(&mut self, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        let Some(queue) = queues.get_mut(EVENT_QUEUE) else {
            return false;
        };
        let mut used = false;
        while let Some(&event) = self.pending.front() {
            let Some(chain) = queue.pop(mem) else { break };
            let n = chain.write_all(mem, &event.bytes());
            queue.add_used(mem, chain.head, n as u32);
            self.pending.pop_front();
            used = true;
        }
        used
    }
}

impl Default for VirtioInput {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioDevice for VirtioInput {
    fn device_type(&self) -> u32 {
        TYPE_INPUT
    }

    fn features(&self) -> u64 {
        F_VERSION_1
    }

    fn queue_max_sizes(&self) -> Vec<u16> {
        vec![QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let u = self.selected();
        let mut cfg = vec![0u8; 8 + 128];
        cfg[0] = self.select;
        cfg[1] = self.subsel;
        cfg[2] = u.len().min(128) as u8;
        cfg[8..8 + u.len().min(128)].copy_from_slice(&u[..u.len().min(128)]);
        read_config_bytes(&cfg, offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            match offset + i as u64 {
                0 => self.select = b,
                1 => self.subsel = b,
                _ => {}
            }
        }
    }

    fn process_queue(&mut self, index: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        match index {
            EVENT_QUEUE => self.flush(queues, mem),
            STATUS_QUEUE => {
                // LED and similar status from the guest: accept and ignore.
                let Some(q) = queues.get_mut(STATUS_QUEUE) else {
                    return false;
                };
                let mut used = false;
                while let Some(chain) = q.pop(mem) {
                    q.add_used(mem, chain.head, 0);
                    used = true;
                }
                used
            }
            _ => false,
        }
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.buttons = 0;
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::super::queue::tests::TestDriver;
    use super::*;

    fn config(t: &mut VirtioTablet, select: u8, subsel: u8) -> Vec<u8> {
        t.write_config(0, &[select, subsel]);
        let mut size = [0u8];
        t.read_config(2, &mut size);
        let mut u = vec![0u8; usize::from(size[0])];
        t.read_config(8, &mut u);
        u
    }

    #[test]
    fn describes_itself_as_a_tablet() {
        let mut t = VirtioTablet::new();
        assert_eq!(config(&mut t, CFG_ID_NAME, 0), b"Innkeep Tablet");
        // No keyboard keys, so firmware doesn't take it for a keyboard.
        assert!(config(&mut t, CFG_EV_BITS, EV_KEY as u8)[..16]
            .iter()
            .all(|&b| b == 0));
        assert_eq!(config(&mut t, CFG_EV_BITS, EV_ABS as u8), vec![0b11]);
        let keys = config(&mut t, CFG_EV_BITS, EV_KEY as u8);
        assert_eq!(keys.len(), 0x112 / 8 + 1);
        assert_eq!(keys[0x110 / 8], 0b111);
        let abs = config(&mut t, CFG_ABS_INFO, ABS_X as u8);
        assert_eq!(u32::from_le_bytes(abs[4..8].try_into().unwrap()), ABS_MAX);
        assert!(config(&mut t, CFG_EV_BITS, 0x05).is_empty());
    }

    #[test]
    fn keyboard_reports_keys() {
        let mut k = VirtioInput::keyboard();
        assert_eq!(config(&mut k, CFG_ID_NAME, 0), b"Innkeep Keyboard");
        let keys = config(&mut k, CFG_EV_BITS, EV_KEY as u8);
        assert_eq!(keys.len(), 16);
        assert_eq!(keys[0], 0xFE); // keys 1-7
        assert!(config(&mut k, CFG_EV_BITS, EV_ABS as u8).is_empty());
        k.key(30, true);
        assert_eq!(
            k.pending.iter().copied().collect::<Vec<_>>(),
            vec![
                Event {
                    kind: EV_KEY,
                    code: 30,
                    value: 1
                },
                Event {
                    kind: EV_SYN,
                    code: SYN_REPORT,
                    value: 0
                }
            ]
        );
    }

    #[test]
    fn pointer_events_fill_guest_buffers() {
        let mut t = VirtioTablet::new();
        let mem = GuestMemory::new(1 << 20).unwrap();
        let mut ev = TestDriver::new(0x1000, 0x2000, 0x3000, 16);
        let mut queues = vec![ev.queue(), Queue::new(16)];
        t.pointer(399, 0, 800, 600, 1);
        // No buffers yet: events wait.
        assert!(!t.flush(&mut queues, &mem));
        for i in 0..8 {
            ev.post(&mem, &[(0x10000 + i * 8, 8, true)]);
        }
        assert!(t.process_queue(EVENT_QUEUE, &mut queues, &mem));
        assert_eq!(ev.used_idx(&mem), 4); // X, Y, BTN_LEFT, SYN
        let read = |i: u64| {
            let mut b = [0u8; 8];
            mem.read(0x10000 + i * 8, &mut b).unwrap();
            (
                u16::from_le_bytes([b[0], b[1]]),
                u16::from_le_bytes([b[2], b[3]]),
                u32::from_le_bytes(b[4..8].try_into().unwrap()),
            )
        };
        assert_eq!(read(0), (EV_ABS, ABS_X, 399 * ABS_MAX / 799));
        assert_eq!(read(1), (EV_ABS, ABS_Y, 0));
        assert_eq!(read(2), (EV_KEY, BTN_LEFT, 1));
        assert_eq!(read(3), (EV_SYN, SYN_REPORT, 0));
    }
}
