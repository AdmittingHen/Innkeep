// SPDX-License-Identifier: GPL-2.0-or-later
//! An I/O APIC (82093AA-compatible, version 0x20, 24 pins) emulated in
//! userspace, for hypervisors that only emulate the local APICs: Windows
//! Hypervisor Platform, and KVM's split-irqchip mode.
//!
//! Each pin's redirection entry turns into an MSI (the same address/data
//! format PCI devices use), which the backend delivers to the local APICs.
//! Level-triggered pins wait for the guest's EOI before firing again.

use std::sync::{Arc, Mutex};

use crate::backend::IrqLine;
use crate::bus::{DeviceAction, MmioDevice};

pub const IOAPIC_ADDR: u64 = 0xFEC0_0000;
pub const IOAPIC_SIZE: u64 = 0x1000;
pub const PINS: usize = 24;

const REG_SELECT: u64 = 0x00;
const REG_WINDOW: u64 = 0x10;
const REG_EOI: u64 = 0x40;

const MASKED: u64 = 1 << 16;
const LEVEL: u64 = 1 << 15;
const REMOTE_IRR: u64 = 1 << 14;
const DELIVERY_STATUS: u64 = 1 << 12;

/// Delivers the I/O APIC's interrupts to the local APICs.
pub trait IoapicOutput: Send + Sync {
    /// Sends an interrupt in MSI form.
    fn deliver(&self, address: u64, data: u32);
    /// A pin's entry changed (`None`: masked). Backends that must know the
    /// routes (KVM, for EOI exits on level-triggered vectors) update them.
    fn reprogrammed(&self, _pin: usize, _msi: Option<(u64, u32)>) {}
}

pub struct Ioapic {
    id: u32,
    select: u32,
    entries: [u64; PINS],
    level: [bool; PINS],
    out: Arc<dyn IoapicOutput>,
}

impl Ioapic {
    pub fn new(out: Arc<dyn IoapicOutput>) -> Self {
        Self {
            id: 0,
            select: 0,
            entries: [MASKED; PINS],
            level: [false; PINS],
            out,
        }
    }

    /// An entry as an MSI (address, data).
    fn msi(entry: u64) -> (u64, u32) {
        let dest = (entry >> 56) & 0xFF;
        let logical = (entry >> 11) & 1;
        let address = 0xFEE0_0000 | (dest << 12) | (logical << 2);
        let mut data = (entry & 0xFF) as u32 | (((entry >> 8) & 7) as u32) << 8;
        if entry & LEVEL != 0 {
            data |= (1 << 15) | (1 << 14);
        }
        (address, data)
    }

    fn try_deliver(&mut self, pin: usize) {
        let e = self.entries[pin];
        if e & MASKED != 0 || (e & LEVEL != 0 && e & REMOTE_IRR != 0) {
            return;
        }
        if e & LEVEL != 0 {
            self.entries[pin] |= REMOTE_IRR;
        }
        let (a, d) = Self::msi(e);
        self.out.deliver(a, d);
    }

    /// A device raised (true) or lowered (false) its interrupt line.
    pub fn set_level(&mut self, pin: usize, high: bool) {
        let Some(prev) = self.level.get(pin).copied() else {
            return;
        };
        self.level[pin] = high;
        let level_triggered = self.entries[pin] & LEVEL != 0;
        if high && (level_triggered || !prev) {
            self.try_deliver(pin);
        }
    }

    /// The guest finished handling `vector`: level-triggered pins with
    /// that vector may fire again.
    pub fn eoi(&mut self, vector: u8) {
        for pin in 0..PINS {
            let e = self.entries[pin];
            if e & LEVEL != 0 && e & REMOTE_IRR != 0 && (e & 0xFF) as u8 == vector {
                self.entries[pin] &= !REMOTE_IRR;
                if self.level[pin] {
                    self.try_deliver(pin);
                }
            }
        }
    }

    fn read_reg(&self) -> u32 {
        match self.select {
            0 => self.id << 24,
            1 => ((PINS as u32 - 1) << 16) | 0x20,
            2 => self.id << 24,
            r @ 0x10..=0x3F => {
                let e = self.entries[((r - 0x10) / 2) as usize];
                if r % 2 == 0 {
                    e as u32
                } else {
                    (e >> 32) as u32
                }
            }
            _ => 0,
        }
    }

    fn write_reg(&mut self, v: u32) {
        match self.select {
            0 => self.id = (v >> 24) & 0xF,
            r @ 0x10..=0x3F => {
                let pin = ((r - 0x10) / 2) as usize;
                let old = self.entries[pin];
                let new = if r % 2 == 0 {
                    let ro = old & (REMOTE_IRR | DELIVERY_STATUS);
                    (old & 0xFFFF_FFFF_0000_0000)
                        | (u64::from(v) & !(REMOTE_IRR | DELIVERY_STATUS))
                        | ro
                } else {
                    (old & 0xFFFF_FFFF) | (u64::from(v) << 32)
                };
                self.entries[pin] = new;
                let routed = (new & MASKED == 0).then(|| Self::msi(new));
                self.out.reprogrammed(pin, routed);
                // Switching to edge-triggered clears a stale remote IRR.
                if new & LEVEL == 0 {
                    self.entries[pin] &= !REMOTE_IRR;
                }
                if new & MASKED == 0 && new & LEVEL != 0 && self.level[pin] {
                    self.try_deliver(pin);
                }
            }
            _ => {}
        }
    }
}

