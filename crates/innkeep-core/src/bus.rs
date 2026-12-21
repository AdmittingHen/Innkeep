// SPDX-License-Identifier: GPL-2.0-or-later
//! The x86 I/O-port bus that routes guest `IN`/`OUT` to device models.

/// What the VMM should do after a device access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceAction {
    Continue,
    /// The guest asked to power off with this exit code.
    PowerOff(u32),
    /// The guest asked to reset the machine (e.g. through the keyboard
    /// controller, which is how Linux reboots with `reboot=k`).
    Reset,
}

/// A device that answers on a range of I/O ports.
pub trait PioDevice: Send {
    /// `offset` is relative to the device's base port.
    fn read(&mut self, offset: u16, size: u8) -> u32;
    fn write(&mut self, offset: u16, size: u8, value: u32) -> DeviceAction;
}

struct Mapping {
    base: u16,
    len: u16,
    device: Box<dyn PioDevice>,
}

#[derive(Default)]
pub struct PioBus {
    mappings: Vec<Mapping>,
}

impl PioBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Maps `device` at ports `base..base + len`. Panics on overlap, which is
    /// always a VMM bug rather than a guest error.
    pub fn insert(&mut self, base: u16, len: u16, device: Box<dyn PioDevice>) {
        let end = u32::from(base) + u32::from(len);
        for m in &self.mappings {
            let m_end = u32::from(m.base) + u32::from(m.len);
            assert!(
                end <= u32::from(m.base) || u32::from(base) >= m_end,
                "I/O port range {base:#x}+{len} overlaps {:#x}+{}",
                m.base,
                m.len
            );
        }
        self.mappings.push(Mapping { base, len, device });
    }

    fn find(&mut self, port: u16) -> Option<(&mut Mapping, u16)> {
        self.mappings.iter_mut().find_map(|m| {
            let off = port.wrapping_sub(m.base);
            (port >= m.base && off < m.len).then_some((m, off))
        })
    }

    /// Reads from `port`. Unmapped ports read as all ones, like real hardware.
    pub fn read(&mut self, port: u16, size: u8) -> u32 {
        match self.find(port) {
            Some((m, off)) => m.device.read(off, size),
            None => match size {
                1 => 0xFF,
                2 => 0xFFFF,
                _ => 0xFFFF_FFFF,
            },
        }
    }

    /// Writes to `port`. Writes to unmapped ports are ignored.
    pub fn write(&mut self, port: u16, size: u8, value: u32) -> DeviceAction {
        match self.find(port) {
            Some((m, off)) => m.device.write(off, size, value),
            None => DeviceAction::Continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Latch(u32);
    impl PioDevice for Latch {
        fn read(&mut self, offset: u16, _size: u8) -> u32 {
            self.0 + u32::from(offset)
        }
        fn write(&mut self, _offset: u16, _size: u8, value: u32) -> DeviceAction {
            self.0 = value;
            DeviceAction::Continue
        }
    }

    #[test]
    fn routes_by_port_and_offset() {
        let mut bus = PioBus::new();
        bus.insert(0x100, 4, Box::new(Latch(10)));
        assert_eq!(bus.read(0x102, 1), 12);
        bus.write(0x100, 1, 50);
        assert_eq!(bus.read(0x103, 1), 53);
        assert_eq!(bus.read(0x104, 1), 0xFF);
        assert_eq!(bus.read(0x0FF, 2), 0xFFFF);
    }

    #[test]
    #[should_panic(expected = "overlaps")]
    fn rejects_overlap() {
        let mut bus = PioBus::new();
        bus.insert(0x100, 8, Box::new(Latch(0)));
        bus.insert(0x104, 8, Box::new(Latch(0)));
    }
}
