// SPDX-License-Identifier: GPL-2.0-or-later
//! A GIC interrupt controller without the security extensions, as a GICv2
//! (distributor and memory-mapped CPU interfaces) or a GICv3 (distributor,
//! a redistributor per CPU, and the CPU interface as system registers).
//! Interrupt IDs: 0-15 SGIs, 16-31 PPIs (per CPU; the timers are 27 and
//! 30), 32 and up SPIs (devices). Both versions share the interrupt state;
//! only how the guest reaches it differs.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use innkeep_core::backend::IrqLine;
use innkeep_core::bus::{DeviceAction, MmioDevice};

use crate::cpu::CpuIrq;

pub mod its;
pub mod v3;
pub use its::{ItsDevice, ITS_SIZE};
pub use v3::{Redistributors, REDIST_STRIDE};

pub const SPIS: usize = 128;
const IRQS: usize = 32 + SPIS;
const SPURIOUS: u32 = 1023;
pub const PPI_VTIMER: usize = 27;
pub const PPI_PTIMER: usize = 30;

thread_local! {
    /// The CPU whose thread is running: banked registers are its own.
    pub static CURRENT_CPU: Cell<usize> = const { Cell::new(0) };
}

#[derive(Clone, Copy, Default)]
struct Line {
    enabled: bool,
    /// Latched pending (edge interrupts, SGIs, software).
    pending: bool,
    active: bool,
    /// Input level, for level-triggered interrupts.
    level: bool,
    edge: bool,
    priority: u8,
}

impl Line {
    fn is_pending(&self) -> bool {
        self.pending || (!self.edge && self.level)
    }
}

struct CpuIface {
    /// GICv2: GICC_CTLR. GICv3: bit 0 is ICC_IGRPEN1, bit 1 ICC_IGRPEN0.
    ctlr: u32,
    /// GICv3: ICC_CTLR_EL1.EOImode (EOIR only drops priority; DIR
    /// deactivates).
    eoi_mode: bool,
    /// GICv3: GICR_WAKER.ProcessorSleep.
    asleep: bool,
    /// GICv3 LPIs: GICR_CTLR.EnableLPIs, the configuration and pending
    /// tables' registers, and the LPIs pending here (kept here rather than
    /// in the guest's pending table).
    lpis_enabled: bool,
    propbaser: u64,
    pendbaser: u64,
    lpis: std::collections::BTreeSet<u32>,
    pmr: u8,
    bpr: u32,
    /// Running priorities of active interrupts (most recent last).
    running: Vec<(u32, u8)>,
    /// SGI and PPI lines are per CPU.
    banked: [Line; 32],
    /// Which CPUs sent each SGI (bit per source).
    sgi_sources: [u8; 16],
}

struct State {
    /// Guest memory, for the LPI configuration table (GICv3 with an ITS).
    memory: Option<Arc<innkeep_core::memory::GuestMemory>>,
    ctlr: u32,
    spis: [Line; SPIS],
    targets: [u8; SPIS],
    cpus: Vec<CpuIface>,
}

/// Wakes a CPU sleeping in WFI.
#[derive(Default)]
pub struct Wake {
    pub lock: Mutex<bool>,
    pub cond: Condvar,
}

impl Wake {
    pub fn notify(&self) {
        *self.lock.lock().expect("wake lock") = true;
        self.cond.notify_all();
    }
}

pub struct Gic {
    /// 2 or 3.
    pub version: u8,
    state: Mutex<State>,
    /// GICv3: the ITS, once there is one.
    its: Mutex<Option<its::Its>>,
    signal: Vec<AtomicBool>,
    pub kicks: Vec<Arc<AtomicBool>>,
    pub wakes: Vec<Arc<Wake>>,
    /// Set while the interrupt controller is the host kernel's (KVM):
    /// device interrupts go there instead.
    forward: std::sync::RwLock<Option<Arc<dyn Forward>>>,
    forwarding: AtomicBool,
}

