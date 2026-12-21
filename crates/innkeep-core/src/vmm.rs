// SPDX-License-Identifier: GPL-2.0-or-later
//! The run loop: run the vCPU, hand its exits to devices, repeat.

use crate::backend::{Vcpu, VcpuExit};
use crate::bus::{DeviceAction, PioBus};
use crate::error::Result;

/// How a VM run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// The guest wrote an exit code to the exit device.
    PoweredOff(u32),
    /// The guest asked to reset. Innkeep stops the VM; a reboot loop is the
    /// management layer's job.
    Reset,
    /// The guest halted with nothing left to wake it. Interrupt sources
    /// (timer, UART receive) arrive in a later milestone.
    Halted,
    /// The guest shut down or triple-faulted.
    Shutdown(String),
    /// The exit budget ran out (guards against runaway test guests).
    ExitLimit,
}

pub struct Vmm {
    pub bus: PioBus,
    /// Stop after this many vCPU exits; `None` means no limit.
    pub max_exits: Option<u64>,
}

impl Vmm {
    pub fn new(bus: PioBus) -> Self {
        Self {
            bus,
            max_exits: None,
        }
    }

    pub fn run(&mut self, vcpu: &mut dyn Vcpu) -> Result<RunOutcome> {
        let mut exits: u64 = 0;
        loop {
            if self.max_exits.is_some_and(|max| exits >= max) {
                return Ok(RunOutcome::ExitLimit);
            }
            exits += 1;
            match vcpu.run()? {
                VcpuExit::IoOut { port, size, value } => match self.bus.write(port, size, value) {
                    DeviceAction::Continue => {}
                    DeviceAction::PowerOff(code) => return Ok(RunOutcome::PoweredOff(code)),
                    DeviceAction::Reset => return Ok(RunOutcome::Reset),
                },
                VcpuExit::IoIn { port, size } => {
                    let value = self.bus.read(port, size);
                    vcpu.set_io_in_data(value);
                }
                // No memory-mapped devices yet: like an empty address on a
                // real board, reads return all ones and writes are dropped.
                VcpuExit::MmioRead { size, .. } => {
                    vcpu.set_mmio_read_data(&vec![0xFF; usize::from(size)]);
                }
                VcpuExit::MmioWrite { .. } => {}
                VcpuExit::Yield => {}
                VcpuExit::Halt => return Ok(RunOutcome::Halted),
                VcpuExit::Shutdown(reason) => return Ok(RunOutcome::Shutdown(reason)),
            }
        }
    }
}
