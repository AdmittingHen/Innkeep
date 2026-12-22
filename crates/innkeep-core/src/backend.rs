// SPDX-License-Identifier: GPL-2.0-or-later
//! The interface every CPU backend implements.
//!
//! A backend runs guest instructions until the guest does something the VMM
//! has to handle (port I/O, MMIO, HLT), then returns a [`VcpuExit`]. KVM,
//! WHP and Hypervisor.framework all work this way, and the software emulator
//! mimics it, so the device layer and run loop never know which one is in use.

use std::sync::Arc;

use crate::error::Result;
use crate::memory::GuestMemory;

/// A way of running guest CPUs on this host.
pub trait Accelerator {
    /// Short name used on the command line, e.g. `kvm` or `emu`.
    fn name(&self) -> &'static str;

    /// Checks whether this backend can run here. Returns a reason if not.
    fn probe(&self) -> std::result::Result<(), String>;

    /// Creates a VM whose RAM is `memory`.
    fn create_vm(&self, memory: Arc<GuestMemory>, config: &VmConfig) -> Result<Box<dyn Vm>>;
}

/// Board-level options for a new VM.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmConfig {
    /// Give the guest a PC interrupt controller and timer (8259 PIC,
    /// IOAPIC, local APIC and 8254 PIT). Operating systems need this; the
    /// bare test guests don't. With it, `HLT` waits for an interrupt
    /// instead of exiting to the VMM.
    pub interrupt_controller: bool,
    /// With `interrupt_controller`: only the local APICs in the
    /// hypervisor; the I/O APIC is emulated in userspace (see
    /// [`crate::irqchip`]) and fed through `Vm::ioapic_output`.
    pub split_irqchip: bool,
}

/// One virtual machine on a backend.
pub trait Vm {
    /// Creates a virtual CPU that starts executing at `entry`.
    fn create_vcpu(&mut self, id: u32, entry: &CpuEntry) -> Result<Box<dyn Vcpu>>;

    /// A handle devices use to raise interrupt lines, if this VM has an
    /// interrupt controller.
    fn irq_line(&self) -> Option<Arc<dyn IrqLine>>;

    /// A handle devices use to map host memory (e.g. a framebuffer) into
    /// guest-physical address space, if the backend supports it.
    fn memory_mapper(&self) -> Option<Arc<dyn MemoryMapper>> {
        None
    }

    /// With a split irqchip: how the userspace I/O APIC reaches the
    /// local APICs.
    fn ioapic_output(&self) -> Option<Arc<dyn crate::irqchip::IoapicOutput>> {
        None
    }
}

/// Maps host memory into the guest so the guest reads and writes it
/// directly, without a VM exit per access (needed for framebuffers).
pub trait MemoryMapper: Send + Sync {
    /// Maps `memory` at guest-physical `guest_addr`, replacing any earlier
    /// mapping of the same `memory`.
    fn map(&self, memory: &Arc<GuestMemory>, guest_addr: u64) -> Result<()>;
    /// Removes the mapping of `memory`, if any.
    fn unmap(&self, memory: &Arc<GuestMemory>) -> Result<()>;
}

/// Raises and lowers ISA interrupt lines (IRQ 0-15) on the guest's
/// interrupt controller.
pub trait IrqLine: Send + Sync {
    fn set_level(&self, irq: u32, high: bool);

    /// Delivers a message-signalled interrupt (MSI/MSI-X): a write of `data`
    /// to `address` in the local APIC's range. Backends without MSI support
    /// ignore it.
    fn signal_msi(&self, _address: u64, _data: u32) {}
}

/// One virtual CPU.
pub trait Vcpu: Send {
    /// Runs the guest until it needs the VMM.
    fn run(&mut self) -> Result<VcpuExit>;

    /// Supplies the value for the last [`VcpuExit::IoIn`]; it is delivered to
    /// the guest on the next [`Vcpu::run`].
    fn set_io_in_data(&mut self, value: u32);

