// SPDX-License-Identifier: GPL-2.0-or-later
//! A PCI bus: one segment, bus 0, up to 32 single-function devices.
//!
//! The guest reaches configuration space through the PC's "configuration
//! mechanism #1" ports (0xCF8 address, 0xCFC data). Device registers (BARs)
//! live in a memory window; the VMM assigns their addresses up front, as
//! firmware would, and follows the guest if it moves them.

pub mod config;
pub mod msix;
pub mod virtio_pci;

pub use config::{BarKind, ConfigSpace};
pub use virtio_pci::VirtioPci;

use crate::bus::{DeviceAction, MmioDevice, PioDevice};

/// I/O ports of configuration mechanism #1.
pub const PCI_CONFIG_PORT: u16 = 0xCF8;
pub const PCI_CONFIG_PORT_LEN: u16 = 8;

/// Guest-physical window for 32-bit device BARs, then PCIe configuration
/// space (ECAM). Same layout as Cloud Hypervisor, which the OVMF build for
/// VMMs expects.
pub const PCI_MMIO_BASE: u64 = 0xC000_0000;
pub const PCI_MMIO_SIZE: u64 = 0x2800_0000;
pub const PCI_ECAM_BASE: u64 = 0xE800_0000;
/// ECAM for bus 0: 32 devices x 8 functions x 4 KiB.
pub const PCI_ECAM_SIZE: u64 = 0x10_0000;
/// Space reserved per slot inside the window.
pub const PCI_SLOT_WINDOW: u64 = 0x10_0000;
pub const MAX_SLOTS: usize = 32;

/// First IOAPIC pin used for PCI INTx: slot `s` INTA goes to pin 15 + s.
pub const PCI_IRQ_BASE: u32 = 15;
/// Slots that get an INTx line (IOAPIC pins 16-23).
pub const PCI_INTX_SLOTS: usize = 8;

/// A device on the bus.
pub trait PciDevice: Send + std::any::Any {
    fn config(&self) -> &ConfigSpace;
    fn config_mut(&mut self) -> &mut ConfigSpace;
    /// Accesses inside BAR `bar` at `offset`.
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]);
    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) -> DeviceAction;
    /// Called after the guest writes configuration space (e.g. to enable
    /// MSI-X); the default does nothing.
    fn config_written(&mut self, _offset: usize) {}
}

/// The host bridge at 00:00.0. Linux checks for it to trust mechanism #1.
pub struct HostBridge {
    config: ConfigSpace,
}

impl Default for HostBridge {
    fn default() -> Self {
        // Intel vendor ID with the device ID Cloud Hypervisor's host bridge
        // uses; OVMF picks its memory layout from it. Operating systems only
        // care about the host-bridge class code.
        Self {
            config: ConfigSpace::new(0x8086, 0x0D57, 0x06_00_00, 0x00),
        }
    }
}

impl PciDevice for HostBridge {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }
    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }
    fn bar_read(&mut self, _bar: usize, _offset: u64, data: &mut [u8]) {
        data.fill(0xFF);
    }
    fn bar_write(&mut self, _bar: usize, _offset: u64, _data: &[u8]) -> DeviceAction {
        DeviceAction::Continue
    }
}

pub struct PciBus {
    slots: Vec<Option<Box<dyn PciDevice>>>,
    address: u32,
    /// Guest address where the BAR window (this bus as an MMIO device)
    /// is mapped.
    window: u64,
}

impl Default for PciBus {
    fn default() -> Self {
        Self::new()
    }
}

impl PciBus {
    /// A bus with the host bridge in slot 0.
    pub fn new() -> Self {
        let mut slots: Vec<Option<Box<dyn PciDevice>>> = (0..MAX_SLOTS).map(|_| None).collect();
        slots[0] = Some(Box::new(HostBridge::default()));
        Self {
            slots,
            address: 0,
            window: PCI_MMIO_BASE,
        }
    }

    /// A bus whose BAR window is mapped at `base` instead of
    /// [`PCI_MMIO_BASE`] (other boards put it elsewhere).
    pub fn with_window(base: u64) -> Self {
        Self {
            window: base,
            ..Self::new()
        }
    }

    /// A device in `slot`, if any (e.g. to reset it).
    pub fn device_dyn(&mut self, slot: usize) -> Option<&mut dyn PciDevice> {
        self.slots.get_mut(slot)?.as_deref_mut()
    }

