// SPDX-License-Identifier: GPL-2.0-or-later
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use innkeep_core::{
    Accelerator, CpuEntry, CpuRegisters, Error, GuestMemory, IrqLine, Long64Entry, MemoryMapper,
    Protected32Entry, RealModeEntry, Result, Vcpu, VcpuExit, Vm, VmConfig,
};
use kvm_bindings::{
    kvm_pit_config, kvm_run, kvm_segment, kvm_sregs, kvm_userspace_memory_region,
    KVM_MAX_CPUID_ENTRIES, KVM_PIT_SPEAKER_DUMMY,
};
use kvm_ioctls::{Kvm, VcpuExit as KvmExit, VcpuFd, VmFd};

/// Intel CPUs without "unrestricted guest" need a TSS for real mode. Three
/// pages just under 4 GiB, outside any RAM we map, as QEMU and Firecracker do.
const TSS_ADDRESS: usize = 0xFFFB_D000;

// Control register and EFER bits for 64-bit entry.
const CR0_PE: u64 = 1 << 0;
const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

// Local APIC register offsets and delivery modes, for wiring the PIC
// through LINT0 ("virtual wire" mode) like a PC firmware does.
const APIC_LVT0: usize = 0x350;
const APIC_LVT1: usize = 0x360;
const APIC_MODE_NMI: u32 = 0x4;
const APIC_MODE_EXTINT: u32 = 0x7;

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

    fn create_vm(&self, memory: Arc<GuestMemory>, config: &VmConfig) -> Result<Box<dyn Vm>> {
        self.probe()
            .map_err(|why| Error::BackendUnavailable("kvm", why))?;
        let kvm = Kvm::new().map_err(|e| kvm_err("open /dev/kvm", e))?;
        let vm = kvm.create_vm().map_err(|e| kvm_err("KVM_CREATE_VM", e))?;
        vm.set_tss_address(TSS_ADDRESS)
            .map_err(|e| kvm_err("KVM_SET_TSS_ADDR", e))?;

        if config.split_irqchip {
            // Only the local APICs in the kernel; Innkeep emulates the I/O
            // APIC (and there's no PIC or PIT). Must precede vCPU creation.
            let mut cap = kvm_bindings::kvm_enable_cap {
                cap: kvm_bindings::KVM_CAP_SPLIT_IRQCHIP,
                ..Default::default()
            };
            cap.args[0] = innkeep_core::irqchip::PINS as u64;
            vm.enable_cap(&cap)
                .map_err(|e| kvm_err("KVM_ENABLE_CAP(SPLIT_IRQCHIP)", e))?;
        } else if config.interrupt_controller {
            // PIC + IOAPIC + local APICs and the PIT, emulated in the kernel.
            // Must exist before any vCPU is created.
            vm.create_irq_chip()
                .map_err(|e| kvm_err("KVM_CREATE_IRQCHIP", e))?;
            let pit = kvm_pit_config {
                flags: KVM_PIT_SPEAKER_DUMMY,
                ..Default::default()
            };
            vm.create_pit2(pit)
                .map_err(|e| kvm_err("KVM_CREATE_PIT2", e))?;
        }

        for (slot, r) in memory.regions().iter().enumerate() {
            let region = kvm_userspace_memory_region {
                slot: slot as u32,
                flags: 0,
                guest_phys_addr: r.guest_addr,
                memory_size: r.size as u64,
                userspace_addr: memory.host_address() + r.host_offset as u64,
            };
            // SAFETY: the region is backed by `memory`, which this VM keeps
            // alive through its `Arc` for as long as the VM exists.
            unsafe { vm.set_user_memory_region(region) }
                .map_err(|e| kvm_err("KVM_SET_USER_MEMORY_REGION", e))?;
        }

        let vm = Arc::new(vm);
        Ok(Box::new(KvmVm {
            kvm,
            mapper: Arc::new(KvmMemoryMapper {
                vm: Arc::clone(&vm),
                slots: std::sync::Mutex::new(Vec::new()),
            }),
            vm,
            config: *config,
            _memory: memory,
        }))
    }
}

