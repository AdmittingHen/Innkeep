// SPDX-License-Identifier: GPL-2.0-or-later
//! Keyboard and pointer input from the host (VNC, a window) to the guest.
//!
//! Keys are named by Linux input key codes (`KEY_A` = 30, ...), the same
//! numbering virtio-input uses. They are close to PC scancode set 1, which
//! the PS/2 keyboard sends.

pub mod keysym;

use std::sync::{Arc, Mutex};

/// A device that takes host input.
pub trait InputSink: Send + Sync {
    /// Key `key` (a Linux key code) went down or up.
    fn key(&self, _key: u16, _down: bool) {}
    /// The pointer moved to `x`, `y` on a `width` x `height` screen with
    /// these buttons held (bit 0 left, 1 middle, 2 right).
    fn pointer(&self, _x: u32, _y: u32, _width: u32, _height: u32, _buttons: u8) {}
    /// The wheel turned: positive is up (away from the user).
    fn wheel(&self, _steps: i32) {}
}

/// Hands each input event to every connected device.
#[derive(Clone, Default)]
pub struct Input {
    sinks: Arc<Mutex<Vec<Arc<dyn InputSink>>>>,
}

impl Input {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn connect(&self, sink: Arc<dyn InputSink>) {
        self.sinks.lock().expect("input lock").push(sink);
    }

    fn each(&self, f: impl Fn(&dyn InputSink)) {
        for s in self.sinks.lock().expect("input lock").iter() {
            f(s.as_ref());
        }
    }

    pub fn key(&self, key: u16, down: bool) {
        self.each(|s| s.key(key, down));
    }

    pub fn pointer(&self, x: u32, y: u32, width: u32, height: u32, buttons: u8) {
        self.each(|s| s.pointer(x, y, width, height, buttons));
    }

    pub fn wheel(&self, steps: i32) {
        self.each(|s| s.wheel(steps));
    }
}

/// Linux key codes for keys whose set-1 scancode has an 0xE0 prefix,
/// paired with the second byte.
const EXTENDED_SET1: &[(u16, u8)] = &[
    (96, 0x1C),  // KP Enter
    (97, 0x1D),  // Right Ctrl
    (98, 0x35),  // KP /
    (99, 0x37),  // SysRq / Print Screen
    (100, 0x38), // Right Alt
    (102, 0x47), // Home
    (103, 0x48), // Up
    (104, 0x49), // Page Up
    (105, 0x4B), // Left
    (106, 0x4D), // Right
    (107, 0x4F), // End
    (108, 0x50), // Down
    (109, 0x51), // Page Down
    (110, 0x52), // Insert
    (111, 0x53), // Delete
    (125, 0x5B), // Left Meta (Windows)
    (126, 0x5C), // Right Meta
    (127, 0x5D), // Menu
];

/// PC scancode set 1 bytes for pressing (`down`) or releasing a key, or
/// `None` for keys a PC keyboard doesn't have.
pub fn set1_scancode(key: u16, down: bool) -> Option<Vec<u8>> {
    let release = if down { 0 } else { 0x80 };
    if key == 119 {
        // Pause: a press-only sequence.
        return down.then(|| vec![0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5]);
    }
    if (1..=88).contains(&key) {
        return Some(vec![key as u8 | release]);
    }
    EXTENDED_SET1
        .iter()
        .find(|&&(k, _)| k == key)
        .map(|&(_, code)| vec![0xE0, code | release])
}

/// Converts a QEMU "qnum" (set-1 scancode with the 0xE0 prefix folded into
/// bit 7, as sent by VNC's QEMU extended key event) to a Linux key code.
pub fn qnum_to_key(qnum: u32) -> Option<u16> {
    if qnum & 0x80 == 0 {
        return (1..=88).contains(&qnum).then_some(qnum as u16);
    }
    let code = (qnum & 0x7F) as u8;
    EXTENDED_SET1
        .iter()
        .find(|&&(_, c)| c == code)
        .map(|&(k, _)| k)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scancodes() {
        assert_eq!(set1_scancode(30, true), Some(vec![0x1E])); // A
        assert_eq!(set1_scancode(30, false), Some(vec![0x9E]));
        assert_eq!(set1_scancode(103, true), Some(vec![0xE0, 0x48])); // Up
        assert_eq!(set1_scancode(103, false), Some(vec![0xE0, 0xC8]));
        assert_eq!(set1_scancode(240, true), None);
        assert_eq!(set1_scancode(119, false), None);
    }

    #[test]
    fn qnums() {
        assert_eq!(qnum_to_key(0x1E), Some(30));
        assert_eq!(qnum_to_key(0xC8), Some(103));
        assert_eq!(qnum_to_key(0x9C), Some(96));
        assert_eq!(qnum_to_key(0x00), None);
    }

    struct Rec(Mutex<Vec<(u16, bool)>>);
    impl InputSink for Rec {
        fn key(&self, key: u16, down: bool) {
            self.0.lock().unwrap().push((key, down));
        }
    }

    #[test]
    fn input_reaches_every_sink() {
        let input = Input::new();
        let (a, b) = (
            Arc::new(Rec(Mutex::new(vec![]))),
            Arc::new(Rec(Mutex::new(vec![]))),
        );
        input.connect(a.clone());
        input.connect(b.clone());
        input.key(28, true);
        input.pointer(1, 2, 3, 4, 0);
        assert_eq!(*a.0.lock().unwrap(), vec![(28, true)]);
        assert_eq!(*b.0.lock().unwrap(), vec![(28, true)]);
    }
}