/// An interrupt controller elsewhere (KVM's in-kernel GIC) that device
/// interrupts are passed on to.
pub trait Forward: Send + Sync {
    /// Sets SPI `spi`'s level (0-based).
    fn spi(&self, spi: u32, level: bool);
    /// An MSI to the ITS from requester `device` with event `event`.
    fn its_msi(&self, device: u32, event: u32);
}

fn fresh_state(ncpu: usize) -> State {
    let mut spis = [Line::default(); SPIS];
    for l in spis.iter_mut() {
        l.priority = 0xA0;
    }
    let cpus = (0..ncpu)
        .map(|_| {
            let mut banked = [Line::default(); 32];
            for (i, l) in banked.iter_mut().enumerate() {
                l.edge = i < 16;
                l.priority = 0xA0;
            }
            CpuIface {
                ctlr: 0,
                eoi_mode: false,
                asleep: true,
                lpis_enabled: false,
                propbaser: 0,
                pendbaser: 0,
                lpis: std::collections::BTreeSet::new(),
                pmr: 0,
                bpr: 2,
                running: Vec::new(),
                banked,
                sgi_sources: [0; 16],
            }
        })
        .collect();
    State {
        memory: None,
        ctlr: 0,
        spis,
        targets: [1; SPIS],
        cpus,
    }
}

impl Gic {
    pub fn new(ncpu: usize) -> Arc<Self> {
        Self::with_version(ncpu, 2)
    }

    /// A GICv2 (`version` 2) or GICv3 (3).
    pub fn with_version(ncpu: usize, version: u8) -> Arc<Self> {
        Arc::new(Self {
            version,
            state: Mutex::new(fresh_state(ncpu)),
            its: Mutex::new(None),
            signal: (0..ncpu).map(|_| AtomicBool::new(false)).collect(),
            kicks: (0..ncpu)
                .map(|_| Arc::new(AtomicBool::new(false)))
                .collect(),
            wakes: (0..ncpu).map(|_| Arc::new(Wake::default())).collect(),
            forward: std::sync::RwLock::new(None),
            forwarding: AtomicBool::new(false),
        })
    }

    /// Passes device interrupts to `forward` from now on (or, with `None`,
    /// back to this GIC). Lines already high are raised there too.
    pub fn set_forward(&self, forward: Option<Arc<dyn Forward>>) {
        if let Some(f) = &forward {
            let st = self.lock();
            for (i, l) in st.spis.iter().enumerate() {
                if l.level {
                    f.spi(i as u32, true);
                }
            }
        }
        self.forwarding.store(forward.is_some(), Ordering::Release);
        *self.forward.write().expect("gic forward") = forward;
    }

    fn forwarded(&self) -> Option<Arc<dyn Forward>> {
        if !self.forwarding.load(Ordering::Acquire) {
            return None;
        }
        self.forward.read().expect("gic forward").clone()
    }

    /// Back to the power-on state, for a machine reset. Device lines keep
    /// their levels.
    pub fn reset(&self) {
        let mut st = self.state.lock().expect("gic lock");
        let mut fresh = fresh_state(st.cpus.len());
        fresh.memory = st.memory.clone();
        for (f, old) in fresh.spis.iter_mut().zip(st.spis.iter()) {
            f.level = old.level;
        }
        *st = fresh;
        for s in &self.signal {
            s.store(false, Ordering::Relaxed);
        }
        drop(st);
        self.reset_its();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("gic lock")
    }

    fn line(s: &mut State, cpu: usize, id: usize) -> Option<&mut Line> {
        if id < 32 {
            s.cpus.get_mut(cpu).map(|c| &mut c.banked[id])
        } else {
            s.spis.get_mut(id - 32)
        }
    }