    /// The next free slot number.
    pub fn next_slot(&self) -> Option<usize> {
        self.slots.iter().position(Option::is_none)
    }

    /// Where the BARs of a device in `slot` should go.
    pub fn slot_window(slot: usize) -> u64 {
        PCI_MMIO_BASE + slot as u64 * PCI_SLOT_WINDOW
    }

    /// The IOAPIC pin for INTA# of `slot`, if it has one.
    pub fn intx_irq(slot: usize) -> Option<u32> {
        (1..=PCI_INTX_SLOTS)
            .contains(&slot)
            .then(|| PCI_IRQ_BASE + slot as u32)
    }

    /// The device in `slot` as its concrete type (e.g. for a thread that
    /// feeds it network packets).
    pub fn device_mut<T: PciDevice>(&mut self, slot: usize) -> Option<&mut T> {
        let dev: &mut dyn PciDevice = self.slots.get_mut(slot)?.as_deref_mut()?;
        (dev as &mut dyn std::any::Any).downcast_mut::<T>()
    }

    pub fn insert(&mut self, slot: usize, device: Box<dyn PciDevice>) {
        assert!(self.slots[slot].is_none(), "PCI slot {slot} is taken");
        self.slots[slot] = Some(device);
    }

    /// (bus, slot, function, register byte offset) from the address register.
    fn decode(&self) -> Option<(usize, usize)> {
        let a = self.address;
        let enabled = a & 0x8000_0000 != 0;
        let bus = (a >> 16) & 0xFF;
        let slot = ((a >> 11) & 0x1F) as usize;
        let function = (a >> 8) & 0x7;
        let reg = (a & 0xFC) as usize;
        (enabled && bus == 0 && function == 0).then_some((slot, reg))
    }

    fn config_read(&mut self, byte: usize, data: &mut [u8]) {
        data.fill(0xFF);
        let Some((slot, reg)) = self.decode() else {
            return;
        };
        if let Some(dev) = self.slots[slot].as_mut() {
            let dword = dev.config().read_dword(reg);
            let bytes = dword.to_le_bytes();
            for (i, d) in data.iter_mut().enumerate() {
                if let Some(b) = bytes.get(byte + i) {
                    *d = *b;
                }
            }
        }
    }

    fn config_write(&mut self, byte: usize, data: &[u8]) {
        let Some((slot, reg)) = self.decode() else {
            return;
        };
        if let Some(dev) = self.slots[slot].as_mut() {
            let offset = reg + byte;
            dev.config_mut().write(offset, data);
            dev.config_written(offset);
        }
    }

    /// ECAM read: `offset` is relative to [`PCI_ECAM_BASE`].
    pub fn ecam_read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0xFF);
        let slot = ((offset >> 15) & 0x1F) as usize;
        let function = (offset >> 12) & 0x7;
        let reg = (offset & 0xFFF) as usize;
        if offset >= PCI_ECAM_SIZE || function != 0 {
            return;
        }
        let Some(dev) = self.slots[slot].as_ref() else {
            return;
        };
        if reg >= 0x100 {
            // No PCIe extended capabilities.
            data.fill(0);
            return;
        }
        let dword = dev.config().read_dword(reg & !3).to_le_bytes();
        for (i, d) in data.iter_mut().enumerate() {
            if let Some(b) = dword.get((reg & 3) + i) {
                *d = *b;
            }
        }
    }

    /// ECAM write: `offset` is relative to [`PCI_ECAM_BASE`].
    pub fn ecam_write(&mut self, offset: u64, data: &[u8]) {
        let slot = ((offset >> 15) & 0x1F) as usize;
        let function = (offset >> 12) & 0x7;
        let reg = (offset & 0xFFF) as usize;
        if offset >= PCI_ECAM_SIZE || function != 0 || reg >= 0x100 {
            return;
        }
        if let Some(dev) = self.slots[slot].as_mut() {
            dev.config_mut().write(reg, data);
            dev.config_written(reg);
        }
    }

    /// Finds the device and BAR that cover `addr`.
    fn bar_at(&mut self, addr: u64) -> Option<(&mut Box<dyn PciDevice>, usize, u64)> {
        self.slots.iter_mut().flatten().find_map(|dev| {
            let hit = dev.config().bar_containing(addr);
            hit.map(|(bar, off)| (dev, bar, off))
        })
    }
}

