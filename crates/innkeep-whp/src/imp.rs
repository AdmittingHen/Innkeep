// SPDX-License-Identifier: GPL-2.0-or-later
//! WHP backend implementation (Windows x86-64 only).

#![allow(non_upper_case_globals)]

use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use innkeep_core::irqchip::IoapicOutput;
use innkeep_core::{
    Accelerator, CpuEntry, CpuRegisters, Error, GuestMemory, IrqLine, MemoryMapper, Result, Vcpu,
    VcpuExit, Vm, VmConfig,
};
use windows_sys::core::HRESULT;
use windows_sys::Win32::System::Hypervisor::*;

use crate::replay::{Access, Replay};

const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
const MAX_CPUS: u32 = 64;

// Segment attributes (VMX access-rights layout).
const ATTR_CODE64: u16 = 0xA09B;
const ATTR_CODE32: u16 = 0xC09B;
const ATTR_DATA: u16 = 0xC093;
const ATTR_TSS: u16 = 0x008B;
const ATTR_REAL_CODE: u16 = 0x009B;
const ATTR_REAL_DATA: u16 = 0x0093;

const CR0_PE: u64 = 1 << 0;
const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

fn check(what: &str, hr: HRESULT) -> Result<()> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(Error::Hypervisor(format!(
            "{what} failed: HRESULT {:#010x}",
            hr as u32
        )))
    }
}

#[derive(Debug, Default)]
pub struct WhpAccelerator;

impl Accelerator for WhpAccelerator {
    fn name(&self) -> &'static str {
        "whp"
    }

    fn probe(&self) -> std::result::Result<(), String> {
        let mut present: i32 = 0;
        let mut written = 0u32;
        // SAFETY: a 4-byte BOOL buffer for the capability.
        let hr = unsafe {
            WHvGetCapability(
                WHvCapabilityCodeHypervisorPresent,
                &mut present as *mut i32 as *mut c_void,
                4,
                &mut written,
            )
        };
        if hr < 0 {
            return Err(format!(
                "the Windows Hypervisor Platform isn't available (HRESULT {:#010x}); turn on the \
                 \"Windows Hypervisor Platform\" Windows feature",
                hr as u32
            ));
        }
        if present == 0 {
            return Err(
                "the Windows Hypervisor Platform is installed but no hypervisor is running \
                        (enable virtualization in the firmware settings, then the \"Windows \
                        Hypervisor Platform\" feature, and restart)"
                    .into(),
            );
        }
        Ok(())
    }

    fn create_vm(&self, memory: Arc<GuestMemory>, config: &VmConfig) -> Result<Box<dyn Vm>> {
        self.probe()
            .map_err(|why| Error::BackendUnavailable("whp", why))?;
        if config.interrupt_controller && !config.split_irqchip {
            return Err(Error::Hypervisor(
                "the Windows Hypervisor Platform needs the split interrupt controller".into(),
            ));
        }
        let mut part: WHV_PARTITION_HANDLE = 0;
        // SAFETY: out pointer to a handle.
        check("WHvCreatePartition", unsafe {
            WHvCreatePartition(&mut part)
        })?;
        let partition = Arc::new(Partition(part));
        let count: u32 = MAX_CPUS;
        // SAFETY: property buffers of the documented sizes.
        check("WHvSetPartitionProperty(ProcessorCount)", unsafe {
            WHvSetPartitionProperty(
                part,
                WHvPartitionPropertyCodeProcessorCount,
                &count as *const u32 as *const c_void,
                4,
            )
        })?;
        if config.interrupt_controller {
            let mode: WHV_X64_LOCAL_APIC_EMULATION_MODE = WHvX64LocalApicEmulationModeXApic;
            // SAFETY: as above.
            check("WHvSetPartitionProperty(LocalApicEmulationMode)", unsafe {
                WHvSetPartitionProperty(
                    part,
                    WHvPartitionPropertyCodeLocalApicEmulationMode,
                    &mode as *const _ as *const c_void,
                    std::mem::size_of_val(&mode) as u32,
                )
            })?;
        }
        if config.interrupt_controller {
            enable_enlightenments(part);
        }
        // SAFETY: a created, configured partition.
        check("WHvSetupPartition", unsafe { WHvSetupPartition(part) })?;
        for r in memory.regions() {
            // SAFETY: the region is backed by `memory`, kept alive by the VM.
            check("WHvMapGpaRange", unsafe {
                WHvMapGpaRange(
                    part,
                    (memory.host_address() as usize + r.host_offset) as *const c_void,
                    r.guest_addr,
                    r.size as u64,
                    WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute,
                )
            })?;
        }
        Ok(Box::new(WhpVm {
            partition,
            memory,
            config: *config,
        }))
    }
}