    /// The best interrupt to signal to `cpu`: (id, priority).
    fn best(s: &State, cpu: usize) -> Option<(u32, u8)> {
        let c = &s.cpus[cpu];
        let running = c.running.last().map_or(0x100u32, |r| u32::from(r.1));
        let mut best: Option<(u32, u8)> = None;
        let mut consider = |id: u32, l: &Line| {
            if l.enabled && l.is_pending() && !l.active {
                let p = l.priority;
                if u32::from(p) < u32::from(c.pmr)
                    && u32::from(p) < running
                    && best.is_none_or_lower(p)
                {
                    best = Some((id, p));
                }
            }
        };
        for (id, l) in c.banked.iter().enumerate() {
            consider(id as u32, l);
        }
        for (i, l) in s.spis.iter().enumerate() {
            if s.targets[i] & (1 << cpu) != 0 {
                consider((32 + i) as u32, l);
            }
        }
        if c.lpis_enabled {
            // LPIs: enable bit and priority in the configuration table.
            if let Some(mem) = &s.memory {
                for &id in &c.lpis {
                    let addr =
                        (c.propbaser & 0x000F_FFFF_FFFF_F000) + u64::from(id - its::FIRST_LPI);
                    let cfg = mem.read_u8(addr).unwrap_or(0);
                    let p = cfg & 0xFC;
                    if cfg & 1 != 0
                        && u32::from(p) < u32::from(c.pmr)
                        && u32::from(p) < running
                        && best.is_none_or_lower(p)
                    {
                        best = Some((id, p));
                    }
                }
            }
        }
        best
    }

    fn update(&self, s: &State) {
        for cpu in 0..s.cpus.len() {
            // GICv3 with one security state: either group's enable bit.
            let mask = if self.version == 3 { 3 } else { 1 };
            let on =
                s.ctlr & mask != 0 && s.cpus[cpu].ctlr & mask != 0 && Self::best(s, cpu).is_some();
            let was = self.signal[cpu].swap(on, Ordering::SeqCst);
            if on && !was {
                self.kicks[cpu].store(true, Ordering::SeqCst);
                self.wakes[cpu].notify();
            }
        }
    }

    /// Sets the input level of SPI `spi` (0-based).
    pub fn set_spi(&self, spi: usize, level: bool) {
        if let Some(f) = self.forwarded() {
            // Keep the level here too, for a switch back.
            if let Some(l) = self.lock().spis.get_mut(spi) {
                l.level = level;
            }
            f.spi(spi as u32, level);
            return;
        }
        let mut s = self.lock();
        if let Some(l) = s.spis.get_mut(spi) {
            if level && !l.level && l.edge {
                l.pending = true;
            }
            l.level = level;
        }
        self.update(&s);
    }

    fn set_ppi(&self, cpu: usize, ppi: usize, level: bool) {
        let mut s = self.lock();
        if let Some(c) = s.cpus.get_mut(cpu) {
            c.banked[ppi].level = level;
        }
        self.update(&s);
    }

    fn ack(&self, cpu: usize) -> u32 {
        let mut s = self.lock();
        let Some((id, prio)) = Self::best(&s, cpu) else {
            return SPURIOUS;
        };
        let mut result = id;
        if id >= its::FIRST_LPI {
            // LPIs are edge-triggered with no active state.
            s.cpus[cpu].lpis.remove(&id);
        } else if id < 16 {
            let src = s.cpus[cpu].sgi_sources[id as usize];
            let from = src.trailing_zeros().min(7);
            s.cpus[cpu].sgi_sources[id as usize] &= !(1 << from);
            if self.version == 2 {
                result |= from << 10;
            }
            let more = s.cpus[cpu].sgi_sources[id as usize] != 0;
            let l = &mut s.cpus[cpu].banked[id as usize];
            l.pending = more;
            l.active = true;
        } else if let Some(l) = Self::line(&mut s, cpu, id as usize) {
            l.pending = false;
            l.active = true;
        }
        s.cpus[cpu].running.push((id, prio));
        self.update(&s);
        result
    }