/// The I/O APIC shared between the MMIO bus, the devices' interrupt lines
/// and the EOI path.
#[derive(Clone)]
pub struct SharedIoapic(pub Arc<Mutex<Ioapic>>);

impl SharedIoapic {
    pub fn new(out: Arc<dyn IoapicOutput>) -> Self {
        Self(Arc::new(Mutex::new(Ioapic::new(out))))
    }

    pub fn eoi(&self, vector: u8) {
        self.0.lock().expect("ioapic lock").eoi(vector);
    }
}

/// Device interrupt lines through the userspace I/O APIC; MSIs go straight
/// to the backend.
pub struct IoapicIrqLine {
    pub ioapic: SharedIoapic,
    pub out: Arc<dyn IoapicOutput>,
}

impl IrqLine for IoapicIrqLine {
    fn set_level(&self, irq: u32, high: bool) {
        self.ioapic
            .0
            .lock()
            .expect("ioapic lock")
            .set_level(irq as usize, high);
    }

    fn signal_msi(&self, address: u64, data: u32) {
        self.out.deliver(address, data);
    }
}

impl MmioDevice for SharedIoapic {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let io = self.0.lock().expect("ioapic lock");
        let v = match offset {
            REG_SELECT => io.select,
            REG_WINDOW => io.read_reg(),
            _ => 0,
        };
        let b = v.to_le_bytes();
        for (i, d) in data.iter_mut().enumerate() {
            *d = b.get(i).copied().unwrap_or(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        let mut b = [0u8; 4];
        let n = data.len().min(4);
        b[..n].copy_from_slice(&data[..n]);
        let v = u32::from_le_bytes(b);
        let mut io = self.0.lock().expect("ioapic lock");
        match offset {
            REG_SELECT => io.select = v & 0xFF,
            REG_WINDOW => io.write_reg(v),
            REG_EOI => io.eoi(v as u8),
            _ => {}
        }
        DeviceAction::Continue
    }
}

/// Answers the legacy 8259 PIC ports as "no PIC here" (its mask register
/// doesn't hold a value), so guests use the I/O APIC alone.
pub struct NoPic;

impl crate::bus::PioDevice for NoPic {
    fn read(&mut self, _offset: u16, _size: u8) -> u32 {
        0
    }

    fn write(&mut self, _offset: u16, _size: u8, _value: u32) -> DeviceAction {
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Routes = Mutex<Vec<(usize, Option<(u64, u32)>)>>;

    #[derive(Default)]
    struct Out(Mutex<Vec<(u64, u32)>>, Routes);

    impl IoapicOutput for Out {
        fn deliver(&self, a: u64, d: u32) {
            self.0.lock().unwrap().push((a, d));
        }
        fn reprogrammed(&self, pin: usize, msi: Option<(u64, u32)>) {
            self.1.lock().unwrap().push((pin, msi));
        }
    }

    fn program(io: &mut SharedIoapic, pin: u32, low: u32, high: u32) {
        io.write(0, &(0x10 + 2 * pin + 1).to_le_bytes());
        io.write(0x10, &high.to_le_bytes());
        io.write(0, &(0x10 + 2 * pin).to_le_bytes());
        io.write(0x10, &low.to_le_bytes());
    }

    #[test]
    fn edge_and_level_pins() {
        let out = Arc::new(Out::default());
        let mut io = SharedIoapic::new(out.clone());
        // Version register: 24 pins, version 0x20.
        io.write(0, &1u32.to_le_bytes());
        let mut v = [0u8; 4];
        io.read(0x10, &mut v);
        assert_eq!(u32::from_le_bytes(v), 0x0017_0020);
        // Masked at reset: nothing delivered.
        io.0.lock().unwrap().set_level(4, true);
        assert!(out.0.lock().unwrap().is_empty());
        io.0.lock().unwrap().set_level(4, false);
        // Pin 4: edge, vector 0x34, to APIC 1.
        program(&mut io, 4, 0x34, 1 << 24);
        assert_eq!(
            out.1.lock().unwrap().last(),
            Some(&(4, Some((0xFEE0_1000, 0x34))))
        );
        io.0.lock().unwrap().set_level(4, true);
        io.0.lock().unwrap().set_level(4, true); // no new edge
        io.0.lock().unwrap().set_level(4, false);
        io.0.lock().unwrap().set_level(4, true);
        assert_eq!(out.0.lock().unwrap().len(), 2);
        // Pin 16: level, vector 0x50: fires once until EOI.
        out.0.lock().unwrap().clear();
        program(&mut io, 16, 0x50 | (1 << 15), 0);
        io.0.lock().unwrap().set_level(16, true);
        io.0.lock().unwrap().set_level(16, true);
        assert_eq!(
            out.0.lock().unwrap().as_slice(),
            &[(0xFEE0_0000, 0x50 | 0xC000)]
        );
        // Remote IRR shows in the entry.
        io.write(0, &0x30u32.to_le_bytes());
        io.read(0x10, &mut v);
        assert_ne!(u32::from_le_bytes(v) & (1 << 14), 0);
        // EOI while still asserted: fires again; after lowering, not.
        io.eoi(0x50);
        assert_eq!(out.0.lock().unwrap().len(), 2);
        io.0.lock().unwrap().set_level(16, false);
        io.eoi(0x50);
        assert_eq!(out.0.lock().unwrap().len(), 2);
        // EOI through the register works too.
        io.0.lock().unwrap().set_level(16, true);
        io.write(0x40, &0x50u32.to_le_bytes());
        assert_eq!(out.0.lock().unwrap().len(), 4);
    }
}