/// Configuration mechanism #1: 0xCF8 holds the address, 0xCFC-0xCFF the data.
impl PioDevice for PciBus {
    fn read(&mut self, offset: u16, size: u8) -> u32 {
        let mut data = [0u8; 4];
        let data = &mut data[..usize::from(size).min(4)];
        match offset {
            0 if size == 4 => return self.address,
            4..=7 => self.config_read(usize::from(offset - 4), data),
            _ => data.fill(0xFF),
        }
        let mut b = [0u8; 4];
        b[..data.len()].copy_from_slice(data);
        u32::from_le_bytes(b)
    }

    fn write(&mut self, offset: u16, size: u8, value: u32) -> DeviceAction {
        match offset {
            0 if size == 4 => self.address = value,
            // 0xCF9, the PC reset control register: bit 2 resets the CPU.
            1 if size == 1 && value & 0x04 != 0 => return DeviceAction::Reset,
            4..=7 => {
                let bytes = value.to_le_bytes();
                self.config_write(usize::from(offset - 4), &bytes[..usize::from(size).min(4)]);
            }
            _ => {}
        }
        DeviceAction::Continue
    }
}

/// The BAR window. Map it at [`PCI_MMIO_BASE`] (or the `with_window` base).
impl MmioDevice for PciBus {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match self.bar_at(self.window + offset) {
            Some((dev, bar, off)) => dev.bar_read(bar, off, data),
            None => data.fill(0xFF),
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        match self.bar_at(self.window + offset) {
            Some((dev, bar, off)) => dev.bar_write(bar, off, data),
            None => DeviceAction::Continue,
        }
    }
}

/// PCIe memory-mapped configuration space. Map it at [`PCI_ECAM_BASE`].
pub struct PciEcam(pub std::sync::Arc<std::sync::Mutex<PciBus>>);

impl MmioDevice for PciEcam {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        self.0.lock().expect("pci lock").ecam_read(offset, data);
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        self.0.lock().expect("pci lock").ecam_write(offset, data);
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecam_matches_mechanism_one() {
        let mut bus = PciBus::new();
        let mut v = [0u8; 4];
        bus.ecam_read(0, &mut v);
        assert_eq!(u32::from_le_bytes(v), 0x0D57_8086);
        bus.ecam_read(5 << 15, &mut v);
        assert_eq!(v, [0xFF; 4]);
        let mut w = [0u8; 2];
        bus.ecam_read(2, &mut w);
        assert_eq!(u16::from_le_bytes(w), 0x0D57);
        bus.ecam_read(0x100, &mut v);
        assert_eq!(v, [0; 4]);
    }

    #[test]
    fn cf9_resets() {
        let mut bus = PciBus::new();
        assert_eq!(PioDevice::write(&mut bus, 1, 1, 0x06), DeviceAction::Reset);
        assert_eq!(
            PioDevice::write(&mut bus, 1, 1, 0x02),
            DeviceAction::Continue
        );
    }

    fn cfg_addr(slot: u32, reg: u32) -> u32 {
        0x8000_0000 | (slot << 11) | reg
    }

    #[test]
    fn mechanism_one_reads_host_bridge_and_empty_slots() {
        let mut bus = PciBus::new();
        PioDevice::write(&mut bus, 0, 4, cfg_addr(0, 0));
        assert_eq!(PioDevice::read(&mut bus, 0, 4), cfg_addr(0, 0));
        assert_eq!(PioDevice::read(&mut bus, 4, 4), 0x0D57_8086);
        assert_eq!(PioDevice::read(&mut bus, 6, 2), 0x0D57);
        PioDevice::write(&mut bus, 0, 4, cfg_addr(0, 8));
        assert_eq!(PioDevice::read(&mut bus, 4, 4) >> 8, 0x06_00_00);
        PioDevice::write(&mut bus, 0, 4, cfg_addr(5, 0));
        assert_eq!(PioDevice::read(&mut bus, 4, 4), 0xFFFF_FFFF);
        // Disabled address: all ones.
        PioDevice::write(&mut bus, 0, 4, 0);
        assert_eq!(PioDevice::read(&mut bus, 4, 4), 0xFFFF_FFFF);
    }

    #[test]
    fn slot_windows_and_intx_pins() {
        assert_eq!(PciBus::slot_window(1), 0xC010_0000);
        assert_eq!(PciBus::intx_irq(1), Some(16));
        assert_eq!(PciBus::intx_irq(8), Some(23));
        assert_eq!(PciBus::intx_irq(9), None);
        assert_eq!(PciBus::intx_irq(0), None);
    }
}