    fn eoi(&self, cpu: usize, value: u32) {
        self.eoi_parts(cpu, value, true, true);
    }

    /// End of interrupt: `drop` its running priority, `deactivate` it.
    fn eoi_parts(&self, cpu: usize, value: u32, drop: bool, deactivate: bool) {
        let id = if self.version == 3 {
            value & 0xFF_FFFF
        } else {
            value & 0x3FF
        };
        let mut s = self.lock();
        if drop {
            if let Some(pos) = s.cpus[cpu].running.iter().rposition(|r| r.0 == id) {
                s.cpus[cpu].running.remove(pos);
            }
        }
        if deactivate {
            if let Some(l) = Self::line(&mut s, cpu, id as usize) {
                l.active = false;
            }
        }
        self.update(&s);
    }

    fn send_sgi(&self, from: usize, value: u32) {
        let id = (value & 0xF) as usize;
        let mut s = self.lock();
        let n = s.cpus.len();
        let targets: u32 = match (value >> 24) & 3 {
            0 => (value >> 16) & 0xFF,
            1 => ((1u32 << n) - 1) & !(1 << from),
            2 => 1 << from,
            _ => 0,
        };
        for (cpu, c) in s.cpus.iter_mut().enumerate() {
            if targets & (1 << cpu) != 0 {
                c.sgi_sources[id] |= 1 << from;
                c.banked[id].pending = true;
            }
        }
        self.update(&s);
    }

    /// The distributor's registers.
    fn dist_read(&self, offset: u64) -> u32 {
        if self.version == 3 {
            return self.dist3_read(offset);
        }
        self.dist_read_for(CURRENT_CPU.with(|c| c.get()), offset)
    }

    /// GICv2 distributor layout, with `cpu`'s banked SGIs and PPIs (also
    /// what a GICv3 redistributor's SGI frame looks like).
    fn dist_read_for(&self, cpu: usize, offset: u64) -> u32 {
        let mut s = self.lock();
        let ncpu = s.cpus.len() as u32;
        let bitreg = |s: &mut State, base: u64, f: &dyn Fn(&Line) -> bool| -> u32 {
            let first = ((offset - base) * 8) as usize;
            (0..32)
                .filter(|k| Self::line(s, cpu, first + k).is_some_and(|l| f(l)))
                .fold(0, |acc, k| acc | (1 << k))
        };
        match offset {
            0x000 => s.ctlr,
            0x004 => ((IRQS as u32 / 32) - 1) | ((ncpu - 1) << 5),
            0x008 => 0x0200_043B,
            0x100..=0x17C => bitreg(&mut s, 0x100, &|l| l.enabled),
            0x180..=0x1FC => bitreg(&mut s, 0x180, &|l| l.enabled),
            0x200..=0x27C => bitreg(&mut s, 0x200, &|l| l.is_pending()),
            0x280..=0x2FC => bitreg(&mut s, 0x280, &|l| l.is_pending()),
            0x300..=0x37C => bitreg(&mut s, 0x300, &|l| l.active),
            0x380..=0x3FC => bitreg(&mut s, 0x380, &|l| l.active),
            0x400..=0x7FC => {
                let first = (offset - 0x400) as usize;
                (0..4).fold(0, |acc, k| {
                    acc | Self::line(&mut s, cpu, first + k).map_or(0, |l| u32::from(l.priority))
                        << (8 * k)
                })
            }
            0x800..=0xBFC => {
                let first = (offset - 0x800) as usize;
                (0..4).fold(0, |acc, k| {
                    let id = first + k;
                    let t = if id < 32 {
                        1u32 << cpu
                    } else {
                        s.targets.get(id - 32).map_or(0, |&t| u32::from(t))
                    };
                    acc | (t << (8 * k))
                })
            }
            0xC00..=0xCFC => {
                let first = ((offset - 0xC00) * 4) as usize;
                (0..16).fold(0, |acc, k| {
                    acc | Self::line(&mut s, cpu, first + k)
                        .map_or(0, |l| if l.edge { 2 } else { 0 })
                        << (2 * k)
                })
            }
            0xFE8 => 0x2B, // PIDR2: GICv2
            _ => 0,
        }
    }

