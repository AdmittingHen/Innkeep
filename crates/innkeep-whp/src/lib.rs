// SPDX-License-Identifier: GPL-2.0-or-later
//! The Windows Hypervisor Platform (WHP) CPU backend for Windows hosts.
//!
//! Guest code runs on the host CPU through Hyper-V's user-mode API
//! (WinHvPlatform.dll). The hypervisor emulates the local APICs; Innkeep
//! emulates the I/O APIC ([`innkeep_core::irqchip`]) and decodes the
//! instructions behind port and MMIO exits with WinHvEmulation.dll.
//!
//! Needs the "Windows Hypervisor Platform" Windows feature
//! (`Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform`).

#[cfg(all(windows, target_arch = "x86_64"))]
mod imp;

#[cfg(all(windows, target_arch = "x86_64"))]
pub use imp::WhpAccelerator;

/// Stand-in on other hosts so callers can list it as unavailable.
#[cfg(not(all(windows, target_arch = "x86_64")))]
mod unavailable {
    use std::sync::Arc;

    use innkeep_core::{Accelerator, Error, GuestMemory, Result, Vm, VmConfig};

    #[derive(Debug, Default)]
    pub struct WhpAccelerator;

    impl Accelerator for WhpAccelerator {
        fn name(&self) -> &'static str {
            "whp"
        }

        fn probe(&self) -> std::result::Result<(), String> {
            Err("the Windows Hypervisor Platform needs a Windows x86-64 host".into())
        }

        fn create_vm(&self, _memory: Arc<GuestMemory>, _config: &VmConfig) -> Result<Box<dyn Vm>> {
            Err(Error::BackendUnavailable("whp", self.probe().unwrap_err()))
        }
    }
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub use unavailable::WhpAccelerator;

/// The instruction-replay log used to answer the WHP instruction emulator's
/// port and MMIO accesses one VMM exit at a time. Platform-independent so
/// it can be tested anywhere.
pub mod replay;
