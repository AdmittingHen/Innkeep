// SPDX-License-Identifier: GPL-2.0-or-later
//! Buses that route guest accesses to device models: the x86 I/O-port bus
//! (`IN`/`OUT`) and the memory-mapped I/O bus (loads and stores to
//! addresses that aren't RAM).

use std::sync::{Arc, Mutex};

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

/// A device mapped into guest-physical address space.
pub trait MmioDevice: Send {
    /// Fills `data` from `offset` (relative to the device's base address).
    fn read(&mut self, offset: u64, data: &mut [u8]);
    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction;
}

struct MmioMapping {
    base: u64,
    len: u64,
    device: Box<dyn MmioDevice>,
}

#[derive(Default)]
pub struct MmioBus {
    mappings: Vec<MmioMapping>,
}

impl MmioBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Maps `device` at `base..base + len`. Panics on overlap (a VMM bug).
    pub fn insert(&mut self, base: u64, len: u64, device: Box<dyn MmioDevice>) {
        for m in &self.mappings {
            assert!(
                base + len <= m.base || base >= m.base + m.len,
                "MMIO range {base:#x}+{len:#x} overlaps {:#x}+{:#x}",
                m.base,
                m.len
            );
        }
        self.mappings.push(MmioMapping { base, len, device });
    }

    fn find(&mut self, addr: u64) -> Option<(&mut MmioMapping, u64)> {
        self.mappings.iter_mut().find_map(|m| {
            (addr >= m.base && addr - m.base < m.len).then(|| {
                let off = addr - m.base;
                (m, off)
            })
        })
    }

    /// Reads at `addr`. Unmapped addresses read as all ones.
    pub fn read(&mut self, addr: u64, data: &mut [u8]) {
        match self.find(addr) {
            Some((m, off)) => m.device.read(off, data),
            None => data.fill(0xFF),
        }
    }

    /// Writes at `addr`. Writes to unmapped addresses are dropped.
    pub fn write(&mut self, addr: u64, data: &[u8]) -> DeviceAction {
        match self.find(addr) {
            Some((m, off)) => m.device.write(off, data),
            None => DeviceAction::Continue,
        }
    }
}

/// A device shared between the bus and another owner (for example a thread
/// feeding it input). Map `Shared(device.clone())` on the bus.
pub struct Shared<T>(pub Arc<Mutex<T>>);

impl<T> Shared<T> {
    pub fn new(device: T) -> (Self, Arc<Mutex<T>>) {
        let inner = Arc::new(Mutex::new(device));
        (Self(Arc::clone(&inner)), inner)
    }
}

impl<T: PioDevice> PioDevice for Shared<T> {
    fn read(&mut self, offset: u16, size: u8) -> u32 {
        self.0
            .lock()
            .expect("device lock poisoned")
            .read(offset, size)
    }
    fn write(&mut self, offset: u16, size: u8, value: u32) -> DeviceAction {
        self.0
            .lock()
            .expect("device lock poisoned")
            .write(offset, size, value)
    }
}

impl<T: MmioDevice> MmioDevice for Shared<T> {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        self.0
            .lock()
            .expect("device lock poisoned")
            .read(offset, data)
    }
    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        self.0
            .lock()
            .expect("device lock poisoned")
            .write(offset, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ram(Vec<u8>);
    impl MmioDevice for Ram {
        fn read(&mut self, offset: u64, data: &mut [u8]) {
            let o = offset as usize;
            data.copy_from_slice(&self.0[o..o + data.len()]);
        }
        fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
            let o = offset as usize;
            self.0[o..o + data.len()].copy_from_slice(data);
            DeviceAction::Continue
        }
    }

    #[test]
    fn mmio_routes_and_unmapped_reads_all_ones() {
        let mut bus = MmioBus::new();
        bus.insert(0xD000_0000, 0x1000, Box::new(Ram(vec![0; 0x1000])));
        bus.write(0xD000_0010, &[1, 2, 3, 4]);
        let mut b = [0u8; 4];
        bus.read(0xD000_0010, &mut b);
        assert_eq!(b, [1, 2, 3, 4]);
        bus.read(0xD000_1000, &mut b);
        assert_eq!(b, [0xFF; 4]);
    }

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
