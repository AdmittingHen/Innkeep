// SPDX-License-Identifier: GPL-2.0-or-later
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use innkeep_core::{
    Accelerator, CpuRegisters, Error, GuestMemory, RealModeEntry, Result, Vcpu, VcpuExit, Vm,
};
use kvm_bindings::{kvm_run, kvm_userspace_memory_region};
use kvm_ioctls::{Kvm, VcpuExit as KvmExit, VcpuFd, VmFd};

/// Intel CPUs without "unrestricted guest" need a TSS for real mode. Three
/// pages just under 4 GiB, outside any RAM we map, as QEMU and Firecracker do.
const TSS_ADDRESS: usize = 0xFFFB_D000;

fn kvm_err(context: &str, e: kvm_ioctls::Error) -> Error {
    Error::Hypervisor(format!("{context}: {e}"))
}

#[derive(Debug, Default)]
pub struct KvmAccelerator;

impl Accelerator for KvmAccelerator {
    fn name(&self) -> &'static str {
        "kvm"
    }

    fn probe(&self) -> std::result::Result<(), String> {
        if !Path::new("/dev/kvm").exists() {
            return Err("/dev/kvm not found (enable virtualization in firmware, \
                        load kvm_intel or kvm_amd, or enable nested virtualization)"
                .into());
        }
        Kvm::new()
            .map(|_| ())
            .map_err(|e| format!("cannot open /dev/kvm: {e} (is your user in the `kvm` group?)"))
    }

    fn create_vm(&self, memory: Arc<GuestMemory>) -> Result<Box<dyn Vm>> {
        self.probe()
            .map_err(|why| Error::BackendUnavailable("kvm", why))?;
        let kvm = Kvm::new().map_err(|e| kvm_err("open /dev/kvm", e))?;
        let vm = kvm.create_vm().map_err(|e| kvm_err("KVM_CREATE_VM", e))?;
        vm.set_tss_address(TSS_ADDRESS)
            .map_err(|e| kvm_err("KVM_SET_TSS_ADDR", e))?;

        let region = kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0,
            memory_size: memory.size() as u64,
            userspace_addr: memory.host_address(),
        };
        // SAFETY: the region is backed by `memory`, which this VM keeps alive
        // through its `Arc` for as long as the VM exists.
        unsafe { vm.set_user_memory_region(region) }
            .map_err(|e| kvm_err("KVM_SET_USER_MEMORY_REGION", e))?;

        Ok(Box::new(KvmVm {
            vm,
            _memory: memory,
        }))
    }
}

struct KvmVm {
    vm: VmFd,
    // Keeps guest RAM alive while KVM has it mapped.
    _memory: Arc<GuestMemory>,
}

impl Vm for KvmVm {
    fn create_vcpu(&mut self, id: u32, entry: &RealModeEntry) -> Result<Box<dyn Vcpu>> {
        let fd = self
            .vm
            .create_vcpu(u64::from(id))
            .map_err(|e| kvm_err("KVM_CREATE_VCPU", e))?;

        let mut sregs = fd.get_sregs().map_err(|e| kvm_err("KVM_GET_SREGS", e))?;
        sregs.cs.selector = entry.cs;
        sregs.cs.base = u64::from(entry.cs) << 4;
        sregs.ss.selector = entry.ss;
        sregs.ss.base = u64::from(entry.ss) << 4;
        for seg in [&mut sregs.ds, &mut sregs.es, &mut sregs.fs, &mut sregs.gs] {
            seg.selector = 0;
            seg.base = 0;
        }
        fd.set_sregs(&sregs)
            .map_err(|e| kvm_err("KVM_SET_SREGS", e))?;

        let mut regs = fd.get_regs().map_err(|e| kvm_err("KVM_GET_REGS", e))?;
        regs.rip = u64::from(entry.ip);
        regs.rsp = u64::from(entry.sp);
        regs.rflags = 0x2;
        fd.set_regs(&regs).map_err(|e| kvm_err("KVM_SET_REGS", e))?;

        Ok(Box::new(KvmVcpu {
            fd,
            queued: VecDeque::new(),
            pending_in: None,
        }))
    }
}

struct KvmVcpu {
    fd: VcpuFd,
    /// Extra exits from one `rep outs` instruction, delivered one per `run`.
    queued: VecDeque<VcpuExit>,
    /// Size of the `IN` waiting for data, if any.
    pending_in: Option<u8>,
}