/// Hyper-V enlightenments the guest may use (bits of
/// WHV_SYNTHETIC_PROCESSOR_FEATURES): the Hyper-V CPUID leaves, the
/// reference counter and TSC page (a clock), SynIC and direct-mode
/// synthetic timers (a timer that needs no PIT), the APIC/TSC frequency
/// MSRs, hypercalls, VP index and the interrupt-control MSRs. Linux and
/// Windows guests find their time sources this way; there's no PIT, HPET
/// or PM timer to calibrate against.
const ENLIGHTENMENTS: u64 = (1 << 0) // HypervisorPresent
    | (1 << 1) // Hv1
    | (1 << 2) // AccessVpRunTimeReg
    | (1 << 3) // AccessPartitionReferenceCounter
    | (1 << 4) // AccessSynicRegs
    | (1 << 5) // AccessSyntheticTimerRegs
    | (1 << 6) // AccessIntrCtrlRegs
    | (1 << 7) // AccessHypercallRegs
    | (1 << 8) // AccessVpIndex
    | (1 << 9) // AccessPartitionReferenceTsc
    | (1 << 11) // AccessFrequencyRegs
    | (1 << 22); // DirectSyntheticTimers

/// Turns on the enlightenments this host supports (best effort).
fn enable_enlightenments(part: WHV_PARTITION_HANDLE) {
    // SAFETY: zeroed banks are valid output space.
    let mut supported: WHV_SYNTHETIC_PROCESSOR_FEATURES_BANKS = unsafe { std::mem::zeroed() };
    let mut written = 0u32;
    // SAFETY: buffer of the given size.
    let hr = unsafe {
        WHvGetCapability(
            WHvCapabilityCodeSyntheticProcessorFeaturesBanks,
            &mut supported as *mut _ as *mut c_void,
            std::mem::size_of_val(&supported) as u32,
            &mut written,
        )
    };
    if hr < 0 {
        eprintln!("[innkeep] whp: this Windows has no Hyper-V enlightenments for guests");
        return;
    }
    // SAFETY: the bank's integer view.
    let have = unsafe { supported.Anonymous.AsUINT64[0] };
    let mut banks: WHV_SYNTHETIC_PROCESSOR_FEATURES_BANKS = unsafe { std::mem::zeroed() };
    banks.BanksCount = 1;
    banks.Anonymous = WHV_SYNTHETIC_PROCESSOR_FEATURES_BANKS_0 {
        AsUINT64: [have & ENLIGHTENMENTS],
    };
    // SAFETY: as above.
    let hr = unsafe {
        WHvSetPartitionProperty(
            part,
            WHvPartitionPropertyCodeSyntheticProcessorFeaturesBanks,
            &banks as *const _ as *const c_void,
            std::mem::size_of_val(&banks) as u32,
        )
    };
    if hr < 0 {
        eprintln!(
            "[innkeep] whp: cannot enable Hyper-V enlightenments: {:#010x}",
            hr as u32
        );
    }
}

/// The partition handle, deleted when the last user drops it.
struct Partition(WHV_PARTITION_HANDLE);

// SAFETY: WHP partition handles may be used from any thread.
unsafe impl Send for Partition {}
unsafe impl Sync for Partition {}

impl Drop for Partition {
    fn drop(&mut self) {
        // SAFETY: our handle.
        unsafe { WHvDeletePartition(self.0) };
    }
}

struct WhpVm {
    partition: Arc<Partition>,
    memory: Arc<GuestMemory>,
    config: VmConfig,
}