    /// Supplies the bytes for the last [`VcpuExit::MmioRead`]; delivered to
    /// the guest on the next [`Vcpu::run`].
    fn set_mmio_read_data(&mut self, data: &[u8]);

    /// Reads the general-purpose registers (for debugging and snapshots).
    fn registers(&self) -> Result<CpuRegisters>;
}

/// The CPU state a vCPU starts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuEntry {
    /// 16-bit real mode, like a PC after reset.
    RealMode(RealModeEntry),
    /// 64-bit long mode with paging on, as the Linux x86-64 boot protocol
    /// expects. The loader has already written page tables and a GDT into
    /// guest memory.
    Long64(Long64Entry),
    /// 32-bit protected mode with paging off, as the PVH boot protocol (used
    /// by UEFI firmware built for VMMs) expects.
    Protected32(Protected32Entry),
    /// A secondary CPU that waits until the boot CPU starts it with the
    /// INIT/SIPI sequence (needs an interrupt controller).
    WaitForStartup,
}

/// Entry state for a 64-bit guest (see `innkeep-boot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Long64Entry {
    pub rip: u64,
    pub rsp: u64,
    /// Linux expects the address of its `boot_params` page here.
    pub rsi: u64,
    /// Guest physical address of the top-level (PML4) page table.
    pub cr3: u64,
    /// Guest physical address and limit of the GDT the loader wrote.
    pub gdt_base: u64,
    pub gdt_limit: u16,
    /// Selectors for the 64-bit code and the data segments in that GDT.
    pub code_selector: u16,
    pub data_selector: u16,
}

/// Entry state for a 32-bit PVH guest (see `innkeep-boot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Protected32Entry {
    pub eip: u32,
    /// PVH passes the address of `hvm_start_info` in EBX.
    pub ebx: u32,
    pub gdt_base: u64,
    pub gdt_limit: u16,
    pub code_selector: u16,
    pub data_selector: u16,
}

/// Where a 16-bit real-mode guest starts. Later milestones add protected and
/// long-mode entry for booting Linux and UEFI directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RealModeEntry {
    pub cs: u16,
    pub ip: u16,
    pub ss: u16,
    pub sp: u16,
}

impl RealModeEntry {
    /// Code and stack in segment 0, starting at `ip`, stack below it.
    pub fn flat(ip: u16) -> Self {
        Self {
            cs: 0,
            ip,
            ss: 0,
            sp: ip,
        }
    }
}

/// Why the vCPU stopped running guest code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VcpuExit {
    /// `OUT` instruction: `size` is 1, 2 or 4 bytes.
    IoOut { port: u16, size: u8, value: u32 },
    /// `IN` instruction: answer with [`Vcpu::set_io_in_data`].
    IoIn { port: u16, size: u8 },
    /// Read from a guest-physical address that isn't RAM: answer with
    /// [`Vcpu::set_mmio_read_data`].
    MmioRead { addr: u64, size: u8 },
    /// Write to a guest-physical address that isn't RAM.
    MmioWrite { addr: u64, size: u8, value: u64 },
    /// `HLT` instruction.
    Halt,
    /// The local APIC finished a level-triggered interrupt from the
    /// userspace I/O APIC.
    IoapicEoi { vector: u8 },
    /// The guest shut down or triple-faulted.
    Shutdown(String),
    /// The backend's time slice ended with nothing for the VMM to do. The
    /// run loop just calls `run` again; this keeps a busy guest from
    /// blocking the VMM (pause, timers, UI) forever.
    Yield,
}

/// x86 general-purpose and segment registers, 16-bit view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuRegisters {
    pub ax: u16,
    pub bx: u16,
    pub cx: u16,
    pub dx: u16,
    pub si: u16,
    pub di: u16,
    pub bp: u16,
    pub sp: u16,
    pub ip: u16,
    pub flags: u16,
    pub cs: u16,
    pub ds: u16,
    pub es: u16,
    pub ss: u16,
}