    fn dist_write(&self, offset: u64, v: u32) {
        if self.version == 3 {
            return self.dist3_write(offset, v);
        }
        let cpu = CURRENT_CPU.with(|c| c.get());
        if offset == 0xF00 {
            self.send_sgi(cpu, v);
            return;
        }
        self.dist_write_for(cpu, offset, v);
    }

    fn dist_write_for(&self, cpu: usize, offset: u64, v: u32) {
        let mut s = self.lock();
        let bits = |s: &mut State, base: u64, f: &dyn Fn(&mut Line)| {
            let first = ((offset - base) * 8) as usize;
            for k in 0..32 {
                if v & (1 << k) != 0 {
                    if let Some(l) = Self::line(s, cpu, first + k) {
                        f(l);
                    }
                }
            }
        };
        match offset {
            0x000 => s.ctlr = v & 1,
            0x100..=0x17C => bits(&mut s, 0x100, &|l| l.enabled = true),
            0x180..=0x1FC => bits(&mut s, 0x180, &|l| l.enabled = false),
            0x200..=0x27C => bits(&mut s, 0x200, &|l| l.pending = true),
            0x280..=0x2FC => bits(&mut s, 0x280, &|l| l.pending = false),
            0x300..=0x37C => bits(&mut s, 0x300, &|l| l.active = true),
            0x380..=0x3FC => bits(&mut s, 0x380, &|l| l.active = false),
            0x400..=0x7FC => {
                let first = (offset - 0x400) as usize;
                for k in 0..4 {
                    if let Some(l) = Self::line(&mut s, cpu, first + k) {
                        l.priority = (v >> (8 * k)) as u8;
                    }
                }
            }
            0x800..=0xBFC => {
                let first = (offset - 0x800) as usize;
                for k in 0..4 {
                    let id = first + k;
                    if id >= 32 {
                        if let Some(t) = s.targets.get_mut(id - 32) {
                            *t = (v >> (8 * k)) as u8;
                        }
                    }
                }
            }
            0xC00..=0xCFC => {
                let first = ((offset - 0xC00) * 4) as usize;
                for k in 0..16 {
                    let id = first + k;
                    if id >= 16 {
                        if let Some(l) = Self::line(&mut s, cpu, id) {
                            l.edge = (v >> (2 * k + 1)) & 1 == 1;
                        }
                    }
                }
            }
            _ => {}
        }
        self.update(&s);
    }

    fn cpu_read(&self, offset: u64) -> u32 {
        let cpu = CURRENT_CPU.with(|c| c.get());
        match offset {
            0x00 => self.lock().cpus[cpu].ctlr,
            0x04 => u32::from(self.lock().cpus[cpu].pmr),
            0x08 => self.lock().cpus[cpu].bpr,
            0x0C => self.ack(cpu),
            0x14 => {
                let s = self.lock();
                s.cpus[cpu].running.last().map_or(0xFF, |r| u32::from(r.1))
            }
            0x18 => {
                let s = self.lock();
                Self::best(&s, cpu).map_or(SPURIOUS, |b| b.0)
            }
            0xFC => 0x0202_043B,
            _ => 0,
        }
    }

    fn cpu_write(&self, offset: u64, v: u32) {
        let cpu = CURRENT_CPU.with(|c| c.get());
        match offset {
            0x00 => {
                let mut s = self.lock();
                s.cpus[cpu].ctlr = v & 1;
                self.update(&s);
            }
            0x04 => {
                let mut s = self.lock();
                s.cpus[cpu].pmr = v as u8;
                self.update(&s);
            }
            0x08 => self.lock().cpus[cpu].bpr = v & 7,
            0x10 => self.eoi(cpu, v),
            _ => {}
        }
    }
}