/// Turns an MSI (address, data) into a WHP interrupt request.
fn request_interrupt(part: WHV_PARTITION_HANDLE, address: u64, data: u32) {
    let dest = ((address >> 12) & 0xFF) as u32;
    let logical = (address >> 2) & 1;
    let vector = data & 0xFF;
    let delivery = u64::from((data >> 8) & 7);
    let level = u64::from((data >> 15) & 1);
    let kind: u64 = match delivery {
        1 => WHvX64InterruptTypeLowestPriority as u64,
        4 => WHvX64InterruptTypeNmi as u64,
        5 => WHvX64InterruptTypeInit as u64,
        _ => WHvX64InterruptTypeFixed as u64,
    };
    let ctl = WHV_INTERRUPT_CONTROL {
        _bitfield: kind | (logical << 8) | (level << 12),
        Destination: dest,
        Vector: vector,
    };
    // SAFETY: a valid interrupt control structure.
    unsafe {
        WHvRequestInterrupt(
            part,
            &ctl,
            std::mem::size_of::<WHV_INTERRUPT_CONTROL>() as u32,
        )
    };
}

struct WhpIoapicOutput(Arc<Partition>);

impl IoapicOutput for WhpIoapicOutput {
    fn deliver(&self, address: u64, data: u32) {
        request_interrupt(self.0 .0, address, data);
    }
}

struct WhpMapper {
    partition: Arc<Partition>,
    mapped: Mutex<Vec<(usize, u64, u64)>>,
}

impl MemoryMapper for WhpMapper {
    fn map(&self, memory: &Arc<GuestMemory>, guest_addr: u64) -> Result<()> {
        let host = memory.host_address() as usize;
        // SAFETY: `memory` outlives the mapping (the caller keeps it).
        check("WHvMapGpaRange", unsafe {
            WHvMapGpaRange(
                self.partition.0,
                host as *const c_void,
                guest_addr,
                memory.size() as u64,
                WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite,
            )
        })?;
        self.mapped
            .lock()
            .expect("mapper lock")
            .push((host, guest_addr, memory.size() as u64));
        Ok(())
    }

    fn unmap(&self, memory: &Arc<GuestMemory>) -> Result<()> {
        let host = memory.host_address() as usize;
        let mut mapped = self.mapped.lock().expect("mapper lock");
        if let Some(i) = mapped.iter().position(|m| m.0 == host) {
            let (_, gpa, size) = mapped.remove(i);
            // SAFETY: a range we mapped.
            check("WHvUnmapGpaRange", unsafe {
                WHvUnmapGpaRange(self.partition.0, gpa, size)
            })?;
        }
        Ok(())
    }
}

