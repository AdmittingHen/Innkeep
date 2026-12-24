// SPDX-License-Identifier: GPL-2.0-or-later
//! Emulated storage hardware that operating systems support without extra
//! drivers: an AHCI (SATA) controller with hard disks and CD/DVD drives.

pub mod ahci;
pub mod ata;
pub mod atapi;
pub mod nvme;

pub use ahci::{Ahci, Drive};
pub use ata::AtaDisk;
pub use atapi::CdRom;
pub use nvme::Nvme;
