// SPDX-License-Identifier: GPL-2.0-or-later
//! An AArch64 CPU, interpreted: EL0 and EL1, the A64 integer instruction
//! set, the system registers an OS uses, exceptions, the generic timer and
//! the MMU (see [`crate::mmu`]). Floating point and SIMD come later; the
//! CPU reports them absent, which Linux supports.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crate::mmu::{Access, Fault, Tlb};
use crate::Bus;

/// Exception classes (ESR_EL1.EC).
pub mod ec {
    pub const UNKNOWN: u32 = 0x00;
    pub const WFX: u32 = 0x01;
    pub const FP: u32 = 0x07;
    pub const SVC: u32 = 0x15;
    pub const HVC: u32 = 0x16;
    pub const SMC: u32 = 0x17;
    pub const IABORT_LOWER: u32 = 0x20;
    pub const IABORT_SAME: u32 = 0x21;
    pub const PC_ALIGN: u32 = 0x22;
    pub const DABORT_LOWER: u32 = 0x24;
    pub const DABORT_SAME: u32 = 0x25;
    pub const SP_ALIGN: u32 = 0x26;
    pub const BRK: u32 = 0x3C;
}

/// ID and cache-type register values (the JIT reads them as constants).
pub(crate) struct IdValues {
    pub midr_el1: u64,
    pub id_aa64isar0_el1: u64,
    pub id_aa64isar1_el1: u64,
    pub id_aa64mmfr0_el1: u64,
    pub ctr_el0: u64,
    pub dczid_el0: u64,
}

pub(crate) const ID_VALUES: IdValues = IdValues {
    midr_el1: 0x410F_D083,
    id_aa64isar0_el1: 0x1021_0000,
    id_aa64isar1_el1: 0x0010_0000,
    id_aa64mmfr0_el1: 0x0F00_0021,
    ctr_el0: 0x9444_C004,
    dczid_el0: 4,
};

/// Why the CPU stopped stepping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// WFI with nothing pending: sleep until an interrupt.
    Wfi,
    /// HVC/SMC: a firmware call (PSCI) with the function ID in x0.
    FirmwareCall,
    /// A device asked to power off or reset.
    PowerOff(u32),
    Reset,
}

/// System register encoding: op0, op1, CRn, CRm, op2.
pub const fn sysreg(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    (op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2
}

pub mod reg {
    use super::sysreg;
    pub const MIDR_EL1: u32 = sysreg(3, 0, 0, 0, 0);
    pub const MPIDR_EL1: u32 = sysreg(3, 0, 0, 0, 5);
    pub const REVIDR_EL1: u32 = sysreg(3, 0, 0, 0, 6);
    pub const ID_AA64PFR0_EL1: u32 = sysreg(3, 0, 0, 4, 0);
    pub const ID_AA64DFR0_EL1: u32 = sysreg(3, 0, 0, 5, 0);
    pub const ID_AA64ISAR0_EL1: u32 = sysreg(3, 0, 0, 6, 0);
    pub const ID_AA64ISAR1_EL1: u32 = sysreg(3, 0, 0, 6, 1);
    pub const ID_AA64MMFR0_EL1: u32 = sysreg(3, 0, 0, 7, 0);
    pub const SCTLR_EL1: u32 = sysreg(3, 0, 1, 0, 0);
    pub const ACTLR_EL1: u32 = sysreg(3, 0, 1, 0, 1);
    pub const CPACR_EL1: u32 = sysreg(3, 0, 1, 0, 2);
    pub const TTBR0_EL1: u32 = sysreg(3, 0, 2, 0, 0);
    pub const TTBR1_EL1: u32 = sysreg(3, 0, 2, 0, 1);
    pub const TCR_EL1: u32 = sysreg(3, 0, 2, 0, 2);
    pub const SPSR_EL1: u32 = sysreg(3, 0, 4, 0, 0);
    pub const ELR_EL1: u32 = sysreg(3, 0, 4, 0, 1);
    pub const SP_EL0: u32 = sysreg(3, 0, 4, 1, 0);
    pub const SPSEL: u32 = sysreg(3, 0, 4, 2, 0);
    pub const CURRENT_EL: u32 = sysreg(3, 0, 4, 2, 2);
    pub const DAIF: u32 = sysreg(3, 3, 4, 2, 1);
    pub const NZCV: u32 = sysreg(3, 3, 4, 2, 0);
    pub const FPCR: u32 = sysreg(3, 3, 4, 4, 0);
    pub const FPSR: u32 = sysreg(3, 3, 4, 4, 1);
    pub const ESR_EL1: u32 = sysreg(3, 0, 5, 2, 0);
    pub const FAR_EL1: u32 = sysreg(3, 0, 6, 0, 0);
    pub const PAR_EL1: u32 = sysreg(3, 0, 7, 4, 0);
    pub const MAIR_EL1: u32 = sysreg(3, 0, 10, 2, 0);
    pub const VBAR_EL1: u32 = sysreg(3, 0, 12, 0, 0);
    pub const CONTEXTIDR_EL1: u32 = sysreg(3, 0, 13, 0, 1);
    pub const TPIDR_EL1: u32 = sysreg(3, 0, 13, 0, 4);
    pub const TPIDR_EL0: u32 = sysreg(3, 3, 13, 0, 2);
    pub const TPIDRRO_EL0: u32 = sysreg(3, 3, 13, 0, 3);
    pub const CTR_EL0: u32 = sysreg(3, 3, 0, 0, 1);
    pub const DCZID_EL0: u32 = sysreg(3, 3, 0, 0, 7);
    pub const CLIDR_EL1: u32 = sysreg(3, 1, 0, 0, 1);
    pub const CCSIDR_EL1: u32 = sysreg(3, 1, 0, 0, 0);
    pub const CSSELR_EL1: u32 = sysreg(3, 2, 0, 0, 0);
    pub const CNTFRQ_EL0: u32 = sysreg(3, 3, 14, 0, 0);
    pub const CNTPCT_EL0: u32 = sysreg(3, 3, 14, 0, 1);
    pub const CNTVCT_EL0: u32 = sysreg(3, 3, 14, 0, 2);
    pub const CNTP_TVAL_EL0: u32 = sysreg(3, 3, 14, 2, 0);
    pub const CNTP_CTL_EL0: u32 = sysreg(3, 3, 14, 2, 1);
    pub const CNTP_CVAL_EL0: u32 = sysreg(3, 3, 14, 2, 2);
    pub const CNTV_TVAL_EL0: u32 = sysreg(3, 3, 14, 3, 0);
    pub const CNTV_CTL_EL0: u32 = sysreg(3, 3, 14, 3, 1);
    pub const CNTV_CVAL_EL0: u32 = sysreg(3, 3, 14, 3, 2);
    pub const CNTKCTL_EL1: u32 = sysreg(3, 0, 14, 1, 0);
    pub const CNTPCTSS_EL0: u32 = sysreg(3, 3, 14, 0, 5);
    pub const CNTVCTSS_EL0: u32 = sysreg(3, 3, 14, 0, 6);
    pub const MDSCR_EL1: u32 = sysreg(2, 0, 0, 2, 2);
    pub const OSLAR_EL1: u32 = sysreg(2, 0, 1, 0, 4);
    pub const OSDLR_EL1: u32 = sysreg(2, 0, 1, 3, 4);
}

/// The generic timer's counter frequency (as QEMU's virt machine).
pub const COUNTER_HZ: u64 = 62_500_000;

/// The interrupt lines the CPU drives into the interrupt controller: its
/// timers (PPIs) and whether an interrupt is signalled to it.
pub trait CpuIrq: Send + Sync {
    /// The virtual (PPI 27) or physical (PPI 30) timer's output changed.
    fn timer(&self, cpu: usize, virtual_timer: bool, level: bool);
    /// Whether the interrupt controller signals an IRQ to this CPU.
    fn irq_pending(&self, cpu: usize) -> bool;
    /// Whether the controller's CPU interface is system registers (GICv3).
    fn sysreg_interface(&self) -> bool {
        false
    }
    /// Reads one of the controller's system registers, if `reg` is one.
    fn sysreg_read(&self, _cpu: usize, _reg: u32) -> Option<u64> {
        None
    }
    /// Writes one of its system registers; false if `reg` isn't one.
    fn sysreg_write(&self, _cpu: usize, _reg: u32, _v: u64) -> bool {
        false
    }
}

#[derive(Clone, Copy, Default)]
struct Timer {
    ctl: u64,
    cval: u64,
    asserted: bool,
}

pub struct Cpu {
    pub id: usize,
    pub x: [u64; 31],
    pub pc: u64,
    pub sp_el0: u64,
    pub sp_el1: u64,
    /// PSTATE: N Z C V flags.
    pub nzcv: u32,
    /// D A I F mask bits (bits 9:6 as in SPSR).
    pub daif: u32,
    pub el: u32,
    /// SPSel: at EL1, use SP_EL1 (else SP_EL0).
    pub spsel: bool,
    pub sctlr: u64,
    pub tcr: u64,
    pub ttbr0: u64,
    pub ttbr1: u64,
    pub mair: u64,
    pub vbar: u64,
    pub elr: u64,
    pub spsr: u64,
    pub esr: u64,
    pub far: u64,
    pub par: u64,
    pub tpidr_el0: u64,
    pub tpidr_el1: u64,
    pub tpidrro_el0: u64,
    pub contextidr: u64,
    pub cpacr: u64,
    pub cntkctl: u64,
    pub mdscr: u64,
    pub csselr: u64,
    /// FP/SIMD registers V0-V31.
    pub v: [u128; 32],
    pub fpcr: u64,
    pub fpsr: u64,
    /// JIT scratch for MXCSR: the value it loads before an FP operation
    /// (round to nearest, exceptions masked, flags clear) and where it
    /// stores the flags after.
    pub(crate) mxcsr_default: u32,
    pub(crate) mxcsr_tmp: u32,
    /// The performance monitors (PMUv3, cycle counter only).
    pub(crate) pmu: crate::pmu::Pmu,
    vtimer: Timer,
    ptimer: Timer,
    /// The exclusive monitor: armed when `excl_size` isn't 0, with the
    /// physical address, size and value loaded (store-exclusive is a
    /// compare-and-swap against it). Plain fields: JIT code uses them.
    pub(crate) excl_size: u64,
    pub(crate) excl_pa: u64,
    pub(crate) excl_val: u128,
    /// The TLB flush generation this CPU has seen (see Bus::tlb_flush).
    tlb_seen: u64,
    pub tlb: Tlb,
    pub bus: Arc<Bus>,
    irq: Arc<dyn CpuIrq>,
    start: Instant,
    /// Set by other threads to make the CPU look at interrupts.
    pub kick: Arc<AtomicBool>,
    /// Counts instructions; timers are checked every few thousand.
    pub steps: u64,
    unknown_sysregs: Vec<u32>,
    /// Physical address of the page the PC is in, and its virtual page.
    fetch_page: Option<(u64, u64)>,
    /// The JIT, on hosts that have one.
    #[cfg(target_arch = "x86_64")]
    pub(crate) jit: Option<Box<crate::jit::Jit>>,
    /// Set by JIT helpers: leave the block now.
    pub(crate) jit_exit: bool,
    /// A stop (WFI, firmware call, power) raised inside a JIT block.
    pub(crate) pending_stop: Option<Stop>,
    /// The fast TLB for guest RAM, one table per exception level.
    pub ftlb: [[FastEntry; FAST_TLB]; 2],
    /// The bus's fast-TLB epoch this CPU has seen.
    pub(crate) ftlb_seen: u64,
    /// When to look at the timers next (in instructions).
    pub(crate) next_check: u64,
    /// JIT chaining: blocks that may still run before going back to the
    /// dispatcher, and the chain jump the last block left through.
    pub(crate) chain_budget: i32,
    pub(crate) exit_site: u64,
}

/// An entry of the fast TLB the JIT's generated code reads: the virtual
/// page each kind of access may use (1 when none), and what to add to the
/// virtual address to get the host address in guest RAM.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FastEntry {
    pub read: u64,
    pub write: u64,
    pub exec: u64,
    pub addend: u64,
}

