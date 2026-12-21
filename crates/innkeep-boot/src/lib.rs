// SPDX-License-Identifier: GPL-2.0-or-later
//! Boot loaders for Innkeep guests.
//!
//! For now this is a direct Linux loader: it puts a `bzImage` kernel, an
//! optional initramfs and a command line into guest memory and builds the
//! CPU state the Linux x86-64 boot protocol expects, the same way QEMU's
//! `-kernel`, Firecracker and Cloud Hypervisor boot Linux without firmware.
//! UEFI firmware (for installing ordinary OS images) comes in a later
//! milestone.

pub mod acpi;
pub mod linux;
pub mod mptable;
pub mod pvh;

pub use acpi::{write_acpi_tables, AcpiConfig};
pub use linux::{load_linux, BootError, LinuxImage, LoadedLinux};
pub use mptable::{write_mp_table, MAX_CPUS};
pub use pvh::{load_pvh, LoadedPvh, MemoryRegion};
