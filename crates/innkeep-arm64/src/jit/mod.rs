// SPDX-License-Identifier: GPL-2.0-or-later
//! A JIT for the ARM64 CPU on x86-64 hosts: guest code is translated a
//! block at a time (up to a branch, a system instruction or the end of the
//! page) into native code. Integer arithmetic, logic, shifts, moves,
//! conditional selects, branches and loads/stores are translated; anything
//! else calls the interpreter for that one instruction, so every
//! instruction works from the start.
//!
//! Blocks are cached by physical address and checked against the virtual
//! address, exception level and stack selection they were made for. A page's
//! blocks are thrown away when the guest writes it, when it invalidates the
//! instruction cache for it (IC IVAU), or entirely on IC IALLU.

mod exec_mem;
mod translate;
pub mod x86;

use std::sync::atomic::Ordering;

use crate::cpu::{Cpu, Exception, Stop};
use crate::mmu::Access;

/// A compiled block: `fn(cpu)`; it leaves the next PC in `cpu.pc`.
type BlockFn = unsafe extern "C" fn(*mut Cpu);

#[derive(Clone, Copy)]
struct Block {
    pa: u64,
    va: u64,
    el: u32,
    spsel: bool,
    page_gen: u32,
    global_gen: u32,
    code: BlockFn,
    /// Where chained jumps enter (past the prologue).
    body: *const u8,
}

const CACHE_BITS: u32 = 17;
const CACHE_SIZE: usize = 1 << CACHE_BITS;

pub struct Jit {
    mem: exec_mem::ExecMem,
    /// Bumped when the code buffer is emptied: chain sites before it are
    /// gone.
    flushes: u64,
    /// A direct-mapped cache in front of every block compiled.
    cache: Box<[Option<Block>]>,
    /// Every block, by physical and virtual address: the same code can run
    /// at more than one VA (Windows does this a lot), and keying by PA
    /// alone made those translations keep replacing each other.
    all: std::collections::HashMap<(u64, u64), Block, BuildPaHasher>,
}

/// Hashes physical addresses (already well spread) cheaply.
#[derive(Default, Clone, Copy)]
struct BuildPaHasher;

#[derive(Default)]
struct PaHasher(u64);

impl std::hash::Hasher for PaHasher {
    fn finish(&self) -> u64 {
        self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 << 8) | u64::from(*b);
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = self.0.rotate_left(29) ^ v;
    }
}

impl std::hash::BuildHasher for BuildPaHasher {
    type Hasher = PaHasher;
    fn build_hasher(&self) -> PaHasher {
        PaHasher(0)
    }
}