impl Vm for WhpVm {
    fn create_vcpu(&mut self, id: u32, entry: &CpuEntry) -> Result<Box<dyn Vcpu>> {
        let part = self.partition.0;
        // SAFETY: a set-up partition.
        check("WHvCreateVirtualProcessor", unsafe {
            WHvCreateVirtualProcessor(part, id, 0)
        })?;
        let mut emulator: *mut c_void = std::ptr::null_mut();
        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: std::mem::size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(io_callback),
            WHvEmulatorMemoryCallback: Some(memory_callback),
            WHvEmulatorGetVirtualProcessorRegisters: Some(get_registers_callback),
            WHvEmulatorSetVirtualProcessorRegisters: Some(set_registers_callback),
            WHvEmulatorTranslateGvaPage: Some(translate_callback),
        };
        // SAFETY: valid callback table and out pointer.
        check("WHvEmulatorCreateEmulator", unsafe {
            WHvEmulatorCreateEmulator(&callbacks, &mut emulator)
        })?;
        let vcpu = WhpVcpu {
            partition: Arc::clone(&self.partition),
            id,
            emulator,
            memory: Arc::clone(&self.memory),
            replay: Replay::default(),
            pending: None,
            last_read: None,
        };
        match entry {
            CpuEntry::RealMode(e) => vcpu.set_regs(&[
                (
                    WHvX64RegisterCs,
                    seg(u64::from(e.cs) << 4, 0xFFFF, e.cs, ATTR_REAL_CODE),
                ),
                (
                    WHvX64RegisterSs,
                    seg(u64::from(e.ss) << 4, 0xFFFF, e.ss, ATTR_REAL_DATA),
                ),
                (WHvX64RegisterDs, seg(0, 0xFFFF, 0, ATTR_REAL_DATA)),
                (WHvX64RegisterEs, seg(0, 0xFFFF, 0, ATTR_REAL_DATA)),
                (WHvX64RegisterRip, reg64(u64::from(e.ip))),
                (WHvX64RegisterRsp, reg64(u64::from(e.sp))),
                (WHvX64RegisterRflags, reg64(2)),
            ])?,
            CpuEntry::Protected32(e) => {
                let data = seg(0, 0xFFFF_FFFF, e.data_selector, ATTR_DATA);
                vcpu.set_regs(&[
                    (
                        WHvX64RegisterCs,
                        seg(0, 0xFFFF_FFFF, e.code_selector, ATTR_CODE32),
                    ),
                    (WHvX64RegisterDs, data),
                    (WHvX64RegisterEs, data),
                    (WHvX64RegisterFs, data),
                    (WHvX64RegisterGs, data),
                    (WHvX64RegisterSs, data),
                    (WHvX64RegisterTr, seg(0, 0x67, 0, ATTR_TSS)),
                    (WHvX64RegisterGdtr, table(e.gdt_base, e.gdt_limit)),
                    (WHvX64RegisterIdtr, table(0, 0)),
                    (WHvX64RegisterCr0, reg64(CR0_PE | CR0_ET | CR0_NE)),
                    (WHvX64RegisterCr3, reg64(0)),
                    (WHvX64RegisterCr4, reg64(0)),
                    (WHvX64RegisterEfer, reg64(0)),
                    (WHvX64RegisterRip, reg64(u64::from(e.eip))),
                    (WHvX64RegisterRbx, reg64(u64::from(e.ebx))),
                    (WHvX64RegisterRflags, reg64(2)),
                ])?
            }
            CpuEntry::Long64(e) => {
                let data = seg(0, 0xFFFF_FFFF, e.data_selector, ATTR_DATA);
                vcpu.set_regs(&[
                    (
                        WHvX64RegisterCs,
                        seg(0, 0xFFFF_FFFF, e.code_selector, ATTR_CODE64),
                    ),
                    (WHvX64RegisterDs, data),
                    (WHvX64RegisterEs, data),
                    (WHvX64RegisterFs, data),
                    (WHvX64RegisterGs, data),
                    (WHvX64RegisterSs, data),
                    (WHvX64RegisterTr, seg(0, 0xFFFF, 0, ATTR_TSS)),
                    (WHvX64RegisterGdtr, table(e.gdt_base, e.gdt_limit)),
                    (WHvX64RegisterIdtr, table(0, 0)),
                    (WHvX64RegisterCr0, reg64(CR0_PE | CR0_ET | CR0_NE | CR0_PG)),
                    (WHvX64RegisterCr3, reg64(e.cr3)),
                    (WHvX64RegisterCr4, reg64(CR4_PAE)),
                    (WHvX64RegisterEfer, reg64(EFER_LME | EFER_LMA)),
                    (WHvX64RegisterRip, reg64(e.rip)),
                    (WHvX64RegisterRsp, reg64(e.rsp)),
                    (WHvX64RegisterRbp, reg64(e.rsp)),
                    (WHvX64RegisterRsi, reg64(e.rsi)),
                    (WHvX64RegisterRflags, reg64(2)),
                ])?
            }
            // The hypervisor's local APIC holds application processors in
            // wait-for-SIPI until the boot CPU starts them.
            CpuEntry::WaitForStartup => {}
        }
        Ok(Box::new(vcpu))
    }

    fn irq_line(&self) -> Option<Arc<dyn IrqLine>> {
        None // devices go through the userspace I/O APIC
    }

    fn memory_mapper(&self) -> Option<Arc<dyn MemoryMapper>> {
        Some(Arc::new(WhpMapper {
            partition: Arc::clone(&self.partition),
            mapped: Mutex::new(Vec::new()),
        }))
    }

    fn ioapic_output(&self) -> Option<Arc<dyn IoapicOutput>> {
        self.config.split_irqchip.then(|| {
            Arc::new(WhpIoapicOutput(Arc::clone(&self.partition))) as Arc<dyn IoapicOutput>
        })
    }
}