struct KvmVm {
    kvm: Kvm,
    vm: Arc<VmFd>,
    mapper: Arc<KvmMemoryMapper>,
    config: VmConfig,
    // Keeps guest RAM alive while KVM has it mapped.
    _memory: Arc<GuestMemory>,
}

/// Extra KVM memory slots (slots 0 and 1 are guest RAM).
/// Slots below this hold guest RAM.
const FIRST_EXTRA_SLOT: u32 = 2;

struct KvmMemoryMapper {
    vm: Arc<VmFd>,
    /// (slot number, host address, size, mapped memory) per extra mapping.
    slots: std::sync::Mutex<Vec<(u32, u64, Arc<GuestMemory>)>>,
}

impl KvmMemoryMapper {
    fn set_region(
        &self,
        slot: u32,
        guest_addr: u64,
        memory: &GuestMemory,
        size: u64,
    ) -> Result<()> {
        let region = kvm_userspace_memory_region {
            slot,
            flags: 0,
            guest_phys_addr: guest_addr,
            memory_size: size,
            userspace_addr: memory.host_address(),
        };
        // SAFETY: the memory stays alive while mapped: `slots` holds an Arc
        // to it until the slot is deleted (size 0).
        unsafe { self.vm.set_user_memory_region(region) }
            .map_err(|e| kvm_err("KVM_SET_USER_MEMORY_REGION", e))
    }
}

impl MemoryMapper for KvmMemoryMapper {
    fn map(&self, memory: &Arc<GuestMemory>, guest_addr: u64) -> Result<()> {
        let mut slots = self.slots.lock().expect("slot lock");
        let existing = slots.iter().position(|(_, _, m)| Arc::ptr_eq(m, memory));
        let slot = match existing {
            Some(i) => {
                let slot = slots[i].0;
                // KVM can't move a slot; delete it, then re-add it.
                self.set_region(slot, slots[i].1, memory, 0)?;
                slots.remove(i);
                slot
            }
            None => (FIRST_EXTRA_SLOT..)
                .find(|n| slots.iter().all(|(s, _, _)| s != n))
                .expect("free slot number"),
        };
        self.set_region(slot, guest_addr, memory, memory.size() as u64)?;
        slots.push((slot, guest_addr, Arc::clone(memory)));
        Ok(())
    }

    fn unmap(&self, memory: &Arc<GuestMemory>) -> Result<()> {
        let mut slots = self.slots.lock().expect("slot lock");
        if let Some(i) = slots.iter().position(|(_, _, m)| Arc::ptr_eq(m, memory)) {
            let (slot, addr, _) = slots[i];
            self.set_region(slot, addr, memory, 0)?;
            slots.remove(i);
        }
        Ok(())
    }
}

/// Raises interrupt lines on KVM's in-kernel PIC and IOAPIC.
struct KvmIrqLine(Arc<VmFd>);

impl IrqLine for KvmIrqLine {
    fn set_level(&self, irq: u32, high: bool) {
        // Fails only if the irqchip is missing, which `irq_line` rules out.
        let _ = self.0.set_irq_line(irq, high);
    }

    fn signal_msi(&self, address: u64, data: u32) {
        let msi = kvm_bindings::kvm_msi {
            address_lo: address as u32,
            address_hi: (address >> 32) as u32,
            data,
            ..Default::default()
        };
        let _ = self.0.signal_msi(msi);
    }
}

fn set_real_mode(fd: &VcpuFd, entry: &RealModeEntry) -> Result<()> {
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
    fd.set_regs(&regs).map_err(|e| kvm_err("KVM_SET_REGS", e))
}