trait LowerThan {
    fn is_none_or_lower(&self, p: u8) -> bool;
}

impl LowerThan for Option<(u32, u8)> {
    fn is_none_or_lower(&self, p: u8) -> bool {
        match self {
            None => true,
            Some((_, b)) => p < *b,
        }
    }
}

impl Gic {
    /// A one-line summary of a CPU's interrupt state, for debugging hangs.
    pub fn describe(&self, cpu: usize) -> String {
        let st = self.lock();
        let c = &st.cpus[cpu];
        let mut ppis = String::new();
        for (i, l) in c.banked.iter().enumerate() {
            if l.enabled || l.is_pending() || l.active {
                ppis += &format!(
                    " {i}:{}{}{}p{:x}",
                    if l.enabled { "e" } else { "-" },
                    if l.is_pending() { "P" } else { "-" },
                    if l.active { "A" } else { "-" },
                    l.priority
                );
            }
        }
        let spis: Vec<String> = st
            .spis
            .iter()
            .enumerate()
            .filter(|(_, l)| l.is_pending() || l.active)
            .map(|(i, l)| {
                format!(
                    "{}:{}{}{}",
                    i + 32,
                    if l.enabled { "e" } else { "-" },
                    if l.is_pending() { "P" } else { "-" },
                    if l.active { "A" } else { "-" }
                )
            })
            .collect();
        format!(
            "gicd ctlr {:#x} cpu ctlr {:#x} pmr {:#x} running {:?} lpis {} signal {} | sgi/ppi{} | spi {}",
            st.ctlr,
            c.ctlr,
            c.pmr,
            c.running,
            c.lpis.len(),
            self.signal[cpu].load(Ordering::SeqCst),
            ppis,
            spis.join(" ")
        )
    }
}

impl CpuIrq for Gic {
    fn timer(&self, cpu: usize, virtual_timer: bool, level: bool) {
        self.set_ppi(
            cpu,
            if virtual_timer {
                PPI_VTIMER
            } else {
                PPI_PTIMER
            },
            level,
        );
    }

    fn irq_pending(&self, cpu: usize) -> bool {
        self.signal[cpu].load(Ordering::SeqCst)
    }

    fn sysreg_interface(&self) -> bool {
        self.version == 3
    }

    fn sysreg_read(&self, cpu: usize, reg: u32) -> Option<u64> {
        if self.version == 3 {
            self.icc_read(cpu, reg)
        } else {
            None
        }
    }

    fn sysreg_write(&self, cpu: usize, reg: u32, v: u64) -> bool {
        self.version == 3 && self.icc_write(cpu, reg, v)
    }
}

/// Devices' interrupt lines: `irq` is the SPI number (GIC ID 32 + irq).
pub struct GicLines(pub Arc<Gic>);

impl IrqLine for GicLines {
    fn set_level(&self, irq: u32, high: bool) {
        self.0.set_spi(irq as usize, high);
    }

    /// MSIs go to the GICv2m frame: the data is the interrupt ID to raise.
    fn signal_msi(&self, address: u64, data: u32) {
        if address == crate::V2M_BASE + V2M_SETSPI {
            self.0.msi(data);
        } else if self.0.version == 3 && address == crate::GICD_BASE + v3::SETSPI {
            if let Some(f) = self.0.forwarded() {
                let spi = (data & 0x3FF).wrapping_sub(32);
                f.spi(spi, true);
                f.spi(spi, false);
                return;
            }
            self.0.dist_write(v3::SETSPI, data);
        }
    }
}

/// GICv2m: where devices write MSIs, and the SPIs it hands out.
const V2M_SETSPI: u64 = 0x040;
pub const V2M_FIRST_SPI: u32 = 48;
pub const V2M_SPIS: u32 = 64;

