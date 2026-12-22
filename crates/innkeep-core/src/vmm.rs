// SPDX-License-Identifier: GPL-2.0-or-later
//! The run loop: run a vCPU, hand its exits to devices, repeat.
//!
//! A [`Vmm`] holds the buses behind locks and is cheap to clone, so each
//! vCPU runs this loop on its own thread against the same devices.

use std::sync::{Arc, Mutex};

use crate::backend::{Vcpu, VcpuExit};
use crate::bus::{DeviceAction, MmioBus, PioBus};
use crate::error::Result;

/// How a VM run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// The guest wrote an exit code to the exit device.
    PoweredOff(u32),
    /// The guest asked to reset. Innkeep stops the VM; a reboot loop is the
    /// management layer's job.
    Reset,
    /// The guest halted with nothing left to wake it (only possible without
    /// an interrupt controller).
    Halted,
    /// The guest shut down or triple-faulted.
    Shutdown(String),
    /// The exit budget ran out (guards against runaway test guests).
    ExitLimit,
}

#[derive(Clone)]
pub struct Vmm {
    pub pio: Arc<Mutex<PioBus>>,
    pub mmio: Arc<Mutex<MmioBus>>,
    /// Stop after this many vCPU exits; `None` means no limit.
    pub max_exits: Option<u64>,
    /// The userspace I/O APIC, if the backend splits the irqchip.
    pub ioapic: Option<crate::irqchip::SharedIoapic>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().expect("bus lock poisoned")
}

impl Vmm {
    pub fn new(pio: PioBus) -> Self {
        Self::with_buses(pio, MmioBus::new())
    }

    pub fn with_buses(pio: PioBus, mmio: MmioBus) -> Self {
        Self {
            pio: Arc::new(Mutex::new(pio)),
            mmio: Arc::new(Mutex::new(mmio)),
            max_exits: None,
            ioapic: None,
        }
    }

    /// Runs `vcpu` until the guest powers off, resets or stops.
    pub fn run(&self, vcpu: &mut dyn Vcpu) -> Result<RunOutcome> {
        let mut exits: u64 = 0;
        loop {
            if self.max_exits.is_some_and(|max| exits >= max) {
                return Ok(RunOutcome::ExitLimit);
            }
            exits += 1;
            let action = match vcpu.run()? {
                VcpuExit::IoOut { port, size, value } => lock(&self.pio).write(port, size, value),
                VcpuExit::IoIn { port, size } => {
                    let value = lock(&self.pio).read(port, size);
                    vcpu.set_io_in_data(value);
                    DeviceAction::Continue
                }
                VcpuExit::MmioRead { addr, size } => {
                    let mut data = vec![0u8; usize::from(size)];
                    lock(&self.mmio).read(addr, &mut data);
                    vcpu.set_mmio_read_data(&data);
                    DeviceAction::Continue
                }
                VcpuExit::MmioWrite { addr, size, value } => {
                    let bytes = value.to_le_bytes();
                    lock(&self.mmio).write(addr, &bytes[..usize::from(size).min(8)])
                }
                VcpuExit::Yield => DeviceAction::Continue,
                VcpuExit::IoapicEoi { vector } => {
                    if let Some(io) = &self.ioapic {
                        io.eoi(vector);
                    }
                    DeviceAction::Continue
                }
                VcpuExit::Halt => return Ok(RunOutcome::Halted),
                VcpuExit::Shutdown(reason) => return Ok(RunOutcome::Shutdown(reason)),
            };
            match action {
                DeviceAction::Continue => {}
                DeviceAction::PowerOff(code) => return Ok(RunOutcome::PoweredOff(code)),
                DeviceAction::Reset => return Ok(RunOutcome::Reset),
            }
        }
    }
}