fn le_value(bytes: &[u8]) -> u32 {
    let mut b = [0u8; 4];
    let n = bytes.len().min(4);
    b[..n].copy_from_slice(&bytes[..n]);
    u32::from_le_bytes(b)
}

impl Vcpu for KvmVcpu {
    fn run(&mut self) -> Result<VcpuExit> {
        if let Some(exit) = self.queued.pop_front() {
            return Ok(exit);
        }
        let exit = match self.fd.run() {
            Ok(exit) => exit,
            // A signal interrupted KVM_RUN; nothing for the VMM to do.
            Err(e) if e.errno() == libc_eintr() || e.errno() == libc_eagain() => {
                return Ok(VcpuExit::Yield)
            }
            Err(e) => return Err(kvm_err("KVM_RUN", e)),
        };
        match exit {
            KvmExit::IoOut(port, data) => {
                // `data` holds `count` items of `size` bytes (count > 1 for
                // `rep outs`). Copy it out, then read the item size.
                let data = data.to_vec();
                let run: &mut kvm_run = self.fd.get_kvm_run();
                // SAFETY: the exit was KVM_EXIT_IO, so `io` is the active field.
                let size = usize::from(unsafe { run.__bindgen_anon_1.io.size }).clamp(1, 4);
                let mut exits = data.chunks(size).map(|c| VcpuExit::IoOut {
                    port,
                    size: size as u8,
                    value: le_value(c),
                });
                let first = exits.next().unwrap_or(VcpuExit::Yield);
                self.queued.extend(exits);
                Ok(first)
            }
            KvmExit::IoIn(port, data) => {
                if data.len() > 4 {
                    return Err(Error::Hypervisor(format!(
                        "string IN from port {port:#x} is not supported yet"
                    )));
                }
                self.pending_in = Some(data.len() as u8);
                Ok(VcpuExit::IoIn {
                    port,
                    size: data.len() as u8,
                })
            }
            KvmExit::Hlt => Ok(VcpuExit::Halt),
            KvmExit::Shutdown => Ok(VcpuExit::Shutdown(
                "guest shut down or triple-faulted".into(),
            )),
            KvmExit::Intr => Ok(VcpuExit::Yield),
            KvmExit::FailEntry(reason, cpu) => Err(Error::Hypervisor(format!(
                "VM entry failed on CPU {cpu}: hardware reason {reason:#x}"
            ))),
            KvmExit::InternalError => Err(Error::Hypervisor("KVM internal error".into())),
            other => Err(Error::Hypervisor(format!("unhandled KVM exit: {other:?}"))),
        }
    }

    fn set_io_in_data(&mut self, value: u32) {
        let Some(size) = self.pending_in.take() else {
            return;
        };
        let run: &mut kvm_run = self.fd.get_kvm_run();
        // SAFETY: the last exit was KVM_EXIT_IO, so `io` is the active union
        // field, and `data_offset` points inside the mmap'd kvm_run area that
        // KVM sized to hold the data. KVM copies it into the guest on the
        // next KVM_RUN.
        unsafe {
            let io = run.__bindgen_anon_1.io;
            let dst = (run as *mut kvm_run as *mut u8).add(io.data_offset as usize);
            let bytes = value.to_le_bytes();
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, usize::from(size).min(4));
        }
    }

    fn registers(&self) -> Result<CpuRegisters> {
        let r = self.fd.get_regs().map_err(|e| kvm_err("KVM_GET_REGS", e))?;
        let s = self
            .fd
            .get_sregs()
            .map_err(|e| kvm_err("KVM_GET_SREGS", e))?;
        Ok(CpuRegisters {
            ax: r.rax as u16,
            bx: r.rbx as u16,
            cx: r.rcx as u16,
            dx: r.rdx as u16,
            si: r.rsi as u16,
            di: r.rdi as u16,
            bp: r.rbp as u16,
            sp: r.rsp as u16,
            ip: r.rip as u16,
            flags: r.rflags as u16,
            cs: s.cs.selector,
            ds: s.ds.selector,
            es: s.es.selector,
            ss: s.ss.selector,
        })
    }
}

// errno values, to avoid a libc dependency for two constants.
const fn libc_eintr() -> i32 {
    4
}
const fn libc_eagain() -> i32 {
    11
}