/// The code buffer per CPU: INNKEEP_JIT_MB, else 512 MiB (only what's used
/// takes memory on Linux and macOS).
fn code_buffer_size() -> usize {
    std::env::var("INNKEEP_JIT_MB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&m| (16..=4096).contains(&m))
        .unwrap_or(512)
        << 20
}

impl Jit {
    /// A JIT, if this host can run one.
    pub fn new() -> Option<Self> {
        if std::env::var("INNKEEP_ARM_JIT").is_ok_and(|v| v == "0") {
            return None;
        }
        Some(Self {
            // Translated code is several times the size of the guest's, and
            // a big guest (Windows) has a lot of hot code: when the buffer
            // fills, everything is thrown away and recompiled.
            mem: exec_mem::ExecMem::new(code_buffer_size())?,
            flushes: 0,
            cache: vec![None; CACHE_SIZE].into_boxed_slice(),
            all: std::collections::HashMap::with_hasher(BuildPaHasher),
        })
    }

    fn flush(&mut self) {
        self.flushes += 1;
        MISS[5].fetch_add(1, Ordering::Relaxed);
        self.mem.reset();
        for b in self.cache.iter_mut() {
            *b = None;
        }
        self.all.clear();
    }

    fn slot(pa: u64) -> usize {
        ((pa >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - CACHE_BITS)) as usize
    }
}

/// What a JIT helper tells the block: stop now (the CPU state is already
/// set: an exception was taken, or a stop is pending).
pub(crate) fn exit_block(cpu: &mut Cpu) {
    cpu.jit_exit = true;
}

impl Cpu {
    /// Runs up to about `n` instructions through the JIT.
    pub(crate) fn run_jit(&mut self, n: u64) -> Option<Stop> {
        let start_steps = self.steps;
        // The block that ran last, for chaining: its page and the JIT's
        // flush count then.
        let mut last: Option<(u64, u64)> = None;
        while self.steps - start_steps < n {
            let mut look = self.kick.load(Ordering::Relaxed);
            if self.steps >= self.next_check {
                self.next_check = self.steps + 2048;
                self.update_timers();
                look = true;
            }
            if self.bus.smp {
                self.check_tlb_pub();
            }
            let epoch = self.bus.ftlb_epoch();
            if epoch != self.ftlb_seen {
                self.ftlb_seen = epoch;
                self.flush_fast_checked();
            }
            let site = std::mem::take(&mut self.exit_site);
            if look && self.daif & (1 << 7) == 0 && self.irq_signalled() {
                self.kick.store(false, Ordering::Relaxed);
                self.take_exception(0x80, self.pc);
                last = None;
            }
            let block = match self.find_block() {
                Ok(b) => b,
                Err(e) => {
                    self.raise(e);
                    self.steps += 1;
                    last = None;
                    continue;
                }
            };
            // The last block left through a chain jump to this block, on
            // the same page: link them.
            if let Some((page, flushes)) = last {
                let jit = self.jit.as_mut().expect("JIT");
                if site != 0 && page == block.pa & !0xFFF && flushes == jit.flushes {
                    let rel = block.body as i64 - (site as i64 + 4);
                    // SAFETY: `site` is the rel32 of a jump in this JIT's
                    // code buffer, which hasn't been emptied since.
                    unsafe { std::ptr::write_unaligned(site as *mut i32, rel as i32) };
                }
            }
            self.jit_exit = false;
            self.chain_budget = 64;
            let cpu = self as *mut Cpu;
            // SAFETY: the block was generated for this CPU structure's
            // layout and only touches it through `cpu`.
            unsafe { (block.code)(cpu) };
            last = Some((block.pa & !0xFFF, self.jit.as_ref().expect("JIT").flushes));
            if let Some(stop) = self.pending_stop.take() {
                return Some(stop);
            }
            if self.jit_exit {
                last = None;
            }
        }
        None
    }

    fn find_block(&mut self) -> Result<Block, Exception> {
        if self.pc & 3 != 0 {
            return Err(Exception {
                ec: crate::cpu::ec::PC_ALIGN,
                iss: 0,
                far: Some(self.pc),
                next: false,
            });
        }
        let pa = match self.fast_fetch(self.pc) {
            Some(pa) => pa,
            None => {
                let pa = self.translate_pub(self.pc, Access::Fetch)?;
                self.fill_fast(self.pc, pa, Access::Fetch);
                pa
            }
        };
        let slot = Jit::slot(pa ^ self.pc.rotate_left(20));
        let page_gen = self.bus.page_generation(pa);
        let global_gen = self.bus.code_generation();
        let (pc, el, spsel) = (self.pc, self.el, self.spsel);
        let valid = |b: &Block| {
            b.pa == pa
                && b.va == pc
                && b.el == el
                && b.spsel == spsel
                && b.page_gen == page_gen
                && b.global_gen == global_gen
        };
        let jit = self.jit.as_mut().expect("JIT");
        if let Some(b) = jit.cache[slot] {
            if valid(&b) {
                return Ok(b);
            }
        }
        if let Some(b) = jit.all.get(&(pa, pc)) {
            if valid(b) {
                let b = *b;
                jit.cache[slot] = Some(b);
                return Ok(b);
            }
        }
        // Why this block has to be (re)compiled, for INNKEEP_DEBUG_ARM's
        // statistics: new code, another exception level for the same
        // code, a store or IC IVAU on its page, or IC IALLU. ("Other VA"
        // can't happen now that blocks are keyed by VA too.)
        let why = match jit.all.get(&(pa, pc)) {
            None => 0,
            Some(b) if b.el != el || b.spsel != spsel => 2,
            Some(b) if b.page_gen != page_gen => 3,
            Some(_) => 4,
        };
        MISS[why].fetch_add(1, Ordering::Relaxed);
        let b = self.compile(pa, page_gen, global_gen);
        let jit = self.jit.as_mut().expect("JIT");
        jit.cache[slot] = Some(b);
        jit.all.insert((pa, pc), b);
        Ok(b)
    }

    fn compile(&mut self, pa: u64, page_gen: u32, global_gen: u32) -> Block {
        COMPILES.fetch_add(1, Ordering::Relaxed);
        self.bus.mark_code(pa);
        let (code, _instructions, body) = translate::translate(self, pa);
        let jit = self.jit.as_mut().expect("JIT");
        let ptr = match jit.mem.alloc(&code) {
            Some(p) => p,
            None => {
                jit.flush();
                jit.mem
                    .alloc(&code)
                    .expect("a block fits in an empty code buffer")
            }
        };
        Block {
            pa,
            va: self.pc,
            el: self.el,
            spsel: self.spsel,
            page_gen,
            global_gen,
            // SAFETY: the code was written for this signature.
            code: unsafe { std::mem::transmute::<*const u8, BlockFn>(ptr) },
            // SAFETY: within the block just copied in.
            body: unsafe { ptr.add(body) },
        }
    }
}

// ---- helpers the generated code calls ----

/// Runs one instruction in the interpreter (`pc`: its address).
pub static STATS: [std::sync::atomic::AtomicU64; 2048] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2048];
pub static MISS: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];
pub static COMPILES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// System instructions the interpreter ran, by L:op0:op1:CRn:CRm:op2.
pub static SYS_STATS: [std::sync::atomic::AtomicU64; 1 << 17] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 1 << 17];
pub(crate) unsafe extern "C" fn interp(cpu: *mut Cpu, pc: u64, insn: u64) {
    STATS[(insn >> 21) as usize & 2047].fetch_add(1, Ordering::Relaxed);
    if insn as u32 & 0xFFC0_0000 == 0xD500_0000 {
        SYS_STATS[(insn >> 5) as usize & 0x1FFFF].fetch_add(1, Ordering::Relaxed);
    }
    // SAFETY: called from a block with the CPU it runs.
    let cpu = unsafe { &mut *cpu };
    cpu.pc = pc;
    if let Err(stop) = cpu.exec_one(insn as u32) {
        if let Some(s) = stop {
            cpu.pending_stop = Some(s);
        }
        exit_block(cpu);
    }
}

