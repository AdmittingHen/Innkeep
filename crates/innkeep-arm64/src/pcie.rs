// SPDX-License-Identifier: GPL-2.0-or-later
//! The PCIe host bridge, as on QEMU's `virt` board: generic ECAM
//! configuration space, a 32-bit memory window for BARs, INTx on four SPIs
//! (swizzled by slot) and MSIs through the GICv2m frame. Virtio devices can
//! go here (virtio-pci) instead of on virtio-mmio; UEFI firmware only puts
//! its screen on PCI display devices.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use innkeep_core::backend::IrqLine;
use innkeep_core::memory::GuestMemory;
use innkeep_core::pci::{PciBus, VirtioPci};
use innkeep_core::virtio::{Queue, VirtioDevice, VirtioMmio};

use crate::gic::{Gic, GicLines};

pub const PCIE_MMIO_BASE: u64 = 0x1000_0000;
pub const PCIE_MMIO_SIZE: u64 = 0x2eff_0000;
pub const PCIE_PIO_BASE: u64 = 0x3eff_0000;
pub const PCIE_PIO_SIZE: u64 = 0x1_0000;
pub const PCIE_ECAM_BASE: u64 = 0x3f00_0000;
/// Bus 0 only.
pub const PCIE_ECAM_SIZE: u64 = 0x10_0000;
/// INTA-INTD: SPIs 3-6.
pub const PCIE_FIRST_SPI: u32 = 3;
/// Space for each slot's BARs before the firmware or OS moves them.
const SLOT_WINDOW: u64 = 0x10_0000;

/// Where a device in `slot` starts its BARs.
pub fn slot_window(slot: usize) -> u64 {
    PCIE_MMIO_BASE + slot as u64 * SLOT_WINDOW
}

/// The SPI for INTA of `slot` (QEMU's swizzle).
pub fn intx_spi(slot: usize) -> u32 {
    PCIE_FIRST_SPI + (slot as u32 % 4)
}

/// A device's interrupt line: MSIs to the GIC, INTA shared with the other
/// devices on the same SPI (the line stays high while any of them asserts).
pub struct PciIrq {
    gic: Arc<Gic>,
    mine: AtomicBool,
    counts: Arc<[AtomicU32; 4]>,
    /// The device's requester ID (bus 0: slot << 3), which tags its MSIs
    /// for the ITS.
    rid: u32,
}

impl PciIrq {
    pub fn new(gic: Arc<Gic>, counts: Arc<[AtomicU32; 4]>, slot: usize) -> Self {
        Self {
            gic,
            mine: AtomicBool::new(false),
            counts,
            rid: (slot as u32) << 3,
        }
    }
}

impl IrqLine for PciIrq {
    fn set_level(&self, spi: u32, high: bool) {
        let Some(count) = spi
            .checked_sub(PCIE_FIRST_SPI)
            .and_then(|i| self.counts.get(i as usize))
        else {
            return;
        };
        if self.mine.swap(high, Ordering::AcqRel) == high {
            return;
        }
        let n = if high {
            count.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            count.fetch_sub(1, Ordering::AcqRel) - 1
        };
        self.gic.set_spi(spi as usize, n > 0);
    }

    fn signal_msi(&self, address: u64, data: u32) {
        if address == crate::ITS_BASE + crate::gic::its::TRANSLATER {
            self.gic.its_translate(self.rid, data);
        } else {
            GicLines(Arc::clone(&self.gic)).signal_msi(address, data);
        }
    }
}

/// A virtio device on either transport, for code that feeds it from
/// outside the guest (network frames, input events, display resizes).
pub enum VirtioHandle<D: VirtioDevice> {
    Mmio(Arc<Mutex<VirtioMmio<D>>>),
    Pci(Arc<Mutex<PciBus>>, usize),
}

impl<D: VirtioDevice + 'static> Clone for VirtioHandle<D> {
    fn clone(&self) -> Self {
        match self {
            Self::Mmio(d) => Self::Mmio(Arc::clone(d)),
            Self::Pci(b, s) => Self::Pci(Arc::clone(b), *s),
        }
    }
}

impl<D: VirtioDevice + 'static> VirtioHandle<D> {
    fn on_pci<R>(bus: &Mutex<PciBus>, slot: usize, f: impl FnOnce(&mut VirtioPci<D>) -> R) -> R {
        let mut b = bus.lock().expect("pci lock");
        let d = b
            .device_mut::<VirtioPci<D>>(slot)
            .expect("virtio device in its PCI slot");
        f(d)
    }

    pub fn driver_ready(&self) -> bool {
        match self {
            Self::Mmio(d) => d.lock().expect("virtio lock").driver_ready(),
            Self::Pci(b, s) => Self::on_pci(b, *s, |d| d.driver_ready()),
        }
    }

    /// Works on the queues if the driver is ready; interrupts the guest for
    /// `queue` if `f` returns true.
    pub fn with_queues(
        &self,
        queue: usize,
        f: impl FnOnce(&mut D, &mut [Queue], &GuestMemory) -> bool,
    ) -> bool {
        match self {
            Self::Mmio(d) => {
                let mut d = d.lock().expect("virtio lock");
                d.driver_ready() && d.with_queues(f)
            }
            Self::Pci(b, s) => Self::on_pci(b, *s, |d| d.driver_ready() && d.with_queues(queue, f)),
        }
    }

    /// The device model itself.
    pub fn device<R>(&self, f: impl FnOnce(&mut D) -> R) -> R {
        match self {
            Self::Mmio(d) => f(&mut d.lock().expect("virtio lock").device),
            Self::Pci(b, s) => Self::on_pci(b, *s, |d| f(&mut d.device)),
        }
    }

    pub fn config_changed(&self) {
        match self {
            Self::Mmio(d) => d.lock().expect("virtio lock").config_changed(),
            Self::Pci(b, s) => Self::on_pci(b, *s, |d| d.config_changed()),
        }
    }

    pub(crate) fn reset(&self) {
        match self {
            Self::Mmio(d) => d.lock().expect("virtio lock").reset(),
            Self::Pci(b, s) => Self::on_pci(b, *s, |d| d.reset()),
        }
    }
}