fn flat_segment(selector: u16, code: bool) -> kvm_segment {
    kvm_segment {
        base: 0,
        limit: 0xFFFF_FFFF,
        selector,
        type_: if code { 0xB } else { 0x3 }, // execute/read accessed, or read/write accessed
        present: 1,
        dpl: 0,
        db: u8::from(!code), // 64-bit code segments must have D=0
        s: 1,
        l: u8::from(code),
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

fn long_mode_sregs(mut sregs: kvm_sregs, entry: &Long64Entry) -> kvm_sregs {
    sregs.gdt.base = entry.gdt_base;
    sregs.gdt.limit = entry.gdt_limit;
    sregs.idt.base = 0;
    sregs.idt.limit = 0;

    sregs.cs = flat_segment(entry.code_selector, true);
    let data = flat_segment(entry.data_selector, false);
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    // VM entry in long mode needs a usable 64-bit TSS in TR.
    sregs.tr = kvm_segment {
        base: 0,
        limit: 0xFFFF,
        selector: 0,
        type_: 0xB, // 64-bit TSS, busy
        present: 1,
        s: 0,
        ..Default::default()
    };

    sregs.cr0 = CR0_PE | CR0_ET | CR0_NE | CR0_PG;
    sregs.cr3 = entry.cr3;
    sregs.cr4 = CR4_PAE;
    sregs.efer = EFER_LME | EFER_LMA;
    sregs
}

fn protected_mode_sregs(mut sregs: kvm_sregs, entry: &Protected32Entry) -> kvm_sregs {
    sregs.gdt.base = entry.gdt_base;
    sregs.gdt.limit = entry.gdt_limit;
    sregs.idt.base = 0;
    sregs.idt.limit = 0;
    let mut code = flat_segment(entry.code_selector, true);
    code.l = 0;
    code.db = 1;
    sregs.cs = code;
    let data = flat_segment(entry.data_selector, false);
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    // PVH: a 32-bit TSS in TR, base 0, limit 0x67.
    sregs.tr = kvm_segment {
        base: 0,
        limit: 0x67,
        selector: 0,
        type_: 0xB,
        present: 1,
        s: 0,
        ..Default::default()
    };
    sregs.cr0 = CR0_PE | CR0_ET | CR0_NE;
    sregs.cr3 = 0;
    sregs.cr4 = 0;
    sregs.efer = 0;
    sregs
}

impl KvmVm {
    /// Shows the guest the host CPU's features (as filtered by KVM), with
    /// this vCPU's APIC ID filled in so the guest can tell its CPUs apart.
    fn set_cpuid(&self, fd: &VcpuFd, id: u32) -> Result<()> {
        let mut cpuid = self
            .kvm
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .map_err(|e| kvm_err("KVM_GET_SUPPORTED_CPUID", e))?;
        for entry in cpuid.as_mut_slice() {
            match entry.function {
                // Initial APIC ID in EBX[31:24].
                0x1 => entry.ebx = (entry.ebx & 0x00FF_FFFF) | (id << 24),
                // x2APIC ID in EDX for the Intel topology leaves.
                0xB | 0x1F => entry.edx = id,
                // AMD's extended APIC ID.
                0x8000_001E => entry.eax = id,
                _ => {}
            }
        }
        fd.set_cpuid2(&cpuid)
            .map_err(|e| kvm_err("KVM_SET_CPUID2", e))
    }

    fn set_long_mode(&self, fd: &VcpuFd, entry: &Long64Entry) -> Result<()> {
        let sregs = fd.get_sregs().map_err(|e| kvm_err("KVM_GET_SREGS", e))?;
        fd.set_sregs(&long_mode_sregs(sregs, entry))
            .map_err(|e| kvm_err("KVM_SET_SREGS", e))?;

        let mut regs = fd.get_regs().map_err(|e| kvm_err("KVM_GET_REGS", e))?;
        regs.rip = entry.rip;
        regs.rsp = entry.rsp;
        regs.rbp = entry.rsp;
        regs.rsi = entry.rsi;
        regs.rflags = 0x2;
        fd.set_regs(&regs).map_err(|e| kvm_err("KVM_SET_REGS", e))?;

        if self.config.interrupt_controller {
            set_virtual_wire_mode(fd)?;
        }
        Ok(())
    }
}

/// Routes PIC interrupts through LINT0 and NMIs through LINT1, which is
/// what PC firmware leaves set up before it hands over to the OS.
fn set_virtual_wire_mode(fd: &VcpuFd) -> Result<()> {
    let mut lapic = fd.get_lapic().map_err(|e| kvm_err("KVM_GET_LAPIC", e))?;
    let mut set_mode = |reg: usize, mode: u32| {
        let bytes: [u8; 4] = std::array::from_fn(|i| lapic.regs[reg + i] as u8);
        let value = (u32::from_le_bytes(bytes) & !0x700) | (mode << 8);
        for (i, b) in value.to_le_bytes().iter().enumerate() {
            lapic.regs[reg + i] = *b as _;
        }
    };
    set_mode(APIC_LVT0, APIC_MODE_EXTINT);
    set_mode(APIC_LVT1, APIC_MODE_NMI);
    fd.set_lapic(&lapic)
        .map_err(|e| kvm_err("KVM_SET_LAPIC", e))
}

impl Vm for KvmVm {
    fn create_vcpu(&mut self, id: u32, entry: &CpuEntry) -> Result<Box<dyn Vcpu>> {
        let fd = self
            .vm
            .create_vcpu(u64::from(id))
            .map_err(|e| kvm_err("KVM_CREATE_VCPU", e))?;
        match entry {
            CpuEntry::RealMode(entry) => set_real_mode(&fd, entry)?,
            CpuEntry::Long64(entry) => {
                self.set_cpuid(&fd, id)?;
                self.set_long_mode(&fd, entry)?;
            }
            CpuEntry::Protected32(entry) => {
                self.set_cpuid(&fd, id)?;
                let sregs = fd.get_sregs().map_err(|e| kvm_err("KVM_GET_SREGS", e))?;
                fd.set_sregs(&protected_mode_sregs(sregs, entry))
                    .map_err(|e| kvm_err("KVM_SET_SREGS", e))?;
                let mut regs = fd.get_regs().map_err(|e| kvm_err("KVM_GET_REGS", e))?;
                regs.rip = u64::from(entry.eip);
                regs.rbx = u64::from(entry.ebx);
                regs.rflags = 0x2;
                fd.set_regs(&regs).map_err(|e| kvm_err("KVM_SET_REGS", e))?;
                if self.config.interrupt_controller {
                    set_virtual_wire_mode(&fd)?;
                }
            }
            CpuEntry::WaitForStartup => {
                if !self.config.interrupt_controller {
                    return Err(Error::Hypervisor(
                        "secondary CPUs need the interrupt controller".into(),
                    ));
                }
                // KVM keeps non-boot vCPUs waiting for INIT/SIPI by itself.
                self.set_cpuid(&fd, id)?;
                set_virtual_wire_mode(&fd)?;
            }
        }
        Ok(Box::new(KvmVcpu {
            fd,
            queued: VecDeque::new(),
            pending_in: None,
            pending_mmio_read: None,
        }))
    }

    fn memory_mapper(&self) -> Option<Arc<dyn MemoryMapper>> {
        Some(Arc::clone(&self.mapper) as Arc<dyn MemoryMapper>)
    }

    fn irq_line(&self) -> Option<Arc<dyn IrqLine>> {
        (self.config.interrupt_controller && !self.config.split_irqchip)
            .then(|| Arc::new(KvmIrqLine(Arc::clone(&self.vm))) as Arc<dyn IrqLine>)
    }

    fn ioapic_output(&self) -> Option<Arc<dyn innkeep_core::irqchip::IoapicOutput>> {
        self.config.split_irqchip.then(|| {
            Arc::new(KvmIoapicOutput {
                vm: Arc::clone(&self.vm),
                routes: std::sync::Mutex::new([None; innkeep_core::irqchip::PINS]),
            }) as Arc<dyn innkeep_core::irqchip::IoapicOutput>
        })
    }
}

/// The userspace I/O APIC's way into KVM's local APICs. Interrupts go as
/// MSIs; the routes are also registered as GSI routes 0-23 because that's
/// how KVM learns which vectors are level-triggered and must exit to
/// userspace on EOI.
struct KvmIoapicOutput {
    vm: Arc<VmFd>,
    routes: std::sync::Mutex<[Option<(u64, u32)>; innkeep_core::irqchip::PINS]>,
}

impl innkeep_core::irqchip::IoapicOutput for KvmIoapicOutput {
    fn deliver(&self, address: u64, data: u32) {
        let msi = kvm_bindings::kvm_msi {
            address_lo: address as u32,
            address_hi: (address >> 32) as u32,
            data,
            ..Default::default()
        };
        let _ = self.vm.signal_msi(msi);
    }

    fn reprogrammed(&self, pin: usize, msi: Option<(u64, u32)>) {
        let mut routes = self.routes.lock().expect("routes lock");
        if pin >= routes.len() || routes[pin] == msi {
            return;
        }
        routes[pin] = msi;
        let entries: Vec<kvm_bindings::kvm_irq_routing_entry> = routes
            .iter()
            .enumerate()
            .filter_map(|(gsi, r)| {
                let (address, data) = (*r)?;
                let mut e = kvm_bindings::kvm_irq_routing_entry {
                    gsi: gsi as u32,
                    type_: kvm_bindings::KVM_IRQ_ROUTING_MSI,
                    ..Default::default()
                };
                e.u.msi = kvm_bindings::kvm_irq_routing_msi {
                    address_lo: address as u32,
                    address_hi: (address >> 32) as u32,
                    data,
                    ..Default::default()
                };
                Some(e)
            })
            .collect();
        let Ok(mut table) = kvm_bindings::KvmIrqRouting::new(entries.len()) else {
            return;
        };
        table.as_mut_slice().copy_from_slice(&entries);
        let _ = self.vm.set_gsi_routing(&table);
    }
}

struct KvmVcpu {
    fd: VcpuFd,
    /// Extra exits from one `rep outs` instruction, delivered one per `run`.
    queued: VecDeque<VcpuExit>,
    /// Size of the `IN` waiting for data, if any.
    pending_in: Option<u8>,
    /// Size of the MMIO read waiting for data, if any.
    pending_mmio_read: Option<u8>,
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
            KvmExit::MmioRead(addr, data) => {
                self.pending_mmio_read = Some(data.len() as u8);
                Ok(VcpuExit::MmioRead {
                    addr,
                    size: data.len() as u8,
                })
            }
            KvmExit::MmioWrite(addr, data) => Ok(VcpuExit::MmioWrite {
                addr,
                size: data.len() as u8,
                value: {
                    let mut b = [0u8; 8];
                    let n = data.len().min(8);
                    b[..n].copy_from_slice(&data[..n]);
                    u64::from_le_bytes(b)
                },
            }),
            KvmExit::Hlt => Ok(VcpuExit::Halt),
            KvmExit::IoapicEoi(vector) => Ok(VcpuExit::IoapicEoi { vector }),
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

    fn set_mmio_read_data(&mut self, data: &[u8]) {
        let Some(size) = self.pending_mmio_read.take() else {
            return;
        };
        let run: &mut kvm_run = self.fd.get_kvm_run();
        // SAFETY: the last exit was KVM_EXIT_MMIO, so `mmio` is the active
        // union field; KVM copies `data` into the guest on the next KVM_RUN.
        unsafe {
            let mmio = &mut run.__bindgen_anon_1.mmio;
            let n = usize::from(size).min(data.len()).min(mmio.data.len());
            mmio.data[..n].copy_from_slice(&data[..n]);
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