/// Loads `1 << (info & 3)` bytes at `va`; `info & !3` is the PC.
pub(crate) unsafe extern "C" fn load(cpu: *mut Cpu, va: u64, info: u64) -> u64 {
    // SAFETY: as above.
    let cpu = unsafe { &mut *cpu };
    match cpu.read(va, 1 << (info & 3)) {
        Ok(v) => v,
        Err(e) => {
            cpu.pc = info & !3;
            cpu.raise(e);
            exit_block(cpu);
            0
        }
    }
}

pub(crate) unsafe extern "C" fn store(cpu: *mut Cpu, va: u64, value: u64, info: u64) {
    // SAFETY: as above.
    let cpu = unsafe { &mut *cpu };
    let pc = info & !3;
    match cpu.write(va, 1 << (info & 3), value) {
        Ok(()) => {}
        Err(e) if e.ec == 0xFFFF => {
            cpu.pending_stop = Some(if e.iss == u32::MAX {
                Stop::Reset
            } else {
                Stop::PowerOff(e.iss)
            });
            cpu.pc = pc + 4;
            exit_block(cpu);
        }
        Err(e) => {
            cpu.pc = pc;
            cpu.raise(e);
            exit_block(cpu);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use crate::cpu::{Cpu, CpuIrq, Stop};

    struct NoIrq;
    impl CpuIrq for NoIrq {
        fn timer(&self, _cpu: usize, _virtual_timer: bool, _level: bool) {}
        fn irq_pending(&self, _cpu: usize) -> bool {
            false
        }
    }

    /// A loop with flags, post-indexed stores, a call, an FP instruction
    /// (through the interpreter) and a division by zero, run by the JIT
    /// with the MMU off.
    #[test]
    fn runs_a_program() {
        const PROGRAM: [u32; 15] = [
            0xd2800000, 0xd2800c81, 0xd2840002, 0x8b010000, 0xf8008440, 0xf1000421, 0x54ffffa1,
            0xf85f8043, 0x94000005, 0x9e670060, 0x9e660005, 0x9ac10886, 0xd503207f, 0xd37ff864,
            0xd65f03c0,
        ];
        let mem = Arc::new(innkeep_core::memory::GuestMemory::new(1 << 20).unwrap());
        for (k, w) in PROGRAM.iter().enumerate() {
            mem.write(0x1000 + 4 * k as u64, &w.to_le_bytes()).unwrap();
        }
        let bus = Arc::new(crate::Bus::new(
            Arc::clone(&mem),
            innkeep_core::bus::MmioBus::new(),
            false,
        ));
        let mut cpu = Cpu::new(0, bus, Arc::new(NoIrq), Instant::now());
        if cpu.jit.is_none() {
            return; // INNKEEP_ARM_JIT=0
        }
        cpu.pc = 0x1000;
        cpu.cpacr = 3 << 20;
        assert_eq!(cpu.run(1_000_000), Some(Stop::Wfi));
        assert_eq!(cpu.x[0], 5050);
        assert_eq!(cpu.x[2], 0x2000 + 800);
        assert_eq!(cpu.x[3], 5050);
        assert_eq!(cpu.x[4], 10100);
        assert_eq!(cpu.x[5], 5050);
        assert_eq!(cpu.x[6], 0); // x/0 = 0
        let mut b = [0u8; 8];
        mem.read(0x2000, &mut b).unwrap();
        assert_eq!(u64::from_le_bytes(b), 100);
        assert_eq!(cpu.pc, 0x1034);
    }
}