pub const FAST_TLB: usize = 1024;
const NO_PAGE: FastEntry = FastEntry {
    read: 1,
    write: 1,
    exec: 1,
    addend: 0,
};

/// A synchronous exception raised by an instruction.
#[derive(Debug, Clone, Copy)]
pub struct Exception {
    pub ec: u32,
    pub iss: u32,
    pub far: Option<u64>,
    /// Return address: this instruction (faults) or the next (calls).
    pub next: bool,
}

impl Exception {
    pub(crate) fn undefined() -> Self {
        Self {
            ec: ec::UNKNOWN,
            iss: 0,
            far: None,
            next: false,
        }
    }
}

pub(crate) type Exec = Result<(), Exception>;

pub(crate) fn sext(v: u64, bits: u32) -> u64 {
    let s = 64 - bits;
    (((v << s) as i64) >> s) as u64
}

pub(crate) fn bit(i: u32, n: u32) -> u32 {
    (i >> n) & 1
}

pub(crate) fn bits(i: u32, hi: u32, lo: u32) -> u32 {
    (i >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}

pub(crate) fn ones(n: u32) -> u64 {
    if n >= 64 {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

fn ror(v: u64, r: u32, size: u32) -> u64 {
    let r = r % size;
    if r == 0 {
        return v & ones(size);
    }
    ((v >> r) | (v << (size - r))) & ones(size)
}

fn replicate(v: u64, esize: u32) -> u64 {
    let mut out = 0u64;
    let mut i = 0;
    while i < 64 {
        out |= v << i;
        i += esize;
    }
    out
}

/// DecodeBitMasks from the ARM ARM: (wmask, tmask).
pub(crate) fn decode_bit_masks(
    n: u32,
    imms: u32,
    immr: u32,
    immediate: bool,
    size: u32,
) -> Option<(u64, u64)> {
    let combined = (n << 6) | (!imms & 0x3F);
    if combined == 0 {
        return None;
    }
    let len = 31 - combined.leading_zeros();
    if len < 1 {
        return None;
    }
    let levels = (1u32 << len) - 1;
    if immediate && (imms & levels) == levels {
        return None;
    }
    let s = imms & levels;
    let r = immr & levels;
    let d = s.wrapping_sub(r) & levels;
    let esize = 1u32 << len;
    if esize > size {
        return None;
    }
    let welem = ones(s + 1);
    let telem = ones(d + 1);
    let wmask = replicate(ror(welem, r, esize), esize) & ones(size);
    let tmask = replicate(telem, esize) & ones(size);
    Some((wmask, tmask))
}

/// AddWithCarry: (result, nzcv).
fn add_with_carry(x: u64, y: u64, carry: bool, sf: bool) -> (u64, u32) {
    if sf {
        let (r1, c1) = x.overflowing_add(y);
        let (r, c2) = r1.overflowing_add(carry as u64);
        let c = c1 || c2;
        let v = ((x ^ r) & (y ^ r)) >> 63 != 0;
        let n = r >> 63;
        let z = (r == 0) as u64;
        (
            r,
            ((n as u32) << 3) | ((z as u32) << 2) | ((c as u32) << 1) | v as u32,
        )
    } else {
        let (x, y) = (x as u32, y as u32);
        let wide = x as u64 + y as u64 + carry as u64;
        let r = wide as u32;
        let c = wide >> 32 != 0;
        let v = ((x ^ r) & (y ^ r)) >> 31 != 0;
        let n = r >> 31;
        let z = (r == 0) as u32;
        (r as u64, (n << 3) | (z << 2) | ((c as u32) << 1) | v as u32)
    }
}

impl Cpu {
    pub fn new(id: usize, bus: Arc<Bus>, irq: Arc<dyn CpuIrq>, start: Instant) -> Self {
        Self {
            id,
            x: [0; 31],
            pc: 0,
            sp_el0: 0,
            sp_el1: 0,
            nzcv: 0,
            daif: 0xF << 6,
            el: 1,
            spsel: true,
            // RES1 bits of SCTLR_EL1 (MMU and caches off).
            sctlr: 0x30D0_0800,
            tcr: 0,
            ttbr0: 0,
            ttbr1: 0,
            mair: 0,
            vbar: 0,
            elr: 0,
            spsr: 0,
            esr: 0,
            far: 0,
            par: 0,
            tpidr_el0: 0,
            tpidr_el1: 0,
            tpidrro_el0: 0,
            contextidr: 0,
            cpacr: 0,
            cntkctl: 0,
            mdscr: 0,
            csselr: 0,
            v: [0; 32],
            fpcr: 0,
            fpsr: 0,
            vtimer: Timer::default(),
            ptimer: Timer::default(),
            mxcsr_default: 0x1F80,
            mxcsr_tmp: 0,
            pmu: crate::pmu::Pmu::default(),
            excl_size: 0,
            excl_pa: 0,
            excl_val: 0,
            tlb_seen: 0,
            tlb: Tlb::new(),
            bus,
            irq,
            start,
            kick: Arc::new(AtomicBool::new(false)),
            steps: 0,
            unknown_sysregs: Vec::new(),
            fetch_page: None,
            #[cfg(target_arch = "x86_64")]
            jit: crate::jit::Jit::new().map(Box::new),
            jit_exit: false,
            pending_stop: None,
            ftlb: [[NO_PAGE; FAST_TLB]; 2],
            ftlb_seen: 0,
            next_check: 0,
            chain_budget: 0,
            exit_site: 0,
        }
    }

    /// Notes a translation of guest RAM for the generated code's fast path.
    #[inline]
    pub(crate) fn fill_fast(&mut self, va: u64, pa: u64, access: Access) {
        if self.bus.ram_offset(pa & !0xFFF, 0x1000).is_none() {
            return;
        }
        let page = va & !0xFFF;
        let e = &mut self.ftlb[(self.el & 1) as usize][((va >> 12) as usize) & (FAST_TLB - 1)];
        let addend = self
            .bus
            .ram_host()
            .wrapping_add(pa & !0xFFF)
            .wrapping_sub(page);
        if e.addend != addend || (e.read != page && e.write != page && e.exec != page) {
            *e = NO_PAGE;
            e.addend = addend;
        }
        match access {
            Access::Read => e.read = page,
            Access::Write => {
                if !self.bus.is_code(pa) {
                    e.write = page;
                    e.read = page;
                }
            }
            Access::Fetch => e.exec = page,
        }
    }

    /// The fast TLB's physical address for an instruction fetch.
    #[inline]
    pub(crate) fn fast_fetch(&self, va: u64) -> Option<u64> {
        let e = &self.ftlb[(self.el & 1) as usize][((va >> 12) as usize) & (FAST_TLB - 1)];
        (e.exec == va & !0xFFF).then(|| va.wrapping_add(e.addend).wrapping_sub(self.bus.ram_host()))
    }

    pub(crate) fn flush_fast(&mut self) {
        for t in self.ftlb.iter_mut() {
            t.fill(NO_PAGE);
        }
    }

    /// Drops the fast TLB, first dropping translated code on any page it
    /// could still store to without the code check: one that became code
    /// (on another CPU) after the entry was made. Run when this CPU sees a
    /// page become code, and at IC IALLU, the guest's word that code it
    /// wrote must now be seen.
    pub(crate) fn flush_fast_checked(&mut self) {
        let host = self.bus.ram_host();
        for t in self.ftlb.iter() {
            for e in t.iter() {
                if e.write & 0xFFF == 0 {
                    let pa = e.write.wrapping_add(e.addend).wrapping_sub(host);
                    if self.bus.is_code(pa) {
                        self.bus.code_written(pa);
                    }
                }
            }
        }
        self.flush_fast();
    }

    // ---- registers ----

    /// Xn, with 31 reading as zero.
    #[inline]
    pub(crate) fn xr(&self, r: u32) -> u64 {
        if r == 31 {
            0
        } else {
            self.x[r as usize]
        }
    }

    /// Writes Xn (64 bits) or Wn (zero-extended); 31 is discarded.
    #[inline]
    pub(crate) fn set_x(&mut self, r: u32, v: u64, sf: bool) {
        if r != 31 {
            self.x[r as usize] = if sf { v } else { v as u32 as u64 };
        }
    }

    pub fn sp(&self) -> u64 {
        if self.el == 0 || !self.spsel {
            self.sp_el0
        } else {
            self.sp_el1
        }
    }

    fn set_sp(&mut self, v: u64) {
        if self.el == 0 || !self.spsel {
            self.sp_el0 = v;
        } else {
            self.sp_el1 = v;
        }
    }

    /// Xn or SP for register 31.
    #[inline]
    pub(crate) fn xsp(&self, r: u32) -> u64 {
        if r == 31 {
            self.sp()
        } else {
            self.x[r as usize]
        }
    }

    #[inline]
    pub(crate) fn set_xsp(&mut self, r: u32, v: u64, sf: bool) {
        let v = if sf { v } else { v as u32 as u64 };
        if r == 31 {
            self.set_sp(v);
        } else {
            self.x[r as usize] = v;
        }
    }

    pub(crate) fn cond(&self, c: u32) -> bool {
        let n = self.nzcv & 8 != 0;
        let z = self.nzcv & 4 != 0;
        let cf = self.nzcv & 2 != 0;
        let v = self.nzcv & 1 != 0;
        let r = match c >> 1 {
            0 => z,
            1 => cf,
            2 => n,
            3 => v,
            4 => cf && !z,
            5 => n == v,
            6 => n == v && !z,
            _ => true,
        };
        if c & 1 == 1 && c != 0xF {
            !r
        } else {
            r
        }
    }

    pub fn pstate(&self) -> u64 {
        u64::from(self.nzcv << 28)
            | u64::from(self.daif)
            | u64::from(self.el << 2)
            | u64::from(self.spsel)
    }

    fn set_pstate(&mut self, spsr: u64) {
        self.nzcv = (spsr >> 28) as u32 & 0xF;
        self.daif = spsr as u32 & (0xF << 6);
        let el = (spsr >> 2) as u32 & 3;
        // Only EL0 and EL1 exist here; AArch32 isn't supported.
        self.el = if el > 1 { 1 } else { el };
        self.spsel = spsr & 1 != 0;
        self.fetch_page = None;
    }

    // ---- exceptions ----

    /// Takes an exception to EL1: `offset` selects the vector (0 sync,
    /// 0x80 IRQ, 0x100 FIQ, 0x180 SError).
    pub fn take_exception(&mut self, offset: u64, return_pc: u64) {
        let from_lower = self.el == 0;
        let base = if from_lower {
            0x400
        } else if self.spsel {
            0x200
        } else {
            0
        };
        self.spsr = self.pstate();
        self.elr = return_pc;
        self.el = 1;
        self.spsel = true;
        self.daif = 0xF << 6;
        self.excl_size = 0;
        self.pc = self.vbar.wrapping_add(base + offset);
        self.fetch_page = None;
    }

    pub fn raise(&mut self, e: Exception) {
        if e.ec == ec::UNKNOWN {
            self.note_undefined();
        }
        let ec = match e.ec {
            ec::IABORT_SAME if self.el == 0 => ec::IABORT_LOWER,
            ec::DABORT_SAME if self.el == 0 => ec::DABORT_LOWER,
            other => other,
        };
        self.esr = (u64::from(ec) << 26) | (1 << 25) | u64::from(e.iss & 0x1FF_FFFF);
        if let Some(f) = e.far {
            self.far = f;
        }
        let ret = if e.next {
            self.pc.wrapping_add(4)
        } else {
            self.pc
        };
        self.take_exception(0, ret);
    }

    fn eret(&mut self) {
        let spsr = self.spsr;
        self.pc = self.elr;
        self.set_pstate(spsr);
        self.excl_size = 0;
    }

    // ---- timers ----

    pub fn counter(&self) -> u64 {
        (self.start.elapsed().as_nanos() as u64) / (1_000_000_000 / COUNTER_HZ)
    }

    /// Updates the timer outputs; returns the nanoseconds until the next
    /// timer fires (for WFI), if one is armed.
    pub fn update_timers(&mut self) -> Option<u64> {
        let now = self.counter();
        let mut next: Option<u64> = None;
        for virt in [true, false] {
            let t = if virt {
                &mut self.vtimer
            } else {
                &mut self.ptimer
            };
            let enabled = t.ctl & 1 != 0;
            let fired = enabled && now >= t.cval;
            if fired {
                t.ctl |= 4;
            } else {
                t.ctl &= !4;
            }
            let level = fired && t.ctl & 2 == 0;
            if level != t.asserted {
                t.asserted = level;
                self.irq.timer(self.id, virt, level);
            }
            if enabled && !fired && t.ctl & 2 == 0 {
                let ns = (t.cval - now).saturating_mul(1_000_000_000 / COUNTER_HZ);
                next = Some(next.map_or(ns, |n: u64| n.min(ns)));
            }
        }
        next
    }

    /// Registers, timers and the code around PC, for debugging hangs.
    pub fn describe(&mut self) -> String {
        let mut out = format!(
            "pc {:#x} el{} daif {:#x} nzcv {:#x} sp_el0 {:#x} sp_el1 {:#x} spsel {}\n",
            self.pc, self.el, self.daif, self.nzcv, self.sp_el0, self.sp_el1, self.spsel
        );
        for (i, r) in self.x.iter().enumerate() {
            out += &format!("x{i}={r:#x}{}", if i % 6 == 5 { "\n" } else { " " });
        }
        out += &format!(
            "\nsctlr {:#x} tcr {:#x} ttbr0 {:#x} ttbr1 {:#x} vbar {:#x} elr {:#x} spsr {:#x} esr {:#x} far {:#x}\n",
            self.sctlr, self.tcr, self.ttbr0, self.ttbr1, self.vbar, self.elr, self.spsr, self.esr, self.far
        );
        out += &format!(
            "cnt {:#x} vtimer ctl {:#x} cval {:#x} ptimer ctl {:#x} cval {:#x} pmcr {:#x} cnten {:#x}\ncode:",
            self.counter(), self.vtimer.ctl, self.vtimer.cval, self.ptimer.ctl, self.ptimer.cval,
            self.pmu.pmcr, self.pmu.cnten
        );
        let base = self.pc.wrapping_sub(32) & !3;
        for k in 0..16u64 {
            let va = base.wrapping_add(k * 4);
            match self.read(va, 4) {
                Ok(w) => {
                    out += &format!(" {}{:08x}", if va == self.pc { ">" } else { "" }, w as u32)
                }
                Err(_) => out += " ????????",
            }
        }
        out
    }

    pub fn irq_signalled(&self) -> bool {
        self.irq.irq_pending(self.id)
    }

    // ---- memory ----

    pub(crate) fn translate_pub(&mut self, va: u64, access: Access) -> Result<u64, Exception> {
        self.translate(va, access)
    }

    pub(crate) fn check_tlb_pub(&mut self) {
        self.check_tlb();
    }

    /// Executes one instruction at PC, handling its exception or stop as
    /// `run` does: `Err(Some(stop))` to stop, `Err(None)` after an
    /// exception was taken.
    pub(crate) fn exec_one(&mut self, insn: u32) -> Result<(), Option<Stop>> {
        match self.exec(insn) {
            Ok(()) => Ok(()),
            Err(e) if e.ec == 0xFFFF => {
                self.pc = self.pc.wrapping_add(4);
                Err(Some(if e.iss == u32::MAX {
                    Stop::Reset
                } else {
                    Stop::PowerOff(e.iss)
                }))
            }
            Err(e) if e.ec == 0xFFFE => {
                self.pc = self.pc.wrapping_add(4);
                Err(Some(Stop::Wfi))
            }
            Err(e) if e.ec == 0xFFFD => Err(Some(Stop::FirmwareCall)),
            Err(e) => {
                self.raise(e);
                Err(None)
            }
        }
    }

    fn translate(&mut self, va: u64, access: Access) -> Result<u64, Exception> {
        let el0 = self.el == 0;
        match crate::mmu::translate(self, va, access, el0) {
            Ok(pa) => Ok(pa),
            Err(f) => Err(self.abort(va, access, f)),
        }
    }

    fn abort(&self, va: u64, access: Access, f: Fault) -> Exception {
        let fsc = f.status();
        match access {
            Access::Fetch => Exception {
                ec: ec::IABORT_SAME,
                iss: fsc,
                far: Some(va),
                next: false,
            },
            Access::Read | Access::Write => Exception {
                ec: ec::DABORT_SAME,
                iss: fsc | if access == Access::Write { 1 << 6 } else { 0 },
                far: Some(va),
                next: false,
            },
        }
    }

    /// Reads `size` bytes (1, 2, 4, 8) at virtual address `va`.
    pub fn read(&mut self, va: u64, size: usize) -> Result<u64, Exception> {
        if (va & 0xFFF) as usize + size > 0x1000 {
            // Crosses a page: byte by byte.
            let mut v = 0u64;
            for i in 0..size {
                v |= self.read(va.wrapping_add(i as u64), 1)? << (8 * i);
            }
            return Ok(v);
        }
        let pa = self.translate(va, Access::Read)?;
        self.fill_fast(va, pa, Access::Read);
        Ok(self.bus.read(pa, size))
    }

    pub fn write(&mut self, va: u64, size: usize, v: u64) -> Result<(), Exception> {
        if (va & 0xFFF) as usize + size > 0x1000 {
            // Check both pages first so a fault doesn't half-write.
            self.translate(va, Access::Write)?;
            self.translate(va.wrapping_add(size as u64 - 1), Access::Write)?;
            for i in 0..size {
                self.write(va.wrapping_add(i as u64), 1, v >> (8 * i))?;
            }
            return Ok(());
        }
        let pa = self.translate(va, Access::Write)?;
        self.fill_fast(va, pa, Access::Write);
        match self.bus.write(pa, size, v) {
            Some(stop) => Err(Exception {
                ec: 0xFFFF,
                iss: match stop {
                    Stop::PowerOff(c) => c,
                    _ => u32::MAX,
                },
                far: None,
                next: true,
            }),
            None => Ok(()),
        }
    }

    fn fetch(&mut self) -> Result<u32, Exception> {
        let page = self.pc & !0xFFF;
        let pa_page = match self.fetch_page {
            Some((va, pa)) if va == page => pa,
            _ => {
                if self.pc & 3 != 0 {
                    return Err(Exception {
                        ec: ec::PC_ALIGN,
                        iss: 0,
                        far: Some(self.pc),
                        next: false,
                    });
                }
                let pa = self.translate(page, Access::Fetch)?;
                self.fetch_page = Some((page, pa));
                pa
            }
        };
        Ok(self.bus.fetch(pa_page | (self.pc & 0xFFF)))
    }

    pub fn flush_tlb(&mut self) {
        self.tlb.flush();
        self.fetch_page = None;
        self.flush_fast();
    }

    /// Catches up with TLB flushes other CPUs broadcast.
    #[inline]
    fn check_tlb(&mut self) {
        let g = self.bus.tlb_generation();
        if g != self.tlb_seen {
            self.tlb_seen = g;
            self.flush_tlb();
        }
    }

    // ---- running ----

    /// Runs up to `n` instructions; stops early for WFI, firmware calls and
    /// power events.
    pub fn run(&mut self, n: u64) -> Option<Stop> {
        #[cfg(target_arch = "x86_64")]
        if self.jit.is_some() {
            return self.run_jit(n);
        }
        for _ in 0..n {
            self.steps += 1;
            if self.steps & 0x3FF == 0 {
                self.update_timers();
            }
            if self.bus.smp {
                self.check_tlb();
            }
            if self.daif & (1 << 7) == 0
                && (self.kick.swap(false, Ordering::Relaxed) || self.steps & 0x3F == 0)
                && self.irq_signalled()
            {
                self.take_exception(0x80, self.pc);
            }
            let insn = match self.fetch() {
                Ok(i) => i,
                Err(e) => {
                    self.raise(e);
                    continue;
                }
            };
            match self.exec(insn) {
                Ok(()) => {}
                Err(e) if e.ec == 0xFFFF => {
                    self.pc = self.pc.wrapping_add(4);
                    return Some(if e.iss == u32::MAX {
                        Stop::Reset
                    } else {
                        Stop::PowerOff(e.iss)
                    });
                }
                Err(e) if e.ec == 0xFFFE => {
                    self.pc = self.pc.wrapping_add(4);
                    return Some(Stop::Wfi);
                }
                Err(e) if e.ec == 0xFFFD => return Some(Stop::FirmwareCall),
                Err(e) => self.raise(e),
            }
        }
        None
    }

    /// Executes one instruction at PC.
    fn exec(&mut self, i: u32) -> Exec {
        let op0 = bits(i, 28, 25);
        match op0 {
            0b1000 | 0b1001 => self.dp_imm(i)?,
            0b1010 | 0b1011 => return self.branch_sys(i),
            0b0100 | 0b0110 | 0b1100 | 0b1110 => self.load_store(i)?,
            0b0101 | 0b1101 => self.dp_reg(i)?,
            0b0111 | 0b1111 => {
                self.check_fp()?;
                self.simd_dp(i)?;
            }
            _ => return Err(Exception::undefined()),
        }
        self.pc = self.pc.wrapping_add(4);
        Ok(())
    }

    // ---- data processing, immediate ----

    fn dp_imm(&mut self, i: u32) -> Exec {
        let sf = bit(i, 31) == 1;
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let size = if sf { 64 } else { 32 };
        match bits(i, 25, 23) {
            0b000 | 0b001 => {
                let imm = sext(u64::from((bits(i, 23, 5) << 2) | bits(i, 30, 29)), 21);
                let v = if sf {
                    (self.pc & !0xFFF).wrapping_add(imm << 12)
                } else {
                    self.pc.wrapping_add(imm)
                };
                self.set_x(rd, v, true);
            }
            0b010 => {
                let mut imm = u64::from(bits(i, 21, 10));
                if bit(i, 22) == 1 {
                    imm <<= 12;
                }
                let sub = bit(i, 30) == 1;
                let s = bit(i, 29) == 1;
                let x = self.xsp(rn);
                let (r, f) = if sub {
                    add_with_carry(x, !imm, true, sf)
                } else {
                    add_with_carry(x, imm, false, sf)
                };
                if s {
                    self.nzcv = f;
                    self.set_x(rd, r, sf);
                } else {
                    self.set_xsp(rd, r, sf);
                }
            }
            0b100 => {
                let (wmask, _) =
                    decode_bit_masks(bit(i, 22), bits(i, 15, 10), bits(i, 21, 16), true, size)
                        .ok_or_else(Exception::undefined)?;
                if !sf && bit(i, 22) == 1 {
                    return Err(Exception::undefined());
                }
                let x = self.xr(rn);
                let r = match bits(i, 30, 29) {
                    0 | 3 => x & wmask,
                    1 => x | wmask,
                    _ => x ^ wmask,
                } & ones(size);
                if bits(i, 30, 29) == 3 {
                    self.nzcv = flags_nz(r, sf);
                    self.set_x(rd, r, sf);
                } else {
                    self.set_xsp(rd, r, sf);
                }
            }
            0b101 => {
                let hw = bits(i, 22, 21);
                if !sf && hw > 1 {
                    return Err(Exception::undefined());
                }
                let imm = u64::from(bits(i, 20, 5)) << (16 * hw);
                let r = match bits(i, 30, 29) {
                    0 => !imm,
                    2 => imm,
                    3 => (self.xr(rd) & !(0xFFFFu64 << (16 * hw))) | imm,
                    _ => return Err(Exception::undefined()),
                };
                self.set_x(rd, r, sf);
            }
            0b110 => {
                let n = bit(i, 22);
                if (sf as u32) != n {
                    return Err(Exception::undefined());
                }
                let immr = bits(i, 21, 16);
                let imms = bits(i, 15, 10);
                if !sf && (immr | imms) > 31 {
                    return Err(Exception::undefined());
                }
                let (wmask, tmask) = decode_bit_masks(n, imms, immr, false, size)
                    .ok_or_else(Exception::undefined)?;
                let src = self.xr(rn) & ones(size);
                let rot = ror(src, immr, size);
                let r = match bits(i, 30, 29) {
                    0 => {
                        let bot = rot & wmask;
                        let top = if (src >> imms) & 1 == 1 {
                            ones(size)
                        } else {
                            0
                        };
                        (top & !tmask) | (bot & tmask)
                    }
                    1 => {
                        let dst = self.xr(rd);
                        let bot = (dst & !wmask) | (rot & wmask);
                        (dst & !tmask) | (bot & tmask)
                    }
                    2 => rot & wmask & tmask,
                    _ => return Err(Exception::undefined()),
                } & ones(size);
                self.set_x(rd, r, sf);
            }
            0b111 => {
                let rm = bits(i, 20, 16);
                let lsb = bits(i, 15, 10);
                if bits(i, 30, 29) != 0
                    || bit(i, 21) != 0
                    || (sf as u32) != bit(i, 22)
                    || (!sf && lsb > 31)
                {
                    return Err(Exception::undefined());
                }
                let hi = self.xr(rn) & ones(size);
                let lo = self.xr(rm) & ones(size);
                let r = if lsb == 0 {
                    lo
                } else {
                    ((lo >> lsb) | (hi << (size - lsb))) & ones(size)
                };
                self.set_x(rd, r, sf);
            }
            _ => return Err(Exception::undefined()),
        }
        Ok(())
    }

    // ---- branches, exceptions, system ----

    fn branch_sys(&mut self, i: u32) -> Exec {
        let next = self.pc.wrapping_add(4);
        if i & 0x7C00_0000 == 0x1400_0000 {
            // B / BL
            let off = sext(u64::from(bits(i, 25, 0)) << 2, 28);
            if bit(i, 31) == 1 {
                self.x[30] = next;
            }
            self.pc = self.pc.wrapping_add(off);
            return Ok(());
        }
        if i & 0x7E00_0000 == 0x3400_0000 {
            // CBZ / CBNZ
            let sf = bit(i, 31) == 1;
            let v = self.xr(bits(i, 4, 0)) & if sf { u64::MAX } else { 0xFFFF_FFFF };
            let take = (v == 0) == (bit(i, 24) == 0);
            self.pc = if take {
                self.pc
                    .wrapping_add(sext(u64::from(bits(i, 23, 5)) << 2, 21))
            } else {
                next
            };
            return Ok(());
        }
        if i & 0x7E00_0000 == 0x3600_0000 {
            // TBZ / TBNZ
            let b = (bit(i, 31) << 5) | bits(i, 23, 19);
            let set = (self.xr(bits(i, 4, 0)) >> b) & 1 == 1;
            let take = set == (bit(i, 24) == 1);
            self.pc = if take {
                self.pc
                    .wrapping_add(sext(u64::from(bits(i, 18, 5)) << 2, 16))
            } else {
                next
            };
            return Ok(());
        }
        if i & 0xFF00_0010 == 0x5400_0000 {
            // B.cond
            self.pc = if self.cond(bits(i, 3, 0)) {
                self.pc
                    .wrapping_add(sext(u64::from(bits(i, 23, 5)) << 2, 21))
            } else {
                next
            };
            return Ok(());
        }
        if i & 0xFF00_0000 == 0xD400_0000 {
            return self.exception_gen(i);
        }
        if i & 0xFFC0_0000 == 0xD500_0000 {
            self.system(i)?;
            self.pc = self.pc.wrapping_add(4);
            return Ok(());
        }
        if i & 0xFE00_0000 == 0xD600_0000 {
            let opc = bits(i, 24, 21);
            let rn = bits(i, 9, 5);
            // op2 must be 11111, op3/op4 zero (no pointer authentication).
            if bits(i, 20, 16) != 0x1F || bits(i, 15, 10) != 0 || bits(i, 4, 0) != 0 {
                return Err(Exception::undefined());
            }
            match opc {
                0 | 2 => self.pc = self.xr(rn),
                1 => {
                    let target = self.xr(rn);
                    self.x[30] = next;
                    self.pc = target;
                }
                4 if rn == 31 && self.el == 1 => self.eret(),
                _ => return Err(Exception::undefined()),
            }
            return Ok(());
        }
        Err(Exception::undefined())
    }

    fn exception_gen(&mut self, i: u32) -> Exec {
        let imm = bits(i, 20, 5);
        match (bits(i, 23, 21), bits(i, 4, 0)) {
            (0, 1) => Err(Exception {
                ec: ec::SVC,
                iss: imm,
                far: None,
                next: true,
            }),
            (0, 2) | (0, 3) if self.el == 1 => {
                // HVC/SMC: firmware (PSCI) runs in the machine; the PC
                // moves on after it answers.
                self.pc = self.pc.wrapping_add(4);
                Err(Exception {
                    ec: 0xFFFD,
                    iss: imm,
                    far: None,
                    next: false,
                })
            }
            (1, 0) => {
                if imm == 0xF003 && self.el == 0 {
                    self.log_fastfail();
                }
                Err(Exception {
                    ec: ec::BRK,
                    iss: imm,
                    far: None,
                    next: false,
                })
            }
            _ => Err(Exception::undefined()),
        }
    }

    /// Windows' `__fastfail` (BRK #0xF003) in a program: logs the reason,
    /// the PC and the frame-pointer chain (with each caller's instructions
    /// just before the return address, to find the function in a DLL), so
    /// a crash inside a guest program can be traced to its caller.
    #[cold]
    fn log_fastfail(&mut self) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static LOGGED: AtomicU32 = AtomicU32::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) >= 16 {
            return;
        }
        let mut line = format!(
            "[innkeep] guest fastfail {:#x}: pc {:#x} lr {:#x} sp {:#x} x1 {:#x} x2 {:#x}",
            self.x[0], self.pc, self.x[30], self.sp_el0, self.x[1], self.x[2]
        );
        let code = |cpu: &mut Self, at: u64| -> String {
            (0..6u64)
                .map(|k| {
                    let a = at.wrapping_sub(20).wrapping_add(k * 4);
                    cpu.read(a, 4)
                        .map_or("????????".into(), |v| format!("{:08x}", v))
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        line += &format!("\n  at pc: {}", code(self, self.pc + 4));
        let mut fp = self.x[29];
        for _ in 0..24 {
            if fp == 0 || fp & 7 != 0 {
                break;
            }
            let (Ok(next), Ok(ret)) = (self.read(fp, 8), self.read(fp + 8, 8)) else {
                break;
            };
            line += &format!("\n  frame {fp:#x}: ret {ret:#x}  {}", code(self, ret));
            // A call that never returns (the next instruction is BRK
            // #0xF000) is a throw: dump the stack just above its frame,
            // where the thrown object (an HRESULT and the like) lives.
            if self.read(ret, 4).ok() == Some(0xD43E_0000) {
                for row in 0..16u64 {
                    let a = fp + 16 + row * 32;
                    let w: Vec<String> = (0..4u64)
                        .map(|k| {
                            self.read(a + k * 8, 8)
                                .map_or("????????????????".into(), |v| format!("{v:016x}"))
                        })
                        .collect();
                    line += &format!("\n    {a:#x}: {}", w.join(" "));
                }
            }
            if next <= fp {
                break;
            }
            fp = next;
        }
        eprintln!("{line}");
    }

    fn system(&mut self, i: u32) -> Exec {
        let l = bit(i, 21);
        let op0 = bits(i, 20, 19);
        let op1 = bits(i, 18, 16);
        let crn = bits(i, 15, 12);
        let crm = bits(i, 11, 8);
        let op2 = bits(i, 7, 5);
        let rt = bits(i, 4, 0);
        if op0 == 0 && l == 0 {
            match crn {
                // Hints: NOP, YIELD, WFE, WFI, SEV, SEVL, and the
                // pointer-authentication / BTI hints, which are NOPs here.
                2 if rt == 31 => {
                    let hint = (crm << 3) | op2;
                    if hint == 3 && !self.irq_signalled() {
                        // WFI: sleep; the PC moves on when it wakes.
                        return Err(Exception {
                            ec: 0xFFFE,
                            iss: 0,
                            far: None,
                            next: false,
                        });
                    }
                    return Ok(());
                }
                3 if rt == 31 => {
                    match op2 {
                        2 => self.excl_size = 0, // CLREX
                        4 | 5 if self.bus.smp => {
                            std::sync::atomic::fence(Ordering::SeqCst); // DSB, DMB
                        }
                        _ => {} // ISB, SB
                    }
                    if op2 == 4 {
                        self.check_tlb();
                    }
                    return Ok(());
                }
                4 => {
                    // MSR (immediate) to PSTATE fields.
                    match (op1, op2) {
                        (3, 6) => self.daif |= crm << 6,    // DAIFSet
                        (3, 7) => self.daif &= !(crm << 6), // DAIFClr
                        (0, 5) if self.el == 1 => self.spsel = crm & 1 == 1,
                        (0, 3) | (0, 4) | (3, 1) | (3, 2) => {} // UAO, PAN, SSBS, DIT: absent features ignored
                        _ => return Err(Exception::undefined()),
                    }
                    self.kick.store(true, Ordering::Relaxed);
                    return Ok(());
                }
                _ => return Err(Exception::undefined()),
            }
        }
        if op0 == 1 {
            return self.sys_op(op1, crn, crm, op2, rt, l == 1);
        }
        if op0 == 0 {
            return Err(Exception::undefined());
        }
        let r = sysreg(op0, op1, crn, crm, op2);
        if self.el == 0 && !self.el0_sysreg_ok(r) && !self.pmu.el0_allowed(r, l == 0) {
            return Err(Exception::undefined());
        }
        if l == 1 {
            let v = self.mrs(r);
            self.set_x(rt, v, true);
        } else {
            let v = self.xr(rt);
            self.msr(r, v);
        }
        Ok(())
    }

    fn el0_sysreg_ok(&self, r: u32) -> bool {
        matches!(
            r,
            reg::NZCV
                | reg::DAIF
                | reg::TPIDR_EL0
                | reg::TPIDRRO_EL0
                | reg::CTR_EL0
                | reg::DCZID_EL0
                | reg::FPCR
                | reg::FPSR
        ) || (matches!(r, reg::CNTVCT_EL0 | reg::CNTFRQ_EL0 | reg::CNTVCTSS_EL0)
            && self.cntkctl & 2 != 0)
            || (matches!(r, reg::CNTPCT_EL0 | reg::CNTPCTSS_EL0) && self.cntkctl & 1 != 0)
            || ((r >> 14) == 3 && ((r >> 11) & 7) == 0 && ((r >> 7) & 0xF) == 0)
        // ID registers (trapped and emulated by Linux; RAZ is fine)
    }

    /// DC, IC, AT, TLBI.
    fn sys_op(&mut self, op1: u32, crn: u32, crm: u32, op2: u32, rt: u32, l: bool) -> Exec {
        if l {
            return Err(Exception::undefined());
        }
        match crn {
            7 => match (op1, crm, op2) {
                (3, 4, 1) => {
                    // DC ZVA: zero 64 bytes.
                    let va = self.xr(rt) & !63;
                    for k in 0..8 {
                        self.write(va + k * 8, 8, 0)?;
                    }
                }
                (0, 8, op) if op < 4 => {
                    // AT S1E1R/W, S1E0R/W.
                    let va = self.xr(rt);
                    let access = if op & 1 == 1 {
                        Access::Write
                    } else {
                        Access::Read
                    };
                    let el0 = op >= 2;
                    self.par = match crate::mmu::translate(self, va, access, el0) {
                        Ok(pa) => (pa & 0x0000_FFFF_FFFF_F000) | (0xFF << 56),
                        Err(f) => 1 | (u64::from(f.status()) << 1),
                    };
                }
                (0, 1, 0) | (0, 5, 0) => {
                    // IC IALLUIS, IC IALLU: every CPU checks its fast TLB
                    // for stores that may have skipped the code check (the
                    // epoch makes the others do it at their next block).
                    crate::CODE_INVAL[2].fetch_add(1, Ordering::Relaxed);
                    self.flush_fast_checked();
                    self.bus.bump_ftlb_epoch();
                    self.bus.invalidate_code();
                }
                (3, 5, 1) => {
                    // IC IVAU. Stores to code pages already drop their
                    // translated code (and DMA too); the one kind that can
                    // skip that check goes through a fast-TLB write entry
                    // made before the page held code, so the page's code
                    // only has to go if this CPU has one. (Linux and
                    // Windows issue one per cache line, so dropping the
                    // page every time recompiled it 64 times over.)
                    let va = self.xr(rt);
                    if let Ok(pa) = self.translate(va, Access::Read) {
                        crate::CODE_INVAL[1].fetch_add(1, Ordering::Relaxed);
                        let slot = ((va >> 12) as usize) & (FAST_TLB - 1);
                        let page = va & !0xFFF;
                        let stale = self.ftlb.iter().any(|t| t[slot].write == page);
                        if self.bus.strict_ic() {
                            self.bus.invalidate_page(pa);
                        } else if stale && self.bus.is_code(pa) {
                            self.bus.code_written(pa);
                            for t in self.ftlb.iter_mut() {
                                if t[slot].write == page {
                                    t[slot].write = 1;
                                }
                            }
                        }
                    }
                }
                _ => {} // data-cache maintenance: nothing to do
            },
            8 => {
                // TLBI: every variant flushes everything, on every CPU.
                self.bus.tlb_flush();
                self.check_tlb();
            }
            _ => {}
        }
        Ok(())
    }

    fn timer_mrs(&mut self, virt: bool, which: u32) -> u64 {
        self.update_timers();
        let now = self.counter();
        let t = if virt { &self.vtimer } else { &self.ptimer };
        match which {
            0 => t.cval.wrapping_sub(now) as u32 as u64,
            1 => t.ctl,
            _ => t.cval,
        }
    }

    fn timer_msr(&mut self, virt: bool, which: u32, v: u64) {
        let now = self.counter();
        {
            let t = if virt {
                &mut self.vtimer
            } else {
                &mut self.ptimer
            };
            match which {
                0 => t.cval = now.wrapping_add(sext(v & 0xFFFF_FFFF, 32)),
                1 => t.ctl = (t.ctl & 4) | (v & 3),
                _ => t.cval = v,
            }
        }
        self.update_timers();
    }

    pub fn mrs(&mut self, r: u32) -> u64 {
        match r {
            reg::MIDR_EL1 => ID_VALUES.midr_el1, // Cortex-A72-like
            reg::MPIDR_EL1 => 0x8000_0000 | self.id as u64,
            reg::REVIDR_EL1 => 0,
            // EL0/EL1 AArch64, FP and AdvSIMD, and with a GICv3 its system
            // register interface.
            reg::ID_AA64PFR0_EL1 => 0x0000_0011 | u64::from(self.irq.sysreg_interface()) << 24,
            // ARMv8.1 atomics (LSE), CRC32 and RDM (SQRDMLAH/SQRDMLSH).
            reg::ID_AA64ISAR0_EL1 => ID_VALUES.id_aa64isar0_el1,
            // LDAPR (RCPC).
            reg::ID_AA64ISAR1_EL1 => ID_VALUES.id_aa64isar1_el1,
            reg::FPCR => self.fpcr,
            reg::FPSR => self.fpsr,
            // ARMv8 debug, PMUv3.
            reg::ID_AA64DFR0_EL1 => 0x106,
            reg::ID_AA64MMFR0_EL1 => ID_VALUES.id_aa64mmfr0_el1, // 4K pages, 16-bit ASIDs, 36-bit PA
            // 64-byte lines; no data-cache cleaning needed, but the
            // instruction cache must be invalidated after writing code
            // (it tells the JIT which code changed).
            reg::CTR_EL0 => ID_VALUES.ctr_el0,
            reg::DCZID_EL0 => ID_VALUES.dczid_el0, // DC ZVA zeroes 64 bytes
            reg::CLIDR_EL1 => 0x0A20_0023,
            reg::CCSIDR_EL1 => 0x700F_E01A,
            reg::CSSELR_EL1 => self.csselr,
            reg::SCTLR_EL1 => self.sctlr,
            reg::CPACR_EL1 => self.cpacr,
            reg::TTBR0_EL1 => self.ttbr0,
            reg::TTBR1_EL1 => self.ttbr1,
            reg::TCR_EL1 => self.tcr,
            reg::SPSR_EL1 => self.spsr,
            reg::ELR_EL1 => self.elr,
            reg::SP_EL0 => self.sp_el0,
            reg::SPSEL => self.spsel as u64,
            reg::CURRENT_EL => u64::from(self.el << 2),
            reg::DAIF => u64::from(self.daif),
            reg::NZCV => u64::from(self.nzcv << 28),
            reg::ESR_EL1 => self.esr,
            reg::FAR_EL1 => self.far,
            reg::PAR_EL1 => self.par,
            reg::MAIR_EL1 => self.mair,
            reg::VBAR_EL1 => self.vbar,
            reg::CONTEXTIDR_EL1 => self.contextidr,
            reg::TPIDR_EL1 => self.tpidr_el1,
            reg::TPIDR_EL0 => self.tpidr_el0,
            reg::TPIDRRO_EL0 => self.tpidrro_el0,
            reg::CNTKCTL_EL1 => self.cntkctl,
            reg::MDSCR_EL1 => self.mdscr,
            reg::CNTFRQ_EL0 => COUNTER_HZ,
            reg::CNTPCT_EL0 | reg::CNTVCT_EL0 | reg::CNTPCTSS_EL0 | reg::CNTVCTSS_EL0 => {
                self.counter()
            }
            reg::CNTV_TVAL_EL0 => self.timer_mrs(true, 0),
            reg::CNTV_CTL_EL0 => self.timer_mrs(true, 1),
            reg::CNTV_CVAL_EL0 => self.timer_mrs(true, 2),
            reg::CNTP_TVAL_EL0 => self.timer_mrs(false, 0),
            reg::CNTP_CTL_EL0 => self.timer_mrs(false, 1),
            reg::CNTP_CVAL_EL0 => self.timer_mrs(false, 2),
            _ => {
                // The performance monitors and the interrupt controller's
                // registers (GICv3).
                if let Some(v) = self.pmu.read(r) {
                    return v;
                }
                if let Some(v) = self.irq.sysreg_read(self.id, r) {
                    return v;
                }
                // Other ID registers read as zero (feature absent); other
                // registers too, noted once.
                let id_space = (r >> 14) == 3 && ((r >> 11) & 7) == 0 && ((r >> 7) & 0xF) == 0;
                if !id_space {
                    self.note_unknown(r);
                }
                0
            }
        }
    }

    pub fn msr(&mut self, r: u32, v: u64) {
        match r {
            reg::SCTLR_EL1 => {
                self.sctlr = v;
                self.flush_tlb();
            }
            reg::CPACR_EL1 => self.cpacr = v,
            reg::TTBR0_EL1 => {
                self.ttbr0 = v;
                self.flush_tlb();
            }
            reg::TTBR1_EL1 => {
                self.ttbr1 = v;
                self.flush_tlb();
            }
            reg::TCR_EL1 => {
                self.tcr = v;
                self.flush_tlb();
            }
            reg::SPSR_EL1 => self.spsr = v,
            reg::ELR_EL1 => self.elr = v,
            reg::SP_EL0 => self.sp_el0 = v,
            reg::SPSEL => self.spsel = v & 1 == 1,
            reg::DAIF => {
                self.daif = v as u32 & (0xF << 6);
                self.kick.store(true, Ordering::Relaxed);
            }
            reg::NZCV => self.nzcv = (v >> 28) as u32 & 0xF,
            reg::ESR_EL1 => self.esr = v,
            reg::FAR_EL1 => self.far = v,
            reg::PAR_EL1 => self.par = v,
            reg::MAIR_EL1 => self.mair = v,
            reg::VBAR_EL1 => self.vbar = v,
            reg::CONTEXTIDR_EL1 => self.contextidr = v,
            reg::TPIDR_EL1 => self.tpidr_el1 = v,
            reg::TPIDR_EL0 => self.tpidr_el0 = v,
            reg::TPIDRRO_EL0 => self.tpidrro_el0 = v,
            reg::CNTKCTL_EL1 => self.cntkctl = v,
            reg::FPCR => self.fpcr = v & 0x07FF_9F00,
            reg::FPSR => self.fpsr = v & 0xF800_009F,
            reg::MDSCR_EL1 => self.mdscr = v,
            reg::CSSELR_EL1 => self.csselr = v,
            reg::CNTV_TVAL_EL0 => self.timer_msr(true, 0, v),
            reg::CNTV_CTL_EL0 => self.timer_msr(true, 1, v),
            reg::CNTV_CVAL_EL0 => self.timer_msr(true, 2, v),
            reg::CNTP_TVAL_EL0 => self.timer_msr(false, 0, v),
            reg::CNTP_CTL_EL0 => self.timer_msr(false, 1, v),
            reg::CNTP_CVAL_EL0 => self.timer_msr(false, 2, v),
            reg::OSLAR_EL1 | reg::OSDLR_EL1 | reg::ACTLR_EL1 => {}
            _ => {
                if !self.pmu.write(r, v) && !self.irq.sysreg_write(self.id, r, v) {
                    self.note_unknown(r);
                }
            }
        }
    }

    /// With INNKEEP_DEBUG_ARM set, reports instructions that raise an
    /// undefined-instruction exception (the first 200): usually a feature
    /// we don't emulate yet.
    fn note_undefined(&mut self) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static SEEN: std::sync::Mutex<Option<std::collections::HashSet<(u32, u32)>>> =
            std::sync::Mutex::new(None);
        if !*ON.get_or_init(|| std::env::var_os("INNKEEP_DEBUG_ARM").is_some()) {
            return;
        }
        let insn = self.fetch().ok();
        // Each distinct instruction once (per exception level), so a common
        // one doesn't hide the rest.
        {
            let mut seen = SEEN.lock().unwrap();
            let seen = seen.get_or_insert_with(Default::default);
            if seen.len() >= 2000 || !seen.insert((self.el, insn.unwrap_or(0))) {
                return;
            }
        }
        eprintln!(
            "[innkeep] arm64: undefined instruction at EL{} pc {:#x}: {}",
            self.el,
            self.pc,
            insn.map_or("(unreadable)".to_string(), |i| format!("{i:#010x}"))
        );
    }

    fn note_unknown(&mut self, r: u32) {
        if !self.unknown_sysregs.contains(&r) && self.unknown_sysregs.len() < 64 {
            self.unknown_sysregs.push(r);
            if std::env::var_os("INNKEEP_DEBUG_ARM").is_some() {
                eprintln!(
                    "[innkeep] arm64: unknown system register S{}_{}_C{}_C{}_{} (read as zero, writes ignored)",
                    r >> 14,
                    (r >> 11) & 7,
                    (r >> 7) & 0xF,
                    (r >> 3) & 0xF,
                    r & 7
                );
            }
        }
    }

    /// CPACR_EL1.FPEN: FP/SIMD may trap to EL1.
    pub(crate) fn check_fp(&self) -> Exec {
        let fpen = (self.cpacr >> 20) & 3;
        let trapped = match fpen {
            3 => false,
            1 => self.el == 0,
            _ => true,
        };
        if trapped {
            return Err(Exception {
                ec: ec::FP,
                iss: 0x1E0_0000,
                far: None,
                next: false,
            });
        }
        Ok(())
    }

    // ---- loads and stores ----

    fn load_store(&mut self, i: u32) -> Exec {
        if bit(i, 26) == 1 {
            self.check_fp()?;
            return self.simd_load_store(i);
        }
        let rt = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        if bits(i, 29, 24) == 0b001000 {
            return self.load_store_exclusive(i);
        }
        if bits(i, 29, 27) == 0b011 && bits(i, 25, 24) == 0 {
            // Load literal.
            let addr = self
                .pc
                .wrapping_add(sext(u64::from(bits(i, 23, 5)) << 2, 21));
            match bits(i, 31, 30) {
                0 => {
                    let val = self.read(addr, 4)?;
                    self.set_x(rt, val, true);
                }
                1 => {
                    let val = self.read(addr, 8)?;
                    self.set_x(rt, val, true);
                }
                2 => {
                    let val = sext(self.read(addr, 4)?, 32);
                    self.set_x(rt, val, true);
                }
                _ => {} // PRFM
            }
            return Ok(());
        }
        if bits(i, 29, 27) == 0b101 {
            return self.load_store_pair(i);
        }
        if bits(i, 29, 27) == 0b111 {
            let size = bits(i, 31, 30);
            let opc = bits(i, 23, 22);
            let (addr, writeback) = if bit(i, 24) == 1 {
                let off = u64::from(bits(i, 21, 10)) << size;
                (self.xsp(rn).wrapping_add(off), None)
            } else if bit(i, 21) == 0 {
                let imm = sext(u64::from(bits(i, 20, 12)), 9);
                let base = self.xsp(rn);
                match bits(i, 11, 10) {
                    0 | 2 => (base.wrapping_add(imm), None), // LDUR / LDTR
                    1 => (base, Some(base.wrapping_add(imm))),
                    _ => (base.wrapping_add(imm), Some(base.wrapping_add(imm))),
                }
            } else if bits(i, 11, 10) == 2 {
                let rm = bits(i, 20, 16);
                let option = bits(i, 15, 13);
                let shift = if bit(i, 12) == 1 { size } else { 0 };
                if option & 2 == 0 {
                    return Err(Exception::undefined());
                }
                let off = extend(self.xr(rm), option, shift);
                (self.xsp(rn).wrapping_add(off), None)
            } else if bits(i, 11, 10) == 0 && bit(i, 26) == 0 {
                return self.atomic_op(i);
            } else {
                return Err(Exception::undefined());
            };
            // LDTR/STTR at EL1 access as EL0.
            let unpriv = bit(i, 24) == 0 && bit(i, 21) == 0 && bits(i, 11, 10) == 2 && self.el == 1;
            let saved_el = self.el;
            if unpriv {
                self.el = 0;
            }
            let bytes = 1usize << size;
            let r = (|| -> Exec {
                match opc {
                    0 => {
                        let val = self.xr(rt);
                        self.write(addr, bytes, val)?;
                    }
                    1 => {
                        let val = self.read(addr, bytes)?;
                        self.set_x(rt, val, true);
                    }
                    2 if size == 3 => {} // PRFM / PRFUM
                    2 => {
                        let val = sext(self.read(addr, bytes)?, 8 * bytes as u32);
                        self.set_x(rt, val, true);
                    }
                    _ if size < 2 => {
                        let val = sext(self.read(addr, bytes)?, 8 * bytes as u32);
                        self.set_x(rt, val, false);
                    }
                    _ => return Err(Exception::undefined()),
                }
                Ok(())
            })();
            self.el = saved_el;
            r?;
            if let Some(wb) = writeback {
                self.set_xsp(rn, wb, true);
            }
            return Ok(());
        }
        Err(Exception::undefined())
    }

    fn load_store_pair(&mut self, i: u32) -> Exec {
        let opc = bits(i, 31, 30);
        let l = bit(i, 22) == 1;
        let rt = bits(i, 4, 0);
        let rt2 = bits(i, 14, 10);
        let rn = bits(i, 9, 5);
        let (bytes, signed) = match (opc, l) {
            (0, _) => (4usize, false),
            (1, true) => (4, true),
            (2, _) => (8, false),
            _ => return Err(Exception::undefined()),
        };
        let off = sext(u64::from(bits(i, 21, 15)), 7) << bytes.trailing_zeros();
        let base = self.xsp(rn);
        let (addr, wb) = match bits(i, 24, 23) {
            0 | 2 => (base.wrapping_add(off), None),
            1 => (base, Some(base.wrapping_add(off))),
            _ => (base.wrapping_add(off), Some(base.wrapping_add(off))),
        };
        if l {
            let a = self.read(addr, bytes)?;
            let b = self.read(addr.wrapping_add(bytes as u64), bytes)?;
            let (a, b) = if signed {
                (sext(a, 32), sext(b, 32))
            } else {
                (a, b)
            };
            self.set_x(rt, a, true);
            self.set_x(rt2, b, true);
        } else {
            let a = self.xr(rt);
            let b = self.xr(rt2);
            self.write(addr, bytes, a)?;
            self.write(addr.wrapping_add(bytes as u64), bytes, b)?;
        }
        if let Some(w) = wb {
            self.set_xsp(rn, w, true);
        }
        Ok(())
    }

    fn load_store_exclusive(&mut self, i: u32) -> Exec {
        let size = bits(i, 31, 30);
        let o2 = bit(i, 23);
        let l = bit(i, 22) == 1;
        let o1 = bit(i, 21);
        let rs = bits(i, 20, 16);
        let rt2 = bits(i, 14, 10);
        let rn = bits(i, 9, 5);
        let rt = bits(i, 4, 0);
        let addr = self.xsp(rn);
        let bytes = 1usize << size;
        match (o2, o1) {
            (0, 0) | (0, 1) => {
                // LDXR/LDAXR, STXR/STLXR; LDXP/STXP for pairs.
                let pair = o1 == 1;
                if pair && size < 2 {
                    // CASP (LSE) shares this space with LDXP/STXP.
                    if rt2 == 31 && o1 == 1 {
                        return self.cas_pair(i);
                    }
                    return Err(Exception::undefined());
                }
                let total = if pair { 2 * bytes } else { bytes };
                if addr & (total as u64 - 1) != 0 {
                    // Exclusives must be aligned.
                    return Err(Exception {
                        ec: ec::DABORT_SAME,
                        iss: 0x21 | if l { 0 } else { 1 << 6 },
                        far: Some(addr),
                        next: false,
                    });
                }
                if l {
                    let pa = self.translate(addr, Access::Read)?;
                    let v = if total == 16 {
                        u128::from(self.read(addr, 8)?)
                            | (u128::from(self.read(addr + 8, 8)?) << 64)
                    } else {
                        u128::from(self.read(addr, total)?)
                    };
                    self.excl_pa = pa;
                    self.excl_size = total as u64;
                    self.excl_val = v;
                    if pair {
                        self.set_x(rt, (v as u64) & ones(8 * bytes as u32), true);
                        self.set_x(
                            rt2,
                            ((v >> (8 * bytes)) as u64) & ones(8 * bytes as u32),
                            true,
                        );
                    } else {
                        self.set_x(rt, v as u64, true);
                    }
                } else {
                    let pa = self.translate(addr, Access::Write)?;
                    self.fill_fast(addr, pa, Access::Write);
                    let new = if pair {
                        u128::from(self.xr(rt) & ones(8 * bytes as u32))
                            | (u128::from(self.xr(rt2) & ones(8 * bytes as u32)) << (8 * bytes))
                    } else {
                        u128::from(self.xr(rt))
                    };
                    let armed = self.excl_size == total as u64 && self.excl_pa == pa;
                    self.excl_size = 0;
                    let ok = armed && self.bus.compare_exchange(pa, total, self.excl_val, new);
                    self.set_x(rs, (!ok) as u64, false);
                }
            }
            (1, 0) => {
                // LDAR/LDLAR, STLR/STLLR
                if l {
                    let v = self.read(addr, bytes)?;
                    self.set_x(rt, v, true);
                } else {
                    let v = self.xr(rt);
                    self.write(addr, bytes, v)?;
                }
            }
            (1, 1) if rt2 == 31 => {
                // CAS, CASA, CASL, CASAL (and the B/H forms).
                let cmp = self.xr(rs) & ones(8 * bytes as u32);
                let new = self.xr(rt) & ones(8 * bytes as u32);
                let old = self.atomic_rmw(addr, bytes, |old| (old == cmp).then_some(new))?;
                self.set_x(rs, old, size == 3);
            }
            _ => return Err(Exception::undefined()),
        }
        Ok(())
    }

    /// CASP: compare and swap a pair of registers (size 4 or 8 each).
    fn cas_pair(&mut self, i: u32) -> Exec {
        let sf = bit(i, 30) == 1;
        let rs = bits(i, 20, 16);
        let rt = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        if rs & 1 == 1 || rt & 1 == 1 {
            return Err(Exception::undefined());
        }
        let half = if sf { 8 } else { 4 };
        let mask = ones(8 * half as u32);
        let join = |lo: u64, hi: u64| u128::from(lo & mask) | (u128::from(hi & mask) << (8 * half));
        let cmp = join(self.xr(rs), self.xr(rs + 1));
        let new = join(self.xr(rt), self.xr(rt + 1));
        let addr = self.xsp(rn);
        let total = 2 * half;
        if addr & (total as u64 - 1) != 0 {
            return Err(Exception {
                ec: ec::DABORT_SAME,
                iss: 0x21 | (1 << 6),
                far: Some(addr),
                next: false,
            });
        }
        let pa = self.translate(addr, Access::Write)?;
        self.fill_fast(addr, pa, Access::Write);
        let old = loop {
            let old = if total == 16 {
                u128::from(self.bus.read(pa, 8)) | (u128::from(self.bus.read(pa + 8, 8)) << 64)
            } else {
                u128::from(self.bus.read(pa, 8))
            };
            if old != cmp || self.bus.compare_exchange(pa, total, old, new) {
                break old;
            }
        };
        self.set_x(rs, (old as u64) & mask, sf);
        self.set_x(rs + 1, ((old >> (8 * half)) as u64) & mask, sf);
        Ok(())
    }

    /// Reads `bytes` at `addr` and, if `f` gives a new value, stores it,
    /// atomically (against the other CPUs too). Returns the old value.
    fn atomic_rmw(
        &mut self,
        addr: u64,
        bytes: usize,
        f: impl Fn(u64) -> Option<u64>,
    ) -> Result<u64, Exception> {
        if addr & (bytes as u64 - 1) != 0 {
            return Err(Exception {
                ec: ec::DABORT_SAME,
                iss: 0x21 | (1 << 6),
                far: Some(addr),
                next: false,
            });
        }
        let pa = self.translate(addr, Access::Write)?;
        self.fill_fast(addr, pa, Access::Write);
        loop {
            let old = self.bus.read(pa, bytes);
            let Some(new) = f(old) else {
                return Ok(old);
            };
            if self
                .bus
                .compare_exchange(pa, bytes, u128::from(old), u128::from(new))
            {
                return Ok(old);
            }
        }
    }

    /// LSE atomic memory operations: LDADD, LDCLR, LDEOR, LDSET, LD[SU]MAX,
    /// LD[SU]MIN (and their ST aliases), SWP; and LDAPR (RCPC).
    fn atomic_op(&mut self, i: u32) -> Exec {
        let size = bits(i, 31, 30);
        let bytes = 1usize << size;
        let width = 8 * bytes as u32;
        let rs = bits(i, 20, 16);
        let rn = bits(i, 9, 5);
        let rt = bits(i, 4, 0);
        let o3 = bit(i, 15);
        let opc = bits(i, 14, 12);
        let addr = self.xsp(rn);
        if o3 == 1 && opc == 4 && rs == 31 {
            // LDAPR: a load-acquire.
            let v = self.read(addr, bytes)?;
            self.set_x(rt, v, true);
            return Ok(());
        }
        let mask = ones(width);
        let operand = self.xr(rs) & mask;
        let sx = |v: u64| sext(v, width) as i64;
        let old = match (o3, opc) {
            (0, 0) => self.atomic_rmw(addr, bytes, |o| Some(o.wrapping_add(operand) & mask))?,
            (0, 1) => self.atomic_rmw(addr, bytes, |o| Some(o & !operand))?,
            (0, 2) => self.atomic_rmw(addr, bytes, |o| Some(o ^ operand))?,
            (0, 3) => self.atomic_rmw(addr, bytes, |o| Some(o | operand))?,
            (0, 4) => self.atomic_rmw(addr, bytes, |o| {
                Some(if sx(o) >= sx(operand) { o } else { operand })
            })?,
            (0, 5) => self.atomic_rmw(addr, bytes, |o| {
                Some(if sx(o) <= sx(operand) { o } else { operand })
            })?,
            (0, 6) => self.atomic_rmw(addr, bytes, |o| Some(o.max(operand)))?,
            (0, 7) => self.atomic_rmw(addr, bytes, |o| Some(o.min(operand)))?,
            (1, 0) => self.atomic_rmw(addr, bytes, |_| Some(operand))?,
            _ => return Err(Exception::undefined()),
        };
        self.set_x(rt, old, size == 3);
        Ok(())
    }

    // ---- data processing, register ----

    fn dp_reg(&mut self, i: u32) -> Exec {
        let sf = bit(i, 31) == 1;
        let size = if sf { 64 } else { 32 };
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let rm = bits(i, 20, 16);
        if bit(i, 28) == 0 {
            if bit(i, 24) == 0 {
                // Logical (shifted register).
                let imm6 = bits(i, 15, 10);
                if !sf && imm6 > 31 {
                    return Err(Exception::undefined());
                }
                let mut op2 = shift(self.xr(rm), bits(i, 23, 22), imm6, size);
                if bit(i, 21) == 1 {
                    op2 = !op2 & ones(size);
                }
                let x = self.xr(rn);
                let opc = bits(i, 30, 29);
                let r = match opc {
                    0 | 3 => x & op2,
                    1 => x | op2,
                    _ => x ^ op2,
                } & ones(size);
                if opc == 3 {
                    self.nzcv = flags_nz(r, sf);
                }
                self.set_x(rd, r, sf);
                return Ok(());
            }
            let sub = bit(i, 30) == 1;
            let s = bit(i, 29) == 1;
            if bit(i, 21) == 0 {
                // Add/subtract (shifted register).
                let st = bits(i, 23, 22);
                let imm6 = bits(i, 15, 10);
                if st == 3 || (!sf && imm6 > 31) {
                    return Err(Exception::undefined());
                }
                let op2 = shift(self.xr(rm), st, imm6, size);
                let x = self.xr(rn);
                let (r, f) = if sub {
                    add_with_carry(x, !op2, true, sf)
                } else {
                    add_with_carry(x, op2, false, sf)
                };
                if s {
                    self.nzcv = f;
                }
                self.set_x(rd, r, sf);
            } else {
                // Add/subtract (extended register).
                let imm3 = bits(i, 12, 10);
                if imm3 > 4 || bits(i, 23, 22) != 0 {
                    return Err(Exception::undefined());
                }
                let op2 = extend(self.xr(rm), bits(i, 15, 13), imm3);
                let x = self.xsp(rn);
                let (r, f) = if sub {
                    add_with_carry(x, !op2, true, sf)
                } else {
                    add_with_carry(x, op2, false, sf)
                };
                if s {
                    self.nzcv = f;
                    self.set_x(rd, r, sf);
                } else {
                    self.set_xsp(rd, r, sf);
                }
            }
            return Ok(());
        }
        match bits(i, 24, 21) {
            0b0000 => {
                // ADC/ADCS/SBC/SBCS
                if bits(i, 15, 10) != 0 {
                    return Err(Exception::undefined());
                }
                let x = self.xr(rn);
                let mut y = self.xr(rm);
                if bit(i, 30) == 1 {
                    y = !y;
                }
                let (r, f) = add_with_carry(x, y, self.nzcv & 2 != 0, sf);
                if bit(i, 29) == 1 {
                    self.nzcv = f;
                }
                self.set_x(rd, r, sf);
            }
            0b0010 => {
                // CCMN / CCMP (register or immediate)
                if bit(i, 29) == 0 || bit(i, 10) != 0 || bit(i, 4) != 0 {
                    return Err(Exception::undefined());
                }
                let cond = bits(i, 15, 12);
                if self.cond(cond) {
                    let x = self.xr(rn);
                    let y = if bit(i, 11) == 1 {
                        u64::from(rm)
                    } else {
                        self.xr(rm)
                    };
                    let (_, f) = if bit(i, 30) == 1 {
                        add_with_carry(x, !y, true, sf)
                    } else {
                        add_with_carry(x, y, false, sf)
                    };
                    self.nzcv = f;
                } else {
                    self.nzcv = bits(i, 3, 0);
                }
            }
            0b0100 => {
                // CSEL / CSINC / CSINV / CSNEG
                if bit(i, 29) != 0 || bit(i, 11) != 0 {
                    return Err(Exception::undefined());
                }
                let r = if self.cond(bits(i, 15, 12)) {
                    self.xr(rn)
                } else {
                    let y = self.xr(rm);
                    match (bit(i, 30), bit(i, 10)) {
                        (0, 0) => y,
                        (0, 1) => y.wrapping_add(1),
                        (1, 0) => !y,
                        _ => y.wrapping_neg(),
                    }
                };
                self.set_x(rd, r, sf);
            }
            0b0110 => {
                if bit(i, 30) == 0 {
                    self.dp_2src(i, sf)?;
                } else {
                    self.dp_1src(i, sf)?;
                }
            }
            op if op & 8 == 8 => self.dp_3src(i, sf)?,
            _ => return Err(Exception::undefined()),
        }
        Ok(())
    }

    fn dp_2src(&mut self, i: u32, sf: bool) -> Exec {
        let size = if sf { 64 } else { 32 };
        let (rd, rn, rm) = (bits(i, 4, 0), bits(i, 9, 5), bits(i, 20, 16));
        let x = self.xr(rn) & ones(size);
        let y = self.xr(rm) & ones(size);
        let r = match bits(i, 15, 10) {
            0b000010 => x.checked_div(y).unwrap_or(0),
            0b000011 => {
                if y == 0 {
                    0
                } else if sf {
                    (x as i64).wrapping_div(y as i64) as u64
                } else {
                    (x as i32).wrapping_div(y as i32) as u32 as u64
                }
            }
            0b001000 => (x << (y % size as u64)) & ones(size),
            0b001001 => x >> (y % size as u64),
            0b001010 => {
                let s = (y % size as u64) as u32;
                if sf {
                    ((x as i64) >> s) as u64
                } else {
                    ((x as i32) >> s) as u32 as u64
                }
            }
            0b001011 => ror(x, (y % size as u64) as u32, size),
            op if op & 0b111000 == 0b010000 => {
                // CRC32B/H/W/X (sz = op[1:0]) and CRC32C (op[2]).
                let sz = op & 3;
                let poly = if op & 4 != 0 {
                    0x82F6_3B78u32
                } else {
                    0xEDB8_8320u32
                };
                let mut crc = x as u32;
                let bytes = 1 << sz;
                for k in 0..bytes {
                    crc ^= ((y >> (8 * k)) & 0xFF) as u32;
                    for _ in 0..8 {
                        crc = if crc & 1 != 0 {
                            (crc >> 1) ^ poly
                        } else {
                            crc >> 1
                        };
                    }
                }
                crc as u64
            }
            _ => return Err(Exception::undefined()),
        };
        self.set_x(rd, r, sf);
        Ok(())
    }

    fn dp_1src(&mut self, i: u32, sf: bool) -> Exec {
        let (rd, rn) = (bits(i, 4, 0), bits(i, 9, 5));
        if bits(i, 20, 16) != 0 || bit(i, 29) != 0 {
            return Err(Exception::undefined());
        }
        let x = self.xr(rn);
        let r = match (bits(i, 15, 10), sf) {
            (0, true) => x.reverse_bits(),
            (0, false) => (x as u32).reverse_bits() as u64,
            (1, _) => {
                // REV16: swap bytes in each halfword.
                ((x & 0x00FF_00FF_00FF_00FF) << 8) | ((x >> 8) & 0x00FF_00FF_00FF_00FF)
            }
            (2, false) => (x as u32).swap_bytes() as u64,
            (2, true) => {
                let lo = (x as u32).swap_bytes() as u64;
                let hi = ((x >> 32) as u32).swap_bytes() as u64;
                lo | (hi << 32)
            }
            (3, true) => x.swap_bytes(),
            (4, true) => x.leading_zeros() as u64,
            (4, false) => (x as u32).leading_zeros() as u64,
            (5, true) => ((x ^ (((x as i64) >> 1) as u64)) << 1 | 1).leading_zeros() as u64,
            (5, false) => {
                let w = x as u32;
                ((w ^ (((w as i32) >> 1) as u32)) << 1 | 1).leading_zeros() as u64
            }
            _ => return Err(Exception::undefined()),
        };
        self.set_x(rd, r, sf);
        Ok(())
    }

    fn dp_3src(&mut self, i: u32, sf: bool) -> Exec {
        let (rd, rn, rm, ra) = (
            bits(i, 4, 0),
            bits(i, 9, 5),
            bits(i, 20, 16),
            bits(i, 14, 10),
        );
        let o0 = bit(i, 15);
        if bits(i, 30, 29) != 0 {
            return Err(Exception::undefined());
        }
        let x = self.xr(rn);
        let y = self.xr(rm);
        let a = self.xr(ra);
        let r = match (bits(i, 23, 21), o0) {
            (0, 0) => a.wrapping_add(x.wrapping_mul(y)),
            (0, 1) => a.wrapping_sub(x.wrapping_mul(y)),
            (1, o) if sf => {
                let p = (x as i32 as i64).wrapping_mul(y as i32 as i64) as u64;
                if o == 0 {
                    a.wrapping_add(p)
                } else {
                    a.wrapping_sub(p)
                }
            }
            (2, 0) if sf => (((x as i64 as i128) * (y as i64 as i128)) >> 64) as u64,
            (5, o) if sf => {
                let p = (x as u32 as u64).wrapping_mul(y as u32 as u64);
                if o == 0 {
                    a.wrapping_add(p)
                } else {
                    a.wrapping_sub(p)
                }
            }
            (6, 0) if sf => (((x as u128) * (y as u128)) >> 64) as u64,
            _ => return Err(Exception::undefined()),
        };
        self.set_x(rd, r, sf);
        Ok(())
    }
}

fn flags_nz(r: u64, sf: bool) -> u32 {
    let n = if sf { r >> 63 } else { (r >> 31) & 1 } as u32;
    let z = if sf { r == 0 } else { r as u32 == 0 } as u32;
    (n << 3) | (z << 2)
}

fn shift(v: u64, kind: u32, amount: u32, size: u32) -> u64 {
    let v = v & ones(size);
    match kind {
        0 => (v << amount) & ones(size),
        1 => v >> amount,
        2 => {
            if size == 64 {
                ((v as i64) >> amount) as u64
            } else {
                (((v as u32) as i32) >> amount) as u32 as u64
            }
        }
        _ => ror(v, amount, size),
    }
}

/// ExtendReg: UXTB..SXTX, then shifted left.
pub(crate) fn extend(v: u64, option: u32, shift: u32) -> u64 {
    let e = match option {
        0 => v & 0xFF,
        1 => v & 0xFFFF,
        2 => v & 0xFFFF_FFFF,
        3 => v,
        4 => sext(v & 0xFF, 8),
        5 => sext(v & 0xFFFF, 16),
        6 => sext(v & 0xFFFF_FFFF, 32),
        _ => v,
    };
    e << shift
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_masks_match_known_encodings() {
        // ORR x0, xzr, #0xff: N=1 immr=0 imms=7
        assert_eq!(decode_bit_masks(1, 7, 0, true, 64).unwrap().0, 0xFF);
        // AND w0, w0, #0x80000000: N=0 immr=1 imms=0
        assert_eq!(decode_bit_masks(0, 0, 1, true, 32).unwrap().0, 0x8000_0000);
        // 0x5555555555555555: N=0 immr=0 imms=0b111100
        assert_eq!(
            decode_bit_masks(0, 0x3C, 0, true, 64).unwrap().0,
            0x5555_5555_5555_5555
        );
        // LSR x0, x1, #4 = UBFM x0, x1, #4, #63
        let (w, t) = decode_bit_masks(1, 63, 4, false, 64).unwrap();
        assert_eq!(ror(0xF0, 4, 64) & w & t, 0xF);
    }

    #[test]
    fn add_with_carry_sets_flags() {
        assert_eq!(add_with_carry(u64::MAX, 1, false, true), (0, 0b0110));
        assert_eq!(
            add_with_carry(0x7FFF_FFFF, 1, false, false),
            (0x8000_0000, 0b1001)
        );
        // SUBS 5 - 5: x + !y + 1
        assert_eq!(add_with_carry(5, !5, true, true).1, 0b0110);
    }
}
