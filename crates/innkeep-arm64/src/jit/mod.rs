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
    instructions: u32,
    code: BlockFn,
}

const CACHE_BITS: u32 = 17;
const CACHE_SIZE: usize = 1 << CACHE_BITS;

pub struct Jit {
    mem: exec_mem::ExecMem,
    /// A direct-mapped cache in front of every block compiled.
    cache: Box<[Option<Block>]>,
    all: std::collections::HashMap<u64, Block, BuildPaHasher>,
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
        self.0 = v;
    }
}

impl std::hash::BuildHasher for BuildPaHasher {
    type Hasher = PaHasher;
    fn build_hasher(&self) -> PaHasher {
        PaHasher(0)
    }
}

impl Jit {
    /// A JIT, if this host can run one.
    pub fn new() -> Option<Self> {
        if std::env::var("INNKEEP_ARM_JIT").is_ok_and(|v| v == "0") {
            return None;
        }
        Some(Self {
            mem: exec_mem::ExecMem::new(64 << 20)?,
            cache: vec![None; CACHE_SIZE].into_boxed_slice(),
            all: std::collections::HashMap::with_hasher(BuildPaHasher),
        })
    }

    fn flush(&mut self) {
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
        let mut done = 0u64;
        while done < n {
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
                self.flush_fast();
            }
            if look && self.daif & (1 << 7) == 0 && self.irq_signalled() {
                self.kick.store(false, Ordering::Relaxed);
                self.take_exception(0x80, self.pc);
            }
            let block = match self.find_block() {
                Ok(b) => b,
                Err(e) => {
                    self.raise(e);
                    done += 1;
                    continue;
                }
            };
            self.jit_exit = false;
            let cpu = self as *mut Cpu;
            // SAFETY: the block was generated for this CPU structure's
            // layout and only touches it through `cpu`.
            unsafe { (block.code)(cpu) };
            self.steps += u64::from(block.instructions);
            done += u64::from(block.instructions);
            if let Some(stop) = self.pending_stop.take() {
                return Some(stop);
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
        let slot = Jit::slot(pa);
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
        if let Some(b) = jit.all.get(&pa) {
            if valid(b) {
                let b = *b;
                jit.cache[slot] = Some(b);
                return Ok(b);
            }
        }
        let b = self.compile(pa, page_gen, global_gen);
        let jit = self.jit.as_mut().expect("JIT");
        jit.cache[slot] = Some(b);
        jit.all.insert(pa, b);
        Ok(b)
    }

    fn compile(&mut self, pa: u64, page_gen: u32, global_gen: u32) -> Block {
        COMPILES.fetch_add(1, Ordering::Relaxed);
        self.bus.mark_code(pa);
        let (code, instructions) = translate::translate(self, pa);
        let jit = self.jit.as_mut().expect("JIT");
        let ptr = match jit.mem.alloc(&code) {
            Some(p) => p,
            None => {
                jit.flush();
                jit.mem.alloc(&code).expect("a block fits in an empty code buffer")
            }
        };
        Block {
            pa,
            va: self.pc,
            el: self.el,
            spsel: self.spsel,
            page_gen,
            global_gen,
            instructions,
            // SAFETY: the code was written for this signature.
            code: unsafe { std::mem::transmute::<*const u8, BlockFn>(ptr) },
        }
    }
}

// ---- helpers the generated code calls ----

/// Runs one instruction in the interpreter (`pc`: its address).
pub static STATS: [std::sync::atomic::AtomicU64; 2048] = [const { std::sync::atomic::AtomicU64::new(0) }; 2048];
pub static MISS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];
pub static COMPILES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) unsafe extern "C" fn interp(cpu: *mut Cpu, pc: u64, insn: u64) {
    STATS[(insn >> 21) as usize & 2047].fetch_add(1, Ordering::Relaxed);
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
