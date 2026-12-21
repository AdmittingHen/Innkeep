// SPDX-License-Identifier: GPL-2.0-or-later
//! The software CPU backend.
//!
//! Runs guests by interpreting their instructions, so it works on any host
//! CPU and needs no hypervisor. Today it covers 16-bit x86 real mode; it is
//! the base the cross-architecture engine (x86-64 on ARM64 and back, with a
//! JIT) grows from.

pub mod cpu;

use std::sync::Arc;

use innkeep_core::{
    Accelerator, CpuRegisters, GuestMemory, RealModeEntry, Result, Vcpu, VcpuExit, Vm,
};

use cpu::{Cpu, Step};

/// Instructions per `run` call before returning [`VcpuExit::Yield`].
const TIME_SLICE: u32 = 1_000_000;

#[derive(Debug, Default)]
pub struct EmuAccelerator;

impl Accelerator for EmuAccelerator {
    fn name(&self) -> &'static str {
        "emu"
    }

    fn probe(&self) -> std::result::Result<(), String> {
        Ok(())
    }

    fn create_vm(&self, memory: Arc<GuestMemory>) -> Result<Box<dyn Vm>> {
        Ok(Box::new(EmuVm { memory }))
    }
}

struct EmuVm {
    memory: Arc<GuestMemory>,
}

impl Vm for EmuVm {
    fn create_vcpu(&mut self, _id: u32, entry: &RealModeEntry) -> Result<Box<dyn Vcpu>> {
        Ok(Box::new(EmuVcpu {
            cpu: Cpu::new(entry),
            memory: Arc::clone(&self.memory),
        }))
    }
}

struct EmuVcpu {
    cpu: Cpu,
    memory: Arc<GuestMemory>,
}

impl Vcpu for EmuVcpu {
    fn run(&mut self) -> Result<VcpuExit> {
        for _ in 0..TIME_SLICE {
            if let Step::Exit(exit) = self.cpu.step(&self.memory)? {
                return Ok(exit);
            }
        }
        Ok(VcpuExit::Yield)
    }

    fn set_io_in_data(&mut self, value: u32) {
        self.cpu.complete_io_in(value);
    }

    fn registers(&self) -> Result<CpuRegisters> {
        Ok(self.cpu.registers())
    }
}