fn reg64(v: u64) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE { Reg64: v }
}

fn seg(base: u64, limit: u32, selector: u16, attributes: u16) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE {
        Segment: WHV_X64_SEGMENT_REGISTER {
            Base: base,
            Limit: limit,
            Selector: selector,
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 {
                Attributes: attributes,
            },
        },
    }
}

fn table(base: u64, limit: u16) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE {
        Table: WHV_X64_TABLE_REGISTER {
            Pad: [0; 3],
            Limit: limit,
            Base: base,
        },
    }
}

/// An exit the emulator is working through.
#[derive(Clone, Copy)]
enum PendingExit {
    Mmio(WHV_VP_EXIT_CONTEXT, WHV_MEMORY_ACCESS_CONTEXT),
    Io(WHV_VP_EXIT_CONTEXT, WHV_X64_IO_PORT_ACCESS_CONTEXT),
}

struct WhpVcpu {
    partition: Arc<Partition>,
    id: u32,
    emulator: *mut c_void,
    memory: Arc<GuestMemory>,
    replay: Replay,
    pending: Option<PendingExit>,
    /// Size of the read handed to the VMM, waiting for its answer.
    last_read: Option<u8>,
}

// SAFETY: the emulator handle is only used by the thread running this vCPU.
unsafe impl Send for WhpVcpu {}

impl Drop for WhpVcpu {
    fn drop(&mut self) {
        // SAFETY: our emulator and virtual processor.
        unsafe {
            WHvEmulatorDestroyEmulator(self.emulator);
            WHvDeleteVirtualProcessor(self.partition.0, self.id);
        }
    }
}

/// What the emulator callbacks see (passed as their context pointer).
struct EmuContext<'a> {
    partition: WHV_PARTITION_HANDLE,
    vp: u32,
    memory: &'a GuestMemory,
    replay: &'a mut Replay,
}