impl Gic {
    /// An MSI for interrupt ID `intid`: latch it pending, edge-style.
    pub fn msi(&self, intid: u32) {
        let first = 32 + V2M_FIRST_SPI;
        if (first..first + V2M_SPIS).contains(&intid) {
            if let Some(f) = self.forwarded() {
                f.spi(intid - 32, true);
                f.spi(intid - 32, false);
                return;
            }
            let spi = (intid - 32) as usize;
            let mut st = self.lock();
            st.spis[spi].pending = true;
            self.update(&st);
        }
    }
}

/// The GICv2m MSI frame on the bus.
pub struct V2m(pub Arc<Gic>);

impl MmioDevice for V2m {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let v = match offset & !3 {
            // MSI_TYPER: first interrupt ID and how many.
            0x008 => ((32 + V2M_FIRST_SPI) << 16) | V2M_SPIS,
            _ => 0,
        };
        read32(v, offset, data);
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        if offset == V2M_SETSPI {
            let mut b = [0u8; 4];
            let n = data.len().min(4);
            b[..n].copy_from_slice(&data[..n]);
            self.0.msi(u32::from_le_bytes(b));
        }
        DeviceAction::Continue
    }
}

fn read32(v: u32, offset: u64, data: &mut [u8]) {
    let b = v.to_le_bytes();
    let start = (offset & 3) as usize;
    for (k, d) in data.iter_mut().enumerate() {
        *d = b.get(start + k).copied().unwrap_or(0);
    }
}

/// The distributor on the bus.
pub struct Distributor(pub Arc<Gic>);

impl MmioDevice for Distributor {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let v = self.0.dist_read(offset & !3);
        read32(v, offset, data);
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        if data.len() == 1 && (0x400..0xC00).contains(&offset) {
            // Byte access to priorities and targets.
            let base = offset & !3;
            let shift = 8 * (offset & 3);
            let cur = self.0.dist_read(base);
            let v = (cur & !(0xFF << shift)) | (u32::from(data[0]) << shift);
            self.0.dist_write(base, v);
        } else {
            let mut b = [0u8; 4];
            b[..data.len().min(4)].copy_from_slice(&data[..data.len().min(4)]);
            self.0.dist_write(offset & !3, u32::from_le_bytes(b));
        }
        DeviceAction::Continue
    }
}

/// The CPU interface on the bus.
pub struct CpuInterface(pub Arc<Gic>);

impl MmioDevice for CpuInterface {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let v = self.0.cpu_read(offset & !3);
        read32(v, offset, data);
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        let mut b = [0u8; 4];
        b[..data.len().min(4)].copy_from_slice(&data[..data.len().min(4)]);
        self.0.cpu_write(offset & !3, u32::from_le_bytes(b));
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spi_is_signalled_acked_and_ended() {
        let g = Gic::new(1);
        g.dist_write(0x000, 1);
        g.cpu_write(0x00, 1);
        g.cpu_write(0x04, 0xF0);
        g.dist_write(0x104, 1 << 1); // enable ID 33 (SPI 1)
        assert!(!g.irq_pending(0));
        g.set_spi(1, true);
        assert!(g.irq_pending(0));
        assert_eq!(g.cpu_read(0x0C), 33);
        assert!(!g.irq_pending(0)); // active now
        g.set_spi(1, false);
        g.cpu_write(0x10, 33);
        assert!(!g.irq_pending(0));
        assert_eq!(g.cpu_read(0x0C), SPURIOUS);
        // The timer PPI, level-triggered.
        g.dist_write(0x100, 1 << PPI_VTIMER);
        g.timer(0, true, true);
        assert_eq!(g.cpu_read(0x0C), PPI_VTIMER as u32);
        g.cpu_write(0x10, PPI_VTIMER as u32);
        assert!(g.irq_pending(0)); // still asserted
    }
}
