// SPDX-License-Identifier: GPL-2.0-or-later
//! Backend-independent core of the Innkeep virtual machine monitor.
//!
//! Every CPU backend (KVM, Windows Hypervisor Platform, Hypervisor.framework,
//! the software emulator) implements the traits in [`backend`]. Everything
//! above that line (guest memory, devices, the run loop, and later snapshots
//! and the management daemon) is shared by all of them.

pub mod audio;
pub mod backend;
pub mod bus;
pub mod clock;
pub mod devices;
pub mod disk;
pub mod display;
pub mod error;
pub mod input;
pub mod irqchip;
pub mod memory;
pub mod pci;
pub mod storage;
pub mod uefivars;
pub mod usb;
pub mod usernet;
pub mod virtio;
pub mod vmm;

pub use backend::{
    Accelerator, CpuEntry, CpuRegisters, IrqLine, Long64Entry, MemoryMapper, Protected32Entry,
    RealModeEntry, Vcpu, VcpuExit, Vm, VmConfig,
};
pub use bus::{DeviceAction, MmioBus, MmioDevice, PioBus, PioDevice, Shared};
pub use error::{Error, Result};
pub use memory::GuestMemory;
pub use vmm::{RunOutcome, Vmm};
