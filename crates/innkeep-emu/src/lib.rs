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
    Accelerator, CpuEntry, CpuRegisters, Error, GuestMemory, IrqLine, Result, Vcpu, VcpuExit, Vm,
    VmConfig,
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

    fn create_vm(&self, memory: Arc<GuestMemory>, config: &VmConfig) -> Result<Box<dyn Vm>> {
        if config.interrupt_controller {
            return Err(Error::BackendUnavailable(
                "emu",
                "the emulator has no interrupt controller yet; use the kvm backend".into(),
            ));
        }
        Ok(Box::new(EmuVm { memory }))
    }
}

struct EmuVm {
    memory: Arc<GuestMemory>,
}

impl Vm for EmuVm {
    fn create_vcpu(&mut self, _id: u32, entry: &CpuEntry) -> Result<Box<dyn Vcpu>> {
        match entry {
            CpuEntry::RealMode(entry) => Ok(Box::new(EmuVcpu {
                cpu: Cpu::new(entry),
                memory: Arc::clone(&self.memory),
            })),
            CpuEntry::Long64(_) | CpuEntry::Protected32(_) | CpuEntry::WaitForStartup => {
                Err(Error::BackendUnavailable(
                    "emu",
                    "the emulator runs 16-bit real-mode guests only so far; use the kvm backend"
                        .into(),
                ))
            }
        }
    }

    fn irq_line(&self) -> Option<Arc<dyn IrqLine>> {
        None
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

    fn set_mmio_read_data(&mut self, _data: &[u8]) {
        // The real-mode emulator only sees RAM; it never exits for MMIO.
    }

    fn registers(&self) -> Result<CpuRegisters> {
        Ok(self.cpu.registers())
    }
}
