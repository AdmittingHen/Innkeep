// SPDX-License-Identifier: GPL-2.0-or-later
//! The KVM CPU backend for Linux hosts.
//!
//! Guest code runs directly on the host CPU through `/dev/kvm`; the VMM only
//! sees the exits (port I/O, HLT, shutdown). This milestone covers x86-64
//! hosts running a real-mode guest; ARM64 hosts come with the ARM board.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod imp;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use imp::KvmAccelerator;

/// Stand-in on hosts without KVM so callers can list it as unavailable.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
mod unavailable {
    use std::sync::Arc;

    use innkeep_core::{Accelerator, Error, GuestMemory, Result, Vm, VmConfig};

    #[derive(Debug, Default)]
    pub struct KvmAccelerator;

    impl Accelerator for KvmAccelerator {
        fn name(&self) -> &'static str {
            "kvm"
        }

        fn probe(&self) -> std::result::Result<(), String> {
            Err("KVM needs a Linux x86-64 host".into())
        }

        fn create_vm(&self, _memory: Arc<GuestMemory>, _config: &VmConfig) -> Result<Box<dyn Vm>> {
            Err(Error::BackendUnavailable("kvm", self.probe().unwrap_err()))
        }
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub use unavailable::KvmAccelerator;