unsafe extern "system" fn io_callback(
    ctx: *const c_void,
    io: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> HRESULT {
    // SAFETY: the context is the EmuContext passed to TryIoEmulation, and
    // `io` is valid for this call.
    let (ctx, io) = unsafe { (&mut *(ctx as *mut EmuContext), &mut *io) };
    let size = io.AccessSize as u8;
    let a = if io.Direction == 0 {
        Access::IoIn {
            port: io.Port,
            size,
        }
    } else {
        Access::IoOut {
            port: io.Port,
            size,
            value: io.Data,
        }
    };
    match ctx.replay.access(a) {
        Some(v) => {
            if io.Direction == 0 {
                io.Data = v as u32;
            }
            0
        }
        None => E_FAIL,
    }
}

unsafe extern "system" fn memory_callback(
    ctx: *const c_void,
    m: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> HRESULT {
    // SAFETY: as for `io_callback`.
    let (ctx, m) = unsafe { (&mut *(ctx as *mut EmuContext), &mut *m) };
    let size = usize::from(m.AccessSize).min(8);
    let read = m.Direction == 0;
    // Ordinary RAM (e.g. the other operand of a MOVS): direct.
    if ctx.memory.contains(m.GpaAddress, size as u64) {
        let ok = if read {
            ctx.memory.read(m.GpaAddress, &mut m.Data[..size]).is_ok()
        } else {
            ctx.memory.write(m.GpaAddress, &m.Data[..size]).is_ok()
        };
        return if ok { 0 } else { E_FAIL };
    }
    let a = if read {
        Access::MmioRead {
            addr: m.GpaAddress,
            size: size as u8,
        }
    } else {
        let mut b = [0u8; 8];
        b[..size].copy_from_slice(&m.Data[..size]);
        Access::MmioWrite {
            addr: m.GpaAddress,
            size: size as u8,
            value: u64::from_le_bytes(b),
        }
    };
    match ctx.replay.access(a) {
        Some(v) => {
            if read {
                m.Data[..size].copy_from_slice(&v.to_le_bytes()[..size]);
            }
            0
        }
        None => E_FAIL,
    }
}

unsafe extern "system" fn get_registers_callback(
    ctx: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *mut WHV_REGISTER_VALUE,
) -> HRESULT {
    // SAFETY: context as above; arrays from the emulator.
    let ctx = unsafe { &*(ctx as *const EmuContext) };
    unsafe { WHvGetVirtualProcessorRegisters(ctx.partition, ctx.vp, names, count, values) }
}

unsafe extern "system" fn set_registers_callback(
    ctx: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *const WHV_REGISTER_VALUE,
) -> HRESULT {
    // SAFETY: as above.
    let ctx = unsafe { &*(ctx as *const EmuContext) };
    unsafe { WHvSetVirtualProcessorRegisters(ctx.partition, ctx.vp, names, count, values) }
}

unsafe extern "system" fn translate_callback(
    ctx: *const c_void,
    gva: u64,
    flags: WHV_TRANSLATE_GVA_FLAGS,
    result: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    gpa: *mut u64,
) -> HRESULT {
    // SAFETY: as above.
    let ctx = unsafe { &*(ctx as *const EmuContext) };
    let mut r = WHV_TRANSLATE_GVA_RESULT {
        ResultCode: 0,
        Reserved: 0,
    };
    let hr = unsafe { WHvTranslateGva(ctx.partition, ctx.vp, gva, flags, &mut r, gpa) };
    unsafe { *result = r.ResultCode };
    hr
}

impl WhpVcpu {
    fn set_regs(&self, regs: &[(WHV_REGISTER_NAME, WHV_REGISTER_VALUE)]) -> Result<()> {
        let names: Vec<WHV_REGISTER_NAME> = regs.iter().map(|r| r.0).collect();
        let values: Vec<WHV_REGISTER_VALUE> = regs.iter().map(|r| r.1).collect();
        // SAFETY: matching arrays.
        check("WHvSetVirtualProcessorRegisters", unsafe {
            WHvSetVirtualProcessorRegisters(
                self.partition.0,
                self.id,
                names.as_ptr(),
                names.len() as u32,
                values.as_ptr(),
            )
        })
    }

    /// Runs (or re-runs) the emulator on the pending exit. Returns whether
    /// the instruction completed.
    fn emulate(&mut self) -> Result<bool> {
        let Some(p) = self.pending else {
            return Ok(true);
        };
        self.replay.begin();
        let mut ctx = EmuContext {
            partition: self.partition.0,
            vp: self.id,
            memory: &self.memory,
            replay: &mut self.replay,
        };
        let mut status = WHV_EMULATOR_STATUS { AsUINT32: 0 };
        let ctxp = &mut ctx as *mut EmuContext as *const c_void;
        // SAFETY: the exit contexts are copies from the last run; the
        // callbacks get `ctx`, which outlives the call.
        let hr = unsafe {
            match &p {
                PendingExit::Mmio(vp, m) => {
                    WHvEmulatorTryMmioEmulation(self.emulator, ctxp, vp, m, &mut status)
                }
                PendingExit::Io(vp, io) => {
                    WHvEmulatorTryIoEmulation(self.emulator, ctxp, vp, io, &mut status)
                }
            }
        };
        check("WHvEmulatorTry*Emulation", hr)?;
        // SAFETY: plain integer view of the status union.
        let s = unsafe { status.AsUINT32 };
        if s & 1 != 0 {
            self.pending = None;
            return Ok(true);
        }
        if self.replay.waiting() {
            return Ok(false);
        }
        Err(Error::Hypervisor(format!(
            "the instruction emulator failed (status {s:#x})"
        )))
    }
}

impl Vcpu for WhpVcpu {
    fn run(&mut self) -> Result<VcpuExit> {
        loop {
            // Accesses waiting for the VMM come first, in order.
            if let Some(a) = self.replay.next_exit() {
                return Ok(match a {
                    Access::IoIn { port, size } => {
                        self.last_read = Some(size);
                        VcpuExit::IoIn { port, size }
                    }
                    Access::IoOut { port, size, value } => VcpuExit::IoOut { port, size, value },
                    Access::MmioRead { addr, size } => {
                        self.last_read = Some(size);
                        VcpuExit::MmioRead { addr, size }
                    }
                    Access::MmioWrite { addr, size, value } => {
                        VcpuExit::MmioWrite { addr, size, value }
                    }
                });
            }
            if self.pending.is_some() {
                if self.replay.waiting() {
                    // The VMM hasn't answered the read yet (shouldn't happen).
                    return Ok(VcpuExit::Yield);
                }
                self.emulate()?;
                continue;
            }
            if self.replay.drained() {
                self.replay.clear();
            }

            // SAFETY: zeroed exit context is valid output space.
            let mut exit: WHV_RUN_VP_EXIT_CONTEXT = unsafe { std::mem::zeroed() };
            // SAFETY: our partition and VP; buffer of the given size.
            check("WHvRunVirtualProcessor", unsafe {
                WHvRunVirtualProcessor(
                    self.partition.0,
                    self.id,
                    &mut exit as *mut _ as *mut c_void,
                    std::mem::size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
                )
            })?;
            match exit.ExitReason {
                WHvRunVpExitReasonMemoryAccess => {
                    // SAFETY: the union member for this exit reason.
                    self.pending = Some(PendingExit::Mmio(exit.VpContext, unsafe {
                        exit.Anonymous.MemoryAccess
                    }));
                    self.emulate()?;
                }
                WHvRunVpExitReasonX64IoPortAccess => {
                    // SAFETY: as above.
                    self.pending = Some(PendingExit::Io(exit.VpContext, unsafe {
                        exit.Anonymous.IoPortAccess
                    }));
                    self.emulate()?;
                }
                WHvRunVpExitReasonX64ApicEoi => {
                    // SAFETY: as above.
                    let v = unsafe { exit.Anonymous.ApicEoi.InterruptVector };
                    return Ok(VcpuExit::IoapicEoi { vector: v as u8 });
                }
                WHvRunVpExitReasonX64Halt => {
                    // The local APIC is emulated, so a halted CPU wakes on
                    // its next interrupt; don't spin.
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    return Ok(VcpuExit::Yield);
                }
                WHvRunVpExitReasonCanceled | WHvRunVpExitReasonX64InterruptWindow => {
                    return Ok(VcpuExit::Yield)
                }
                WHvRunVpExitReasonUnrecoverableException => {
                    return Ok(VcpuExit::Shutdown("guest triple-faulted".into()))
                }
                WHvRunVpExitReasonInvalidVpRegisterValue => {
                    return Err(Error::Hypervisor("invalid virtual processor state".into()))
                }
                other => return Err(Error::Hypervisor(format!("unhandled WHP exit {other:#x}"))),
            }
        }
    }

    fn set_io_in_data(&mut self, value: u32) {
        if self.last_read.take().is_some() {
            self.replay.answer(u64::from(value));
        }
    }

    fn set_mmio_read_data(&mut self, data: &[u8]) {
        if self.last_read.take().is_some() {
            let mut b = [0u8; 8];
            let n = data.len().min(8);
            b[..n].copy_from_slice(&data[..n]);
            self.replay.answer(u64::from_le_bytes(b));
        }
    }

    fn registers(&self) -> Result<CpuRegisters> {
        let names = [
            WHvX64RegisterRax,
            WHvX64RegisterRbx,
            WHvX64RegisterRip,
            WHvX64RegisterRsp,
            WHvX64RegisterRflags,
        ];
        // SAFETY: zeroed values are valid output space.
        let mut v: [WHV_REGISTER_VALUE; 5] = unsafe { std::mem::zeroed() };
        // SAFETY: matching arrays.
        check("WHvGetVirtualProcessorRegisters", unsafe {
            WHvGetVirtualProcessorRegisters(
                self.partition.0,
                self.id,
                names.as_ptr(),
                5,
                v.as_mut_ptr(),
            )
        })?;
        // SAFETY: 64-bit views of general registers.
        let r = |i: usize| unsafe { v[i].Reg64 } as u16;
        Ok(CpuRegisters {
            ax: r(0),
            bx: r(1),
            ip: r(2),
            sp: r(3),
            flags: r(4),
            ..Default::default()
        })
    }
}
