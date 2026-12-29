// SPDX-License-Identifier: GPL-2.0-or-later
//! Translating a block of A64 instructions to x86-64.
//!
//! Generated code keeps the guest registers in the `Cpu` structure (RBX
//! points at it) and works in RAX, RCX, RDX and R8-R11; R12/R13 (saved)
//! hold values across helper calls.

use std::mem::offset_of;

use super::x86::*;
use crate::cpu::{bit, bits, decode_bit_masks, reg, sext, sysreg, Cpu, FAST_TLB};

#[cfg(windows)]
const A1: u8 = RCX;
#[cfg(windows)]
const A2: u8 = RDX;
#[cfg(windows)]
const A3: u8 = R8;
#[cfg(windows)]
const A4: u8 = R9;
#[cfg(not(windows))]
const A1: u8 = RDI;
#[cfg(not(windows))]
const A2: u8 = RSI;
#[cfg(not(windows))]
const A3: u8 = RDX;
#[cfg(not(windows))]
const A4: u8 = RCX;

const R13: u8 = 13;
/// Instructions per block at most.
const MAX_BLOCK: u32 = 64;

/// Bit `nzcv` of `COND_MASK[cond]` is set when `cond` holds for flags
/// `nzcv`.
const fn cond_mask(c: u32) -> u32 {
    let mut m = 0;
    let mut v = 0;
    while v < 16 {
        let n = v & 8 != 0;
        let z = v & 4 != 0;
        let cf = v & 2 != 0;
        let ov = v & 1 != 0;
        let r = match c >> 1 {
            0 => z,
            1 => cf,
            2 => n,
            3 => ov,
            4 => cf && !z,
            5 => n == ov,
            6 => n == ov && !z,
            _ => true,
        };
        let r = if c & 1 == 1 && c != 0xF { !r } else { r };
        if r {
            m |= 1 << v;
        }
        v += 1;
    }
    m
}

mod neon;

struct Ctx {
    a: Asm,
    exits: Vec<Fixup>,
    sp_off: i32,
    el: u32,
    smp: bool,
    /// The virtual page of the block.
    page: u64,
    /// Host address of guest physical address 0 (guest RAM is there plus
    /// the physical address).
    ram_host: u64,
    /// The host has FMA3 (fused multiply-add).
    fma: bool,
    /// MXCSR has been set to its default (round to nearest, all
    /// exceptions masked) with flags cleared, and nothing but native FP
    /// operations has run since, so stale flags are ones already merged
    /// into FPSR.
    mx_clean: bool,
    /// Host SSE extensions beyond SSE2.
    sse3: bool,
    ssse3: bool,
    sse41: bool,
    sse42: bool,
}

fn x_off(r: u32) -> i32 {
    (offset_of!(Cpu, x) + 8 * r as usize) as i32
}

fn pc_off() -> i32 {
    offset_of!(Cpu, pc) as i32
}

fn nzcv_off() -> i32 {
    offset_of!(Cpu, nzcv) as i32
}

fn v_off(n: u32) -> i32 {
    (offset_of!(Cpu, v) + 16 * n as usize) as i32
}

fn off(field: usize) -> i32 {
    field as i32
}

impl Ctx {
    /// Loads Xr (XZR for 31).
    fn ld(&mut self, h: u8, r: u32, sf: bool) {
        if r == 31 {
            self.a.alu(Alu::Xor, false, h, h);
        } else {
            self.a.load(sf, h, RBX, x_off(r));
        }
    }

    /// Loads Xr (SP for 31).
    fn ld_sp(&mut self, h: u8, r: u32, sf: bool) {
        let off = if r == 31 { self.sp_off } else { x_off(r) };
        self.a.load(sf, h, RBX, off);
    }

    fn st(&mut self, h: u8, r: u32, sf: bool) {
        if r != 31 {
            if !sf {
                self.a.mov(false, h, h);
            }
            self.a.store(true, RBX, x_off(r), h);
        }
    }

    fn st_sp(&mut self, h: u8, r: u32, sf: bool) {
        if !sf {
            self.a.mov(false, h, h);
        }
        let off = if r == 31 { self.sp_off } else { x_off(r) };
        self.a.store(true, RBX, off, h);
    }

    fn set_pc(&mut self, v: u64) {
        self.a.mov_imm(RAX, v);
        self.a.store(true, RBX, pc_off(), RAX);
    }

    fn exit(&mut self) {
        let f = self.a.jmp();
        self.exits.push(f);
    }

    /// Leaves for a known PC: through a jump the dispatcher may later
    /// point straight at the next block (same page only), while the chain
    /// budget lasts.
    fn chain(&mut self, target: u64) {
        if target & !0xFFF != self.page {
            self.set_pc(target);
            self.exit();
            return;
        }
        self.a
            .sub_mem32_imm8(RBX, offset_of!(Cpu, chain_budget) as i32, 1);
        let out = self.a.jcc(CC_S);
        let site = self.a.jmp();
        let site_pos = Asm::fixup_pos(&site);
        self.a.bind(site);
        self.a.bind(out);
        self.set_pc(target);
        self.a.lea_rip(RAX, site_pos);
        self.a
            .store(true, RBX, offset_of!(Cpu, exit_site) as i32, RAX);
        self.exit();
    }

    /// After a helper call: leave if it asked to.
    fn check_exit(&mut self) {
        self.a.cmp_mem8_zero(RBX, offset_of!(Cpu, jit_exit) as i32);
        let f = self.a.jcc(CC_NE);
        self.exits.push(f);
    }

    /// Packs N Z C V from the host flags after add/sub/cmp.
    fn flags_arith(&mut self, sub: bool) {
        self.a.setcc(CC_S, R8);
        self.a.setcc(CC_E, R9);
        self.a.setcc(if sub { CC_AE } else { CC_B }, R10);
        self.a.setcc(CC_O, R11);
        self.pack_flags(true);
    }

    /// N and Z from the host flags after `test`; C = V = 0.
    fn flags_logic(&mut self) {
        self.a.setcc(CC_S, R8);
        self.a.setcc(CC_E, R9);
        self.pack_flags(false);
    }

    fn pack_flags(&mut self, cv: bool) {
        let a = &mut self.a;
        a.extend(false, 8, false, R8, R8);
        a.extend(false, 8, false, R9, R9);
        a.shift_imm(Shift::Shl, false, R8, 3);
        a.shift_imm(Shift::Shl, false, R9, 2);
        a.alu(Alu::Or, false, R8, R9);
        if cv {
            a.extend(false, 8, false, R10, R10);
            a.extend(false, 8, false, R11, R11);
            a.shift_imm(Shift::Shl, false, R10, 1);
            a.alu(Alu::Or, false, R8, R10);
            a.alu(Alu::Or, false, R8, R11);
        }
        a.store(false, RBX, nzcv_off(), R8);
    }

    /// Sets the host carry flag to "condition holds".
    fn test_cond(&mut self, c: u32) {
        self.a.load(false, RDX, RBX, nzcv_off());
        self.a.mov_imm(R8, u64::from(cond_mask(c)));
        self.a.bt(R8, RDX);
    }

    /// Looks the virtual address in RAX up in the fast TLB (`which`: 0
    /// read, 8 write): leaves the host address in RAX, or jumps to the
    /// returned fixup (slow path) with RAX unchanged.
    fn fast_lookup(&mut self, which: i32, bytes: u32) -> [Fixup; 2] {
        let base = (offset_of!(Cpu, ftlb) + (self.el as usize & 1) * FAST_TLB * 32) as i32;
        let a = &mut self.a;
        a.mov(true, RCX, RAX);
        a.shift_imm(Shift::Shr, true, RCX, 12);
        a.alu_imm(Alu::And, false, RCX, (FAST_TLB - 1) as i32);
        a.shift_imm(Shift::Shl, true, RCX, 5);
        a.alu(Alu::Add, true, RCX, RBX);
        a.mov(true, RDX, RAX);
        a.alu_imm(Alu::And, true, RDX, -4096);
        a.cmp_mem(RDX, RCX, base + which);
        let miss = a.jcc(CC_NE);
        a.mov(false, RDX, RAX);
        a.alu_imm(Alu::And, false, RDX, 0xFFF);
        a.alu_imm(Alu::Cmp, false, RDX, 4096 - bytes as i32);
        let cross = a.jcc(CC_A);
        a.add_mem(RAX, RCX, base + 24);
        [miss, cross]
    }

    /// Loads `bytes` at the address in RAX into RAX (zero-extended).
    fn emit_load(&mut self, size: u32, pc: u64) {
        let bytes = 1 << size;
        let slow = self.fast_lookup(0, bytes);
        self.a.load_sized(bytes, RAX, RAX);
        let done = self.a.jmp();
        for f in slow {
            self.a.bind(f);
        }
        self.a.mov(true, A2, RAX);
        self.a.mov_imm(A3, pc | u64::from(size));
        self.a.mov(true, A1, RBX);
        self.a.call_abs(super::load as *const () as u64);
        self.after_call();
        self.a.bind(done);
    }

    /// Stores guest register `rt` at the address in RAX.
    fn emit_store(&mut self, rt: u32, size: u32, pc: u64) {
        let bytes = 1 << size;
        let slow = self.fast_lookup(8, bytes);
        self.ld(RDX, rt, true);
        self.a.store_sized(bytes, RAX, RDX);
        let done = self.a.jmp();
        for f in slow {
            self.a.bind(f);
        }
        self.a.mov(true, A2, RAX);
        self.ld(A3, rt, true);
        self.a.mov_imm(A4, pc | u64::from(size));
        self.a.mov(true, A1, RBX);
        self.a.call_abs(super::store as *const () as u64);
        self.after_call();
        self.a.bind(done);
    }

    /// Finishes an instruction with a fast path: the `slow` jumps run the
    /// interpreter on it instead (the fast path must not have changed any
    /// guest state before jumping).
    fn slow_path(&mut self, slow: Vec<Fixup>, pc: u64, insn: u32) {
        let done = self.a.jmp();
        for f in slow {
            self.a.bind(f);
        }
        self.call_interp(pc, insn);
        self.a.bind(done);
    }

    /// Jumps (to the returned fixup) unless `bytes - 1` low bits of RAX
    /// are clear: unaligned accesses go to the interpreter.
    fn check_aligned(&mut self, bytes: u32) -> Option<Fixup> {
        if bytes == 1 {
            return None;
        }
        self.a.mov(false, RCX, RAX);
        self.a.alu_imm(Alu::And, false, RCX, bytes as i32 - 1);
        Some(self.a.jcc(CC_NE))
    }

    /// Jumps when FP/SIMD instructions trap (CPACR_EL1.FPEN) at this EL.
    fn fp_enabled(&mut self) -> Fixup {
        self.a.load(false, RCX, RBX, off(offset_of!(Cpu, cpacr)));
        self.a.alu_imm(Alu::And, false, RCX, 3 << 20);
        let need = if self.el == 0 { 3 << 20 } else { 1 << 20 };
        if self.el == 0 {
            self.a.alu_imm(Alu::Cmp, false, RCX, need);
        }
        self.a.jcc(if self.el == 0 { CC_NE } else { CC_E })
    }

    /// Jumps unless FPCR is all defaults (round to nearest, no flush to
    /// zero, no default NaN, no traps): only then does SSE match.
    fn fpcr_default(&mut self) -> Fixup {
        self.a.load(true, RCX, RBX, off(offset_of!(Cpu, fpcr)));
        self.a.test(true, RCX, RCX);
        self.a.jcc(CC_NE)
    }

    /// Clears the host's FP exception flags before an operation.
    /// Readies MXCSR for native FP operations. Flags left over from
    /// earlier operations in the block are already in FPSR (and an MSR to
    /// FPSR runs in the interpreter, after which MXCSR is reset), so it is
    /// only loaded once per block.
    fn fp_begin(&mut self) {
        if !self.mx_clean {
            self.a.ldmxcsr(RBX, off(offset_of!(Cpu, mxcsr_default)));
            self.mx_clean = true;
        }
    }

    /// ORs the host's FP exception flags into FPSR (IOC, DZC, OFC, UFC,
    /// IXC from IE, ZE, OE, UE, PE; DE has no counterpart).
    fn fp_flags(&mut self) {
        let tmp = off(offset_of!(Cpu, mxcsr_tmp));
        self.a.stmxcsr(RBX, tmp);
        self.a.load(false, RCX, RBX, tmp);
        self.a.alu_imm(Alu::And, false, RCX, 0x3D);
        let none = self.a.jcc(CC_E);
        self.a.mov(false, RDX, RCX);
        self.a.alu_imm(Alu::And, false, RDX, 1);
        self.a.shift_imm(Shift::Shr, false, RCX, 1);
        self.a.alu_imm(Alu::And, false, RCX, 0x1E);
        self.a.alu(Alu::Or, false, RCX, RDX);
        self.a.load(true, RDX, RBX, off(offset_of!(Cpu, fpsr)));
        self.a.alu(Alu::Or, true, RDX, RCX);
        self.a.store(true, RBX, off(offset_of!(Cpu, fpsr)), RDX);
        self.a.bind(none);
    }

    /// Writes RAX to V[d] (low 64 bits; the rest cleared). For singles RAX
    /// must hold the value zero-extended.
    fn set_v(&mut self, d: u32) {
        self.a.store(true, RBX, v_off(d), RAX);
        self.a.alu(Alu::Xor, false, RCX, RCX);
        self.a.store(true, RBX, v_off(d) + 8, RCX);
    }

    fn call_interp(&mut self, pc: u64, insn: u32) {
        self.a.mov_imm(A2, pc);
        self.a.mov_imm(A3, u64::from(insn));
        self.a.mov(true, A1, RBX);
        self.a.call_abs(super::interp as *const () as u64);
        self.after_call();
    }

    /// After a call into Rust: leave the block if it asked to, and reset
    /// MXCSR if native FP code relies on it, since Rust's floating point
    /// (the interpreter's, a device's) can leave host flags set and the
    /// interpreter may have cleared FPSR.
    fn after_call(&mut self) {
        self.check_exit();
        if self.mx_clean {
            self.a.ldmxcsr(RBX, off(offset_of!(Cpu, mxcsr_default)));
        }
    }
}

/// Translates the block at the CPU's PC (physical `pa`): the code, how many
/// instructions it covers, and where its body starts (chained blocks jump
/// there, past the prologue).
pub(super) fn translate(cpu: &Cpu, pa: u64) -> (Vec<u8>, u32, usize) {
    let sp_off = if cpu.el == 0 || !cpu.spsel {
        offset_of!(Cpu, sp_el0)
    } else {
        offset_of!(Cpu, sp_el1)
    } as i32;
    let mut c = Ctx {
        a: Asm::new(),
        exits: Vec::new(),
        sp_off,
        el: cpu.el,
        smp: cpu.bus.smp,
        page: cpu.pc & !0xFFF,
        ram_host: cpu.bus.ram_host(),
        fma: std::is_x86_feature_detected!("fma"),
        mx_clean: false,
        sse3: std::is_x86_feature_detected!("sse3"),
        ssse3: std::is_x86_feature_detected!("ssse3"),
        sse41: std::is_x86_feature_detected!("sse4.1"),
        sse42: std::is_x86_feature_detected!("sse4.2"),
    };
    c.a.push(RBX);
    c.a.push(R12);
    c.a.push(R13);
    c.a.sub_rsp(32);
    c.a.mov(true, RBX, A1);
    let body = c.a.buf.len();
    let count_at = c.a.buf.len();
    c.a.add_mem64_imm(RBX, offset_of!(Cpu, steps) as i32, 0);

    let start = cpu.pc;
    let mut pc = start;
    let mut n = 0;
    loop {
        let insn = cpu.bus.fetch(pa + (pc - start));
        n += 1;
        let ended = match native(&mut c, insn, pc) {
            Some(end) => end,
            None => {
                c.call_interp(pc, insn);
                let op0 = bits(insn, 28, 25);
                if op0 == 0b1010 || op0 == 0b1011 {
                    // Branches and system instructions: the interpreter set
                    // the PC; anything may have changed.
                    c.exit();
                    true
                } else {
                    false
                }
            }
        };
        if ended {
            break;
        }
        pc += 4;
        if pc & 0xFFF == 0 || n >= MAX_BLOCK {
            c.chain(pc);
            break;
        }
    }
    // The instruction count, now known.
    let imm = count_at + 3 + 4;
    c.a.buf[imm..imm + 4].copy_from_slice(&n.to_le_bytes());
    for f in std::mem::take(&mut c.exits) {
        c.a.bind(f);
    }
    c.a.add_rsp(32);
    c.a.pop(R13);
    c.a.pop(R12);
    c.a.pop(RBX);
    c.a.ret();
    (c.a.buf, n, body)
}

/// Emits native code for `i`; `Some(true)` if it ends the block, `None`
/// (having emitted nothing) for the interpreter.
fn native(c: &mut Ctx, i: u32, pc: u64) -> Option<bool> {
    match bits(i, 28, 25) {
        0b1000 | 0b1001 => dp_imm(c, i, pc).map(|()| false),
        0b1010 | 0b1011 => branch(c, i, pc),
        0b0100 | 0b0110 | 0b1100 | 0b1110 => load_store(c, i, pc).map(|()| false),
        0b0101 | 0b1101 => dp_reg(c, i).map(|()| false),
        0b0111 => neon::vector(c, i, pc).map(|()| false),
        0b1111 if i & 0xDF3E_0C00 == 0x5E30_0800 => neon::scalar_pairwise(c, i, pc).map(|()| false),
        0b1111 => fp(c, i, pc).map(|()| false),
        _ => None,
    }
}

fn dp_imm(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let sf = bit(i, 31) == 1;
    let rd = bits(i, 4, 0);
    let rn = bits(i, 9, 5);
    let size = if sf { 64 } else { 32 };
    match bits(i, 25, 23) {
        0b000 | 0b001 => {
            let imm = sext(u64::from((bits(i, 23, 5) << 2) | bits(i, 30, 29)), 21);
            let v = if sf {
                (pc & !0xFFF).wrapping_add(imm << 12)
            } else {
                pc.wrapping_add(imm)
            };
            c.a.mov_imm(RAX, v);
            c.st(RAX, rd, true);
        }
        0b010 => {
            let mut imm = bits(i, 21, 10) as i32;
            if bit(i, 22) == 1 {
                imm <<= 12;
            }
            let sub = bit(i, 30) == 1;
            let s = bit(i, 29) == 1;
            c.ld_sp(RAX, rn, sf);
            c.a.alu_imm(if sub { Alu::Sub } else { Alu::Add }, sf, RAX, imm);
            if s {
                c.flags_arith(sub);
                c.st(RAX, rd, sf);
            } else {
                c.st_sp(RAX, rd, sf);
            }
        }
        0b100 => {
            if !sf && bit(i, 22) == 1 {
                return None;
            }
            let (wmask, _) =
                decode_bit_masks(bit(i, 22), bits(i, 15, 10), bits(i, 21, 16), true, size)?;
            let opc = bits(i, 30, 29);
            c.ld(RAX, rn, sf);
            c.a.mov_imm(RCX, wmask);
            c.a.alu(
                match opc {
                    0 | 3 => Alu::And,
                    1 => Alu::Or,
                    _ => Alu::Xor,
                },
                sf,
                RAX,
                RCX,
            );
            if opc == 3 {
                c.a.test(sf, RAX, RAX);
                c.flags_logic();
                c.st(RAX, rd, sf);
            } else {
                c.st_sp(RAX, rd, sf);
            }
        }
        0b101 => {
            let hw = bits(i, 22, 21);
            if !sf && hw > 1 {
                return None;
            }
            let sh = 16 * hw;
            let imm = u64::from(bits(i, 20, 5)) << sh;
            let mask = if sf { u64::MAX } else { 0xFFFF_FFFF };
            match bits(i, 30, 29) {
                0 => c.a.mov_imm(RAX, !imm & mask),
                2 => c.a.mov_imm(RAX, imm),
                3 => {
                    c.ld(RAX, rd, sf);
                    c.a.mov_imm(RCX, !(0xFFFFu64 << sh) & mask);
                    c.a.alu(Alu::And, sf, RAX, RCX);
                    c.a.mov_imm(RCX, imm);
                    c.a.alu(Alu::Or, sf, RAX, RCX);
                }
                _ => return None,
            }
            c.st(RAX, rd, sf);
        }
        0b110 if bits(i, 30, 29) == 1 => {
            // BFM (BFI, BFXIL): the rotated source's bits under wmask go
            // into the destination, then tmask keeps the rest of it.
            if (sf as u32) != bit(i, 22) {
                return None;
            }
            let r = bits(i, 21, 16);
            let s_ = bits(i, 15, 10);
            if !sf && (r > 31 || s_ > 31) {
                return None;
            }
            let (wmask, tmask) = decode_bit_masks(bit(i, 22), s_, r, false, size)?;
            let all = if sf { u64::MAX } else { 0xFFFF_FFFF };
            c.ld(RAX, rn, sf);
            if r != 0 {
                c.a.shift_imm(Shift::Ror, sf, RAX, r as u8);
            }
            c.ld(RDX, rd, sf);
            c.a.mov_imm(RCX, wmask);
            c.a.alu(Alu::And, sf, RAX, RCX);
            c.a.mov_imm(RCX, !wmask & all);
            c.a.alu(Alu::And, sf, RCX, RDX);
            c.a.alu(Alu::Or, sf, RAX, RCX); // bot
            c.a.mov_imm(RCX, tmask);
            c.a.alu(Alu::And, sf, RAX, RCX);
            c.a.mov_imm(RCX, !tmask & all);
            c.a.alu(Alu::And, sf, RDX, RCX);
            c.a.alu(Alu::Or, sf, RAX, RDX);
            c.st(RAX, rd, sf);
        }
        0b110 => {
            // SBFM / UBFM.
            let opc = bits(i, 30, 29);
            if (sf as u32) != bit(i, 22) || (opc != 0 && opc != 2) {
                return None;
            }
            let r = bits(i, 21, 16);
            let s = bits(i, 15, 10);
            if !sf && (r > 31 || s > 31) {
                return None;
            }
            let right = if opc == 0 { Shift::Sar } else { Shift::Shr };
            c.ld(RAX, rn, sf);
            if s >= r {
                let l = size - 1 - s;
                c.a.shift_imm(Shift::Shl, sf, RAX, l as u8);
                c.a.shift_imm(right, sf, RAX, (l + r) as u8);
            } else {
                let width = s + 1;
                let lsb = size - r;
                c.a.shift_imm(Shift::Shl, sf, RAX, (size - width) as u8);
                c.a.shift_imm(right, sf, RAX, (size - width - lsb) as u8);
            }
            c.st(RAX, rd, sf);
        }
        0b111 => {
            // EXTR (ROR when Rn == Rm): (Rn:Rm) >> lsb.
            let rm = bits(i, 20, 16);
            let lsb = bits(i, 15, 10);
            if bits(i, 30, 29) != 0
                || bit(i, 21) != 0
                || (sf as u32) != bit(i, 22)
                || (!sf && lsb > 31)
            {
                return None;
            }
            c.ld(RAX, rm, sf);
            if rn == rm {
                c.a.shift_imm(Shift::Ror, sf, RAX, lsb as u8);
            } else if lsb != 0 {
                c.ld(RCX, rn, sf);
                c.a.shift_imm(Shift::Shr, sf, RAX, lsb as u8);
                c.a.shift_imm(Shift::Shl, sf, RCX, (size - lsb) as u8);
                c.a.alu(Alu::Or, sf, RAX, RCX);
            }
            c.st(RAX, rd, sf);
        }
        _ => return None,
    }
    Some(())
}

fn branch(c: &mut Ctx, i: u32, pc: u64) -> Option<bool> {
    let next = pc.wrapping_add(4);
    if i & 0x7C00_0000 == 0x1400_0000 {
        let target = pc.wrapping_add(sext(u64::from(bits(i, 25, 0)) << 2, 28));
        if bit(i, 31) == 1 {
            c.a.mov_imm(RAX, next);
            c.a.store(true, RBX, x_off(30), RAX);
        }
        c.chain(target);
        return Some(true);
    }
    let two_way = |c: &mut Ctx, taken_cc: u8, target: u64| {
        let t = c.a.jcc(taken_cc);
        c.chain(next);
        c.a.bind(t);
        c.chain(target);
    };
    if i & 0x7E00_0000 == 0x3400_0000 {
        let sf = bit(i, 31) == 1;
        c.ld(RAX, bits(i, 4, 0), sf);
        c.a.test(sf, RAX, RAX);
        let target = pc.wrapping_add(sext(u64::from(bits(i, 23, 5)) << 2, 21));
        two_way(c, if bit(i, 24) == 0 { CC_E } else { CC_NE }, target);
        return Some(true);
    }
    if i & 0x7E00_0000 == 0x3600_0000 {
        let b = (bit(i, 31) << 5) | bits(i, 23, 19);
        c.ld(RAX, bits(i, 4, 0), true);
        c.a.bt_imm(true, RAX, b as u8);
        let target = pc.wrapping_add(sext(u64::from(bits(i, 18, 5)) << 2, 16));
        two_way(c, if bit(i, 24) == 1 { CC_B } else { CC_AE }, target);
        return Some(true);
    }
    if i & 0xFF00_0010 == 0x5400_0000 {
        let target = pc.wrapping_add(sext(u64::from(bits(i, 23, 5)) << 2, 21));
        c.test_cond(bits(i, 3, 0));
        two_way(c, CC_B, target);
        return Some(true);
    }
    if i & 0xFFC0_0000 == 0xD500_0000 {
        return system(c, i, pc);
    }
    if i & 0xFE00_0000 == 0xD600_0000 {
        let opc = bits(i, 24, 21);
        if bits(i, 20, 16) != 0x1F || bits(i, 15, 10) != 0 || bits(i, 4, 0) != 0 || opc > 2 {
            return None; // ERET and pointer-authentication forms
        }
        c.ld(RAX, bits(i, 9, 5), true);
        if opc == 1 {
            c.a.mov_imm(RCX, next);
            c.a.store(true, RBX, x_off(30), RCX);
        }
        c.a.store(true, RBX, pc_off(), RAX);
        c.exit();
        return Some(true);
    }
    None
}

/// The system instructions that are hot in kernels: hints, barriers,
/// masking interrupts and the thread/stack registers.
fn system(c: &mut Ctx, i: u32, pc: u64) -> Option<bool> {
    let l = bit(i, 21) == 1;
    let op0 = bits(i, 20, 19);
    let op1 = bits(i, 18, 16);
    let crn = bits(i, 15, 12);
    let crm = bits(i, 11, 8);
    let op2 = bits(i, 7, 5);
    let rt = bits(i, 4, 0);
    if op0 == 0 && !l {
        match (crn, rt) {
            (2, 31) => {
                // NOP, YIELD, WFE, SEV, SEVL, and the PAC/BTI hints; WFI
                // (3) goes to the interpreter.
                let hint = (crm << 3) | op2;
                return if hint == 3 { None } else { Some(false) };
            }
            (3, 31) => {
                return match op2 {
                    4 | 5 => {
                        if c.smp {
                            c.a.mfence();
                        }
                        Some(false)
                    }
                    // ISB: end the block. Code changes are caught page by
                    // page and system register writes leave the block
                    // anyway, so the next one can be chained to.
                    6 => {
                        c.chain(pc.wrapping_add(4));
                        Some(true)
                    }
                    2 => {
                        // CLREX: disarm the exclusive monitor.
                        c.a.alu(Alu::Xor, false, RAX, RAX);
                        c.a.store(true, RBX, offset_of!(Cpu, excl_size) as i32, RAX);
                        Some(false)
                    }
                    _ => None, // SB
                };
            }
            (4, _) if (op1, op2) == (3, 7) && c.el == 1 => {
                // DAIFClr: leave the block only if it unmasks IRQ or FIQ
                // that were masked, so a pending interrupt is taken.
                c.a.load(false, RAX, RBX, offset_of!(Cpu, daif) as i32);
                c.a.mov(false, RCX, RAX);
                c.a.alu_imm(Alu::And, false, RAX, !((crm << 6) as i32));
                c.a.store(false, RBX, offset_of!(Cpu, daif) as i32, RAX);
                let unmask = ((crm & 3) << 6) as i32;
                if unmask != 0 {
                    c.a.alu_imm(Alu::And, false, RCX, unmask);
                    let stay = c.a.jcc(CC_E);
                    c.set_pc(pc.wrapping_add(4));
                    c.exit();
                    c.a.bind(stay);
                }
                return Some(false);
            }
            (4, _) if (op1, op2) == (3, 6) => {
                // DAIFSet: masking needs no check.
                c.a.load(false, RAX, RBX, offset_of!(Cpu, daif) as i32);
                c.a.alu_imm(Alu::Or, false, RAX, (crm << 6) as i32);
                c.a.store(false, RBX, offset_of!(Cpu, daif) as i32, RAX);
                return Some(false);
            }
            _ => return None,
        }
    }
    if op0 == 1 && !l && crn == 8 {
        // TLBI: the helper flushes this CPU's TLBs (fast TLB included,
        // which generated code reads each time) and tells the others, so
        // the block can carry on.
        c.call_interp(pc, i);
        return Some(false);
    }
    if op0 == 1 && !l && crn == 7 {
        match (op1, crm, op2) {
            // IC IVAU: the helper drops the page's code if it has to.
            (3, 5, 1) => {
                c.call_interp(pc, i);
                return Some(false);
            }
            // DC ZVA (memset's zeroing): in the interpreter, but the block
            // carries on (a fault leaves it from the helper).
            (3, 4, 1) => {
                // Natively when the 64-byte block's page is in the fast
                // TLB for writes (DCZID says 64 bytes); else the helper.
                let mut slow = Vec::new();
                if c.el == 0 {
                    // EL0 may use it only with SCTLR_EL1.DZE.
                    c.a.load(true, RCX, RBX, off(offset_of!(Cpu, sctlr)));
                    c.a.bt_imm(true, RCX, 14);
                    slow.push(c.a.jcc(CC_AE));
                }
                c.ld(RAX, rt, true);
                c.a.alu_imm(Alu::And, true, RAX, -64);
                slow.extend(c.fast_lookup(8, 64));
                c.a.alu(Alu::Xor, false, RDX, RDX);
                for k in 0..8 {
                    c.a.store(true, RAX, k * 8, RDX);
                }
                c.slow_path(slow, pc, i);
                return Some(false);
            }
            // Cache cleans and invalidates by address or set/way: there
            // are no caches to keep coherent.
            (3, 10..=14, 1) => return Some(false),
            // The EL1-only ones (EL0 gets them from the interpreter, which
            // faults them).
            (0, 6 | 10 | 14, 1 | 2) if c.el == 1 => return Some(false),
            _ => {}
        }
    }
    if op0 < 2 {
        return None;
    }
    let r = sysreg(op0, op1, crn, crm, op2);
    // Registers EL0 may touch; others only at EL1.
    let el0_ok = matches!(
        r,
        reg::TPIDR_EL0 | reg::TPIDRRO_EL0 | reg::NZCV | reg::FPCR | reg::FPSR
    );
    // MRS reads change nothing the block depends on (a read that faults
    // leaves it from the helper), so those the code below doesn't do
    // natively run in the interpreter and the block carries on.
    let interp_read = |c: &mut Ctx| {
        if l {
            c.call_interp(pc, i);
            Some(false)
        } else {
            None
        }
    };
    if c.el == 0 && !el0_ok && !(l && r == reg::TPIDRRO_EL0) {
        return interp_read(c);
    }
    // Reads of registers that never change (ID registers, cache types)
    // or that the block already knows (the exception level) become
    // constants. EL0 reads of these trap, so EL1 only (DCZID is EL0's too).
    if l && (c.el == 1 || r == reg::DCZID_EL0) {
        let k = match r {
            reg::ID_AA64ISAR0_EL1 => Some(crate::cpu::ID_VALUES.id_aa64isar0_el1),
            reg::ID_AA64ISAR1_EL1 => Some(crate::cpu::ID_VALUES.id_aa64isar1_el1),
            reg::ID_AA64MMFR0_EL1 => Some(crate::cpu::ID_VALUES.id_aa64mmfr0_el1),
            reg::CTR_EL0 => Some(crate::cpu::ID_VALUES.ctr_el0),
            reg::DCZID_EL0 => Some(crate::cpu::ID_VALUES.dczid_el0),
            reg::CURRENT_EL => Some(u64::from(c.el) << 2),
            reg::MIDR_EL1 => Some(crate::cpu::ID_VALUES.midr_el1),
            _ => None,
        };
        if let Some(k) = k {
            c.a.mov_imm(RAX, k);
            c.st(RAX, rt, true);
            return Some(false);
        }
    }
    let field = match r {
        reg::SCTLR_EL1 if l => offset_of!(Cpu, sctlr),
        reg::TCR_EL1 if l => offset_of!(Cpu, tcr),
        reg::MAIR_EL1 if l => offset_of!(Cpu, mair),
        reg::VBAR_EL1 if l => offset_of!(Cpu, vbar),
        reg::TTBR0_EL1 if l => offset_of!(Cpu, ttbr0),
        reg::TTBR1_EL1 if l => offset_of!(Cpu, ttbr1),
        reg::CPACR_EL1 if l => offset_of!(Cpu, cpacr),
        reg::TPIDR_EL0 => offset_of!(Cpu, tpidr_el0),
        reg::TPIDR_EL1 => offset_of!(Cpu, tpidr_el1),
        reg::TPIDRRO_EL0 if l || c.el == 1 => offset_of!(Cpu, tpidrro_el0),
        reg::SP_EL0 => offset_of!(Cpu, sp_el0),
        reg::ELR_EL1 => offset_of!(Cpu, elr),
        reg::SPSR_EL1 => offset_of!(Cpu, spsr),
        reg::ESR_EL1 => offset_of!(Cpu, esr),
        reg::FAR_EL1 => offset_of!(Cpu, far),
        reg::FPSR => offset_of!(Cpu, fpsr),
        reg::FPCR if l => offset_of!(Cpu, fpcr),
        reg::DAIF if l => {
            c.a.load(false, RAX, RBX, offset_of!(Cpu, daif) as i32);
            c.st(RAX, rt, true);
            return Some(false);
        }
        reg::DAIF => {
            // Masking carries on; unmasking IRQ or FIQ leaves the block,
            // so a pending interrupt is taken now.
            c.ld(RAX, rt, false);
            c.a.alu_imm(Alu::And, false, RAX, 0x3C0);
            c.a.store(false, RBX, offset_of!(Cpu, daif) as i32, RAX);
            c.a.alu_imm(Alu::And, false, RAX, 0xC0);
            c.a.alu_imm(Alu::Cmp, false, RAX, 0xC0);
            let masked = c.a.jcc(CC_E);
            c.set_pc(pc.wrapping_add(4));
            c.exit();
            c.a.bind(masked);
            return Some(false);
        }
        reg::NZCV => {
            if l {
                c.a.load(false, RAX, RBX, nzcv_off());
                c.a.shift_imm(Shift::Shl, false, RAX, 28);
                c.st(RAX, rt, true);
            } else {
                c.ld(RAX, rt, false);
                c.a.shift_imm(Shift::Shr, false, RAX, 28);
                c.a.store(false, RBX, nzcv_off(), RAX);
            }
            return Some(false);
        }
        _ => return interp_read(c),
    } as i32;
    if l {
        c.a.load(true, RAX, RBX, field);
        c.st(RAX, rt, true);
    } else {
        if r == reg::SP_EL0 && c.sp_off == offset_of!(Cpu, sp_el0) as i32 {
            return None; // writing the SP in use
        }
        c.ld(RAX, rt, true);
        if r == reg::FPSR {
            c.a.alu_imm(Alu::And, false, RAX, 0xF800_009Fu32 as i32);
            // Host flags left by earlier native FP operations must not
            // come back after FPSR is cleared.
            if c.mx_clean {
                c.a.ldmxcsr(RBX, off(offset_of!(Cpu, mxcsr_default)));
            }
        }
        c.a.store(true, RBX, field, RAX);
    }
    Some(false)
}

fn dp_reg(c: &mut Ctx, i: u32) -> Option<()> {
    let sf = bit(i, 31) == 1;
    let rd = bits(i, 4, 0);
    let rn = bits(i, 9, 5);
    let rm = bits(i, 20, 16);
    let shifts = [Shift::Shl, Shift::Shr, Shift::Sar, Shift::Ror];
    if bit(i, 28) == 0 {
        if bit(i, 24) == 0 {
            // Logical (shifted register).
            let imm6 = bits(i, 15, 10);
            if !sf && imm6 > 31 {
                return None;
            }
            let opc = bits(i, 30, 29);
            c.ld(RAX, rn, sf);
            c.ld(RCX, rm, sf);
            c.a.shift_imm(shifts[bits(i, 23, 22) as usize], sf, RCX, imm6 as u8);
            if bit(i, 21) == 1 {
                c.a.not(sf, RCX);
            }
            c.a.alu(
                match opc {
                    0 | 3 => Alu::And,
                    1 => Alu::Or,
                    _ => Alu::Xor,
                },
                sf,
                RAX,
                RCX,
            );
            if opc == 3 {
                c.a.test(sf, RAX, RAX);
                c.flags_logic();
            }
            c.st(RAX, rd, sf);
            return Some(());
        }
        if bit(i, 21) == 0 {
            // Add/subtract (shifted register).
            let st = bits(i, 23, 22);
            let imm6 = bits(i, 15, 10);
            if st == 3 || (!sf && imm6 > 31) {
                return None;
            }
            let sub = bit(i, 30) == 1;
            c.ld(RAX, rn, sf);
            c.ld(RCX, rm, sf);
            c.a.shift_imm(shifts[st as usize], sf, RCX, imm6 as u8);
            c.a.alu(if sub { Alu::Sub } else { Alu::Add }, sf, RAX, RCX);
            if bit(i, 29) == 1 {
                c.flags_arith(sub);
            }
            c.st(RAX, rd, sf);
            return Some(());
        }
        // Add/subtract (extended register).
        let imm3 = bits(i, 12, 10);
        if imm3 > 4 || bits(i, 23, 22) != 0 {
            return None;
        }
        let sub = bit(i, 30) == 1;
        let s = bit(i, 29) == 1;
        let option = bits(i, 15, 13);
        c.ld_sp(RAX, rn, sf);
        c.ld(RCX, rm, true);
        match option {
            0 => c.a.extend(false, 8, true, RCX, RCX),
            1 => c.a.extend(false, 16, true, RCX, RCX),
            2 => c.a.mov(false, RCX, RCX),
            4 => c.a.extend(true, 8, true, RCX, RCX),
            5 => c.a.extend(true, 16, true, RCX, RCX),
            6 => c.a.extend(true, 32, true, RCX, RCX),
            _ => {}
        }
        c.a.shift_imm(Shift::Shl, true, RCX, imm3 as u8);
        c.a.alu(if sub { Alu::Sub } else { Alu::Add }, sf, RAX, RCX);
        if s {
            c.flags_arith(sub);
            c.st(RAX, rd, sf);
        } else {
            c.st_sp(RAX, rd, sf);
        }
        return Some(());
    }
    match bits(i, 24, 21) {
        0b0000 if bits(i, 15, 10) == 0 => {
            // ADC / ADCS / SBC / SBCS: the carry in comes from NZCV.C (bit
            // 1). SBC is Rn + NOT(Rm) + C, x86's sbb with the carry
            // complemented.
            let sub = bit(i, 30) == 1;
            c.ld(RAX, rn, sf);
            c.ld(RCX, rm, sf);
            c.a.load(false, RDX, RBX, nzcv_off());
            c.a.bt_imm(false, RDX, 1);
            if sub {
                c.a.cmc();
            }
            c.a.alu(if sub { Alu::Sbb } else { Alu::Adc }, sf, RAX, RCX);
            if bit(i, 29) == 1 {
                c.flags_arith(sub);
            }
            c.st(RAX, rd, sf);
        }
        0b0010 => {
            // CCMN / CCMP
            if bit(i, 29) == 0 || bit(i, 10) != 0 || bit(i, 4) != 0 {
                return None;
            }
            c.test_cond(bits(i, 15, 12));
            let skip = c.a.jcc(CC_AE);
            c.ld(RAX, rn, sf);
            if bit(i, 11) == 1 {
                c.a.mov_imm(RCX, u64::from(rm));
            } else {
                c.ld(RCX, rm, sf);
            }
            let sub = bit(i, 30) == 1;
            c.a.alu(if sub { Alu::Cmp } else { Alu::Add }, sf, RAX, RCX);
            c.flags_arith(sub);
            let done = c.a.jmp();
            c.a.bind(skip);
            c.a.store_imm32(RBX, nzcv_off(), bits(i, 3, 0));
            c.a.bind(done);
        }
        0b0100 => {
            // CSEL / CSINC / CSINV / CSNEG
            if bit(i, 29) != 0 || bit(i, 11) != 0 {
                return None;
            }
            c.ld(RAX, rn, sf);
            c.ld(RCX, rm, sf);
            match (bit(i, 30), bit(i, 10)) {
                (0, 0) => {}
                (0, 1) => c.a.alu_imm(Alu::Add, sf, RCX, 1),
                (1, 0) => c.a.not(sf, RCX),
                _ => c.a.neg(sf, RCX),
            }
            c.test_cond(bits(i, 15, 12));
            c.a.cmov(CC_AE, sf, RAX, RCX);
            c.st(RAX, rd, sf);
        }
        0b0110 if bit(i, 30) == 0 && matches!(bits(i, 15, 10), 2 | 3) => {
            // UDIV / SDIV: x/0 = 0, and INT_MIN / -1 = INT_MIN.
            let signed = bits(i, 15, 10) == 3;
            c.ld(RAX, rn, sf);
            c.ld(RCX, rm, sf);
            c.a.test(sf, RCX, RCX);
            let zero = c.a.jcc(CC_E);
            let mut ovf = None;
            if signed {
                c.a.alu_imm(Alu::Cmp, sf, RCX, -1);
                let not_m1 = c.a.jcc(CC_NE);
                c.a.neg(sf, RAX); // INT_MIN stays INT_MIN
                ovf = Some(c.a.jmp());
                c.a.bind(not_m1);
                c.a.sign_extend_rax(sf);
            } else {
                c.a.alu(Alu::Xor, false, RDX, RDX);
            }
            c.a.div(signed, sf, RCX);
            let done = c.a.jmp();
            c.a.bind(zero);
            c.a.alu(Alu::Xor, false, RAX, RAX);
            c.a.bind(done);
            if let Some(f) = ovf {
                c.a.bind(f);
            }
            c.st(RAX, rd, sf);
        }
        0b0110 if bit(i, 30) == 0 => {
            // LSLV / LSRV / ASRV / RORV (x86 masks the count the same way).
            let op = match bits(i, 15, 10) {
                0b001000 => Shift::Shl,
                0b001001 => Shift::Shr,
                0b001010 => Shift::Sar,
                0b001011 => Shift::Ror,
                _ => return None,
            };
            c.ld(RAX, rn, sf);
            c.ld(RCX, rm, sf);
            c.a.shift_cl(op, sf, RAX);
            c.st(RAX, rd, sf);
        }
        0b0110 => {
            // REV (whole register): bswap.
            if bits(i, 20, 16) != 0 || bit(i, 29) != 0 {
                return None;
            }
            c.ld(RAX, rn, sf);
            match (bits(i, 15, 10), sf) {
                (3, true) | (2, false) => c.a.bswap(sf, RAX),
                (2, true) => {
                    // REV32: bytes reversed in each word.
                    c.a.bswap(true, RAX);
                    c.a.shift_imm(Shift::Ror, true, RAX, 32);
                }
                (1, _) => {
                    // REV16: bytes swapped in each halfword.
                    c.a.mov(sf, RCX, RAX);
                    c.a.shift_imm(Shift::Shr, sf, RAX, 8);
                    c.a.shift_imm(Shift::Shl, sf, RCX, 8);
                    c.a.mov_imm(RDX, 0x00FF_00FF_00FF_00FF);
                    c.a.alu(Alu::And, sf, RAX, RDX);
                    c.a.not(sf, RDX);
                    c.a.alu(Alu::And, sf, RCX, RDX);
                    c.a.alu(Alu::Or, sf, RAX, RCX);
                }
                (0, _) => {
                    // RBIT: swap bits, then pairs, then nibbles; then bytes.
                    for (k, m) in [
                        (1u8, 0x5555_5555_5555_5555u64),
                        (2, 0x3333_3333_3333_3333),
                        (4, 0x0F0F_0F0F_0F0F_0F0F),
                    ] {
                        c.a.mov(sf, RCX, RAX);
                        c.a.shift_imm(Shift::Shr, sf, RCX, k);
                        c.a.mov_imm(RDX, m);
                        c.a.alu(Alu::And, sf, RCX, RDX);
                        c.a.alu(Alu::And, sf, RAX, RDX);
                        c.a.shift_imm(Shift::Shl, sf, RAX, k);
                        c.a.alu(Alu::Or, sf, RAX, RCX);
                    }
                    c.a.bswap(sf, RAX);
                }
                (5, _) => {
                    // CLS: CLZ of x ^ (x >> 1, arithmetic), less one.
                    c.a.mov(sf, RCX, RAX);
                    c.a.shift_imm(Shift::Sar, sf, RCX, 1);
                    c.a.alu(Alu::Xor, sf, RAX, RCX);
                    c.a.mov_imm(RCX, if sf { 127 } else { 63 });
                    c.a.bsr(sf, RAX, RAX);
                    c.a.cmov(CC_E, sf, RAX, RCX);
                    c.a.alu_imm(Alu::Xor, sf, RAX, if sf { 63 } else { 31 });
                    c.a.alu_imm(Alu::Sub, sf, RAX, 1);
                }
                (4, _) => {
                    // CLZ: bsr gives the top set bit; zero gives the size.
                    c.a.mov_imm(RCX, if sf { 127 } else { 63 });
                    c.a.bsr(sf, RAX, RAX);
                    c.a.cmov(CC_E, sf, RAX, RCX);
                    c.a.alu_imm(Alu::Xor, sf, RAX, if sf { 63 } else { 31 });
                }
                _ => return None,
            }
            c.st(RAX, rd, sf);
        }
        op if op & 8 == 8 => {
            let ra = bits(i, 14, 10);
            let o0 = bit(i, 15);
            if bits(i, 30, 29) != 0 {
                return None; // unallocated: the interpreter makes it UNDEFINED
            }
            match (bits(i, 23, 21), o0) {
                (0, _) => {
                    c.ld(RAX, rn, sf);
                    c.ld(RCX, rm, sf);
                    c.a.imul(sf, RAX, RCX);
                    c.ld(RCX, ra, sf);
                    if o0 == 0 {
                        c.a.alu(Alu::Add, sf, RAX, RCX);
                    } else {
                        c.a.alu(Alu::Sub, sf, RCX, RAX);
                        c.a.mov(sf, RAX, RCX);
                    }
                    c.st(RAX, rd, sf);
                }
                (1, _) | (5, _) if sf => {
                    // SMADDL/SMSUBL, UMADDL/UMSUBL
                    let signed = bits(i, 23, 21) == 1;
                    c.ld(RAX, rn, false);
                    c.ld(RCX, rm, false);
                    if signed {
                        c.a.extend(true, 32, true, RAX, RAX);
                        c.a.extend(true, 32, true, RCX, RCX);
                    }
                    c.a.imul(true, RAX, RCX);
                    c.ld(RCX, ra, true);
                    if o0 == 0 {
                        c.a.alu(Alu::Add, true, RAX, RCX);
                    } else {
                        c.a.alu(Alu::Sub, true, RCX, RAX);
                        c.a.mov(true, RAX, RCX);
                    }
                    c.st(RAX, rd, true);
                }
                (2, 0) | (6, 0) if sf => {
                    // SMULH / UMULH
                    c.ld(RAX, rn, true);
                    c.ld(RCX, rm, true);
                    c.a.mul_wide(bits(i, 23, 21) == 2, RCX);
                    c.st(RDX, rd, true);
                }
                _ => return None,
            }
        }
        _ => return None,
    }
    Some(())
}

fn load_store(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    if bit(i, 26) == 1 {
        return simd_load_store(c, i, pc);
    }
    let rt = bits(i, 4, 0);
    let rn = bits(i, 9, 5);
    if bits(i, 29, 24) == 0b001000 {
        return exclusive(c, i, pc);
    }
    if bits(i, 29, 27) == 0b101 {
        return pair(c, i, pc);
    }
    if bits(i, 29, 27) == 0b011 && bit(i, 24) == 0 {
        // LDR (literal): a load from pc + imm19 * 4.
        let addr = pc.wrapping_add(sext(u64::from(bits(i, 23, 5)) << 2, 21));
        let (size, signed) = match bits(i, 31, 30) {
            0 => (2, false),
            1 => (3, false),
            2 => (2, true),       // LDRSW
            _ => return Some(()), // PRFM (literal)
        };
        c.a.mov_imm(RAX, addr);
        c.emit_load(size, pc);
        if size == 2 {
            // (signed, from bits, to 64 bits)
            c.a.extend(signed, 32, true, RAX, RAX);
        }
        c.st(RAX, rt, true);
        return Some(());
    }
    if bits(i, 29, 27) != 0b111 {
        return None;
    }
    if bit(i, 24) == 0 && bit(i, 21) == 1 && bits(i, 11, 10) == 0 {
        return atomic(c, i, pc);
    }
    let size = bits(i, 31, 30);
    let opc = bits(i, 23, 22);
    if opc == 2 && size == 3 {
        // PRFM (scaled immediate, register offset) and PRFUM. The same
        // bits with bit 21 set and bits 11:10 clear are LSE atomics.
        let prfm = bit(i, 24) == 1
            || (bit(i, 21) == 0 && bits(i, 11, 10) == 0)
            || (bit(i, 21) == 1 && bits(i, 11, 10) == 2);
        return if prfm {
            Some(()) // PRFM: nothing to do
        } else {
            None
        };
    }
    if opc == 3 && size >= 2 {
        return None;
    }
    // Address in RAX; written-back base in R12.
    let mut writeback = false;
    if bit(i, 24) == 1 {
        c.ld_sp(RAX, rn, true);
        c.a.alu_imm(Alu::Add, true, RAX, (bits(i, 21, 10) << size) as i32);
    } else if bit(i, 21) == 0 {
        let imm = sext(u64::from(bits(i, 20, 12)), 9) as i32;
        c.ld_sp(RAX, rn, true);
        match bits(i, 11, 10) {
            0 => c.a.alu_imm(Alu::Add, true, RAX, imm),
            1 => {
                c.a.mov(true, R12, RAX);
                c.a.alu_imm(Alu::Add, true, R12, imm);
                writeback = true;
            }
            3 => {
                c.a.alu_imm(Alu::Add, true, RAX, imm);
                c.a.mov(true, R12, RAX);
                writeback = true;
            }
            _ => return None, // LDTR/STTR
        }
    } else if bits(i, 11, 10) == 2 {
        let option = bits(i, 15, 13);
        if option & 2 == 0 {
            return None;
        }
        c.ld_sp(RAX, rn, true);
        c.ld(RCX, bits(i, 20, 16), true);
        match option {
            2 => c.a.mov(false, RCX, RCX),
            6 => c.a.extend(true, 32, true, RCX, RCX),
            _ => {}
        }
        if bit(i, 12) == 1 {
            c.a.shift_imm(Shift::Shl, true, RCX, size as u8);
        }
        c.a.alu(Alu::Add, true, RAX, RCX);
    } else {
        return None;
    }
    if opc == 0 {
        c.emit_store(rt, size, pc);
    } else {
        c.emit_load(size, pc);
        let bits_ = 8u32 << size;
        let sf = match opc {
            1 => true,
            2 => {
                c.a.extend(true, bits_, true, RAX, RAX);
                true
            }
            _ => {
                c.a.extend(true, bits_, false, RAX, RAX);
                false
            }
        };
        c.st(RAX, rt, sf);
    }
    if writeback {
        c.st_sp(R12, rn, true);
    }
    Some(())
}

fn pair(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let opc = bits(i, 31, 30);
    let l = bit(i, 22) == 1;
    let (size, signed) = match (opc, l) {
        (0, _) => (2u32, false),
        (1, true) => (2, true),
        (2, _) => (3, false),
        _ => return None,
    };
    let rt = bits(i, 4, 0);
    let rt2 = bits(i, 14, 10);
    let rn = bits(i, 9, 5);
    let bytes = 1i32 << size;
    let off = (sext(u64::from(bits(i, 21, 15)), 7) as i32) * bytes;
    let kind = bits(i, 24, 23);
    // R12: the address of the first element.
    c.ld_sp(R12, rn, true);
    if kind != 1 {
        c.a.alu_imm(Alu::Add, true, R12, off);
    }
    if l {
        c.a.mov(true, RAX, R12);
        c.emit_load(size, pc);
        c.a.mov(true, R13, RAX);
        c.a.mov(true, RAX, R12);
        c.a.alu_imm(Alu::Add, true, RAX, bytes);
        c.emit_load(size, pc);
        if signed {
            c.a.extend(true, 32, true, R13, R13);
            c.a.extend(true, 32, true, RAX, RAX);
        }
        c.st(R13, rt, true);
        c.st(RAX, rt2, true);
    } else {
        for (k, r) in [rt, rt2].into_iter().enumerate() {
            c.a.mov(true, RAX, R12);
            if k == 1 {
                c.a.alu_imm(Alu::Add, true, RAX, bytes);
            }
            c.emit_store(r, size, pc);
        }
    }
    match kind {
        1 => {
            c.a.alu_imm(Alu::Add, true, R12, off);
            c.st_sp(R12, rn, true);
        }
        3 => c.st_sp(R12, rn, true),
        _ => {}
    }
    Some(())
}

/// Load/store exclusive, load-acquire/store-release and CAS. Pairs (and
/// CASP) go to the interpreter.
fn exclusive(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let size = bits(i, 31, 30);
    let bytes = 1u32 << size;
    let o2 = bit(i, 23);
    let l = bit(i, 22) == 1;
    let o1 = bit(i, 21);
    let rs = bits(i, 20, 16);
    let rt2 = bits(i, 14, 10);
    let rn = bits(i, 9, 5);
    let rt = bits(i, 4, 0);
    match (o2, o1) {
        (0, 0) => {
            let excl_pa = off(offset_of!(Cpu, excl_pa));
            let excl_size = off(offset_of!(Cpu, excl_size));
            let excl_val = off(offset_of!(Cpu, excl_val));
            c.ld_sp(RAX, rn, true);
            let mut slow: Vec<Fixup> = c.check_aligned(bytes).into_iter().collect();
            if l {
                // LDXR/LDAXR: load and arm the monitor.
                slow.extend(c.fast_lookup(0, bytes));
                c.a.load_sized(bytes, RDX, RAX);
                c.a.mov_imm(RCX, c.ram_host);
                c.a.alu(Alu::Sub, true, RAX, RCX);
                c.a.store(true, RBX, excl_pa, RAX);
                c.a.mov_imm(RCX, u64::from(bytes));
                c.a.store(true, RBX, excl_size, RCX);
                c.a.store(true, RBX, excl_val, RDX);
                c.a.alu(Alu::Xor, false, RCX, RCX);
                c.a.store(true, RBX, excl_val + 8, RCX);
                c.st(RDX, rt, true);
            } else {
                // STXR/STLXR: compare-and-swap against the monitor.
                slow.extend(c.fast_lookup(8, bytes));
                c.a.mov(true, R9, RAX);
                c.a.mov_imm(RCX, c.ram_host);
                c.a.alu(Alu::Sub, true, RAX, RCX);
                c.a.cmp_mem(RAX, RBX, excl_pa);
                let wrong_pa = c.a.jcc(CC_NE);
                c.a.load(true, RCX, RBX, excl_size);
                c.a.alu_imm(Alu::Cmp, true, RCX, bytes as i32);
                let wrong_size = c.a.jcc(CC_NE);
                c.a.load(true, RAX, RBX, excl_val);
                c.ld(RDX, rt, true);
                c.a.lock_cmpxchg(bytes, R9, RDX);
                c.a.setcc(CC_NE, R8);
                c.a.extend(false, 8, false, R8, R8);
                let stored = c.a.jmp();
                c.a.bind(wrong_pa);
                c.a.bind(wrong_size);
                c.a.mov_imm(R8, 1);
                c.a.bind(stored);
                c.a.alu(Alu::Xor, false, RCX, RCX);
                c.a.store(true, RBX, excl_size, RCX);
                c.st(R8, rs, false);
            }
            c.slow_path(slow, pc, i);
            Some(())
        }
        (1, 0) => {
            // LDAR/STLR (and the LO forms): x86 loads acquire and stores
            // release by themselves; a store-release is followed by a
            // fence so a later load-acquire can't pass it.
            c.ld_sp(RAX, rn, true);
            if l {
                c.emit_load(size, pc);
                c.st(RAX, rt, size == 3);
            } else {
                c.emit_store(rt, size, pc);
                if c.smp {
                    c.a.mfence();
                }
            }
            Some(())
        }
        (0, 1) if size == 3 => {
            // LDXP/LDAXP and STXP/STLXP of two X registers (the 128-bit
            // atomics Windows uses): a 16-byte monitor, and the store a
            // lock cmpxchg16b against the value loaded.
            let excl_pa = off(offset_of!(Cpu, excl_pa));
            let excl_size = off(offset_of!(Cpu, excl_size));
            let excl_val = off(offset_of!(Cpu, excl_val));
            c.ld_sp(RAX, rn, true);
            let mut slow: Vec<Fixup> = c.check_aligned(16).into_iter().collect();
            if l {
                slow.extend(c.fast_lookup(0, 16));
                c.a.load(true, RDX, RAX, 0);
                c.a.load(true, R8, RAX, 8);
                c.a.mov_imm(RCX, c.ram_host);
                c.a.alu(Alu::Sub, true, RAX, RCX);
                c.a.store(true, RBX, excl_pa, RAX);
                c.a.mov_imm(RCX, 16);
                c.a.store(true, RBX, excl_size, RCX);
                c.a.store(true, RBX, excl_val, RDX);
                c.a.store(true, RBX, excl_val + 8, R8);
                c.st(RDX, rt, true);
                c.st(R8, rt2, true);
            } else {
                slow.extend(c.fast_lookup(8, 16));
                c.a.mov(true, R9, RAX);
                c.a.mov_imm(RCX, c.ram_host);
                c.a.alu(Alu::Sub, true, RAX, RCX);
                c.a.cmp_mem(RAX, RBX, excl_pa);
                let wrong_pa = c.a.jcc(CC_NE);
                c.a.load(true, RCX, RBX, excl_size);
                c.a.alu_imm(Alu::Cmp, true, RCX, 16);
                let wrong_size = c.a.jcc(CC_NE);
                c.ld(R10, rt, true);
                c.ld(RCX, rt2, true);
                c.a.load(true, RAX, RBX, excl_val);
                c.a.load(true, RDX, RBX, excl_val + 8);
                c.a.push(RBX);
                c.a.mov(true, RBX, R10);
                c.a.lock_cmpxchg16b_r9();
                c.a.pop(RBX);
                c.a.setcc(CC_NE, R8);
                c.a.extend(false, 8, false, R8, R8);
                let stored = c.a.jmp();
                c.a.bind(wrong_pa);
                c.a.bind(wrong_size);
                c.a.mov_imm(R8, 1);
                c.a.bind(stored);
                c.a.alu(Alu::Xor, false, RCX, RCX);
                c.a.store(true, RBX, excl_size, RCX);
                c.st(R8, rs, false);
            }
            c.slow_path(slow, pc, i);
            Some(())
        }
        (1, 1) if rt2 == 31 => {
            // CAS: lock cmpxchg; Rs gets the old value.
            c.ld_sp(RAX, rn, true);
            let mut slow: Vec<Fixup> = c.check_aligned(bytes).into_iter().collect();
            slow.extend(c.fast_lookup(8, bytes));
            c.a.mov(true, R9, RAX);
            c.ld(RAX, rs, true);
            c.ld(RDX, rt, true);
            c.a.lock_cmpxchg(bytes, R9, RDX);
            if bytes < 4 {
                c.a.extend(false, 8 * bytes, false, RAX, RAX);
            }
            c.st(RAX, rs, size == 3);
            c.slow_path(slow, pc, i);
            Some(())
        }
        _ => None,
    }
}

/// LSE atomic memory operations (LDADD, LDCLR, LDEOR, LDSET, LD[SU]MAX,
/// LD[SU]MIN, SWP, and the ST aliases), and LDAPR.
fn atomic(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let size = bits(i, 31, 30);
    let bytes = 1u32 << size;
    let width = 8 * bytes;
    let rs = bits(i, 20, 16);
    let rn = bits(i, 9, 5);
    let rt = bits(i, 4, 0);
    let o3 = bit(i, 15);
    let opc = bits(i, 14, 12);
    if o3 == 1 && opc == 4 && rs == 31 {
        // LDAPR
        c.ld_sp(RAX, rn, true);
        c.emit_load(size, pc);
        c.st(RAX, rt, size == 3);
        return Some(());
    }
    if o3 == 1 && opc != 0 {
        return None;
    }
    c.ld_sp(RAX, rn, true);
    let mut slow: Vec<Fixup> = c.check_aligned(bytes).into_iter().collect();
    slow.extend(c.fast_lookup(8, bytes));
    c.a.mov(true, R9, RAX);
    match (o3, opc) {
        (1, 0) => {
            // SWP
            c.ld(RAX, rs, true);
            c.a.xchg_mem(bytes, R9, RAX);
        }
        (0, 0) => {
            // LDADD
            c.ld(RAX, rs, true);
            c.a.lock_xadd(bytes, R9, RAX);
        }
        _ => {
            // Compare-and-swap loop: RAX old, RDX new, R10 the operand.
            c.ld(R10, rs, true);
            c.a.load_sized(bytes, RAX, R9);
            let top = c.a.buf.len();
            c.a.mov(true, RDX, RAX);
            match opc {
                1 => {
                    c.a.mov(true, R11, R10);
                    c.a.not(true, R11);
                    c.a.alu(Alu::And, true, RDX, R11);
                }
                2 => c.a.alu(Alu::Xor, true, RDX, R10),
                3 => c.a.alu(Alu::Or, true, RDX, R10),
                _ => {
                    let signed = opc < 6;
                    c.a.mov(true, R11, RAX);
                    c.a.mov(true, RCX, R10);
                    if width < 64 {
                        c.a.extend(signed, width, true, R11, R11);
                        c.a.extend(signed, width, true, RCX, RCX);
                    }
                    c.a.alu(Alu::Cmp, true, R11, RCX);
                    // Take the operand when it wins.
                    let cc = match opc {
                        4 => CC_L, // SMAX: old < operand
                        5 => CC_G, // SMIN: old > operand
                        6 => CC_B, // UMAX
                        _ => CC_A, // UMIN
                    };
                    c.a.cmov(cc, true, RDX, R10);
                }
            }
            c.a.lock_cmpxchg(bytes, R9, RDX);
            let retry = c.a.jcc(CC_NE);
            c.a.bind_to(retry, top);
        }
    }
    if bytes < 4 {
        c.a.extend(false, width, false, RAX, RAX);
    }
    c.st(RAX, rt, size == 3);
    c.slow_path(slow, pc, i);
    Some(())
}

/// FP/SIMD register loads and stores (B, H, S, D, Q; pairs of S, D, Q):
/// moved through general registers.
fn simd_load_store(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    if bits(i, 31, 31) == 0 && bits(i, 29, 25) == 0b00110 {
        return neon::ld1_st1(c, i, pc);
    }
    let rt = bits(i, 4, 0);
    let rn = bits(i, 9, 5);
    let pair = bits(i, 29, 27) == 0b101;
    let (bytes, count, load, offset, wb_kind) = if pair {
        let bytes = match bits(i, 31, 30) {
            0 => 4u32,
            1 => 8,
            2 => 16,
            _ => return None,
        };
        let off = (sext(u64::from(bits(i, 21, 15)), 7) as i64) * i64::from(bytes);
        (bytes, 2, bit(i, 22) == 1, off, bits(i, 24, 23))
    } else if bits(i, 29, 27) == 0b111 {
        let size = bits(i, 31, 30);
        let bytes = match (bit(i, 23), size) {
            (0, s) => 1u32 << s,
            (1, 0) => 16,
            _ => return None,
        };
        let load = bit(i, 22) == 1;
        if bit(i, 24) == 1 {
            let off = i64::from(bits(i, 21, 10)) * i64::from(bytes);
            (bytes, 1, load, off, 2)
        } else if bit(i, 21) == 0 {
            let imm = sext(u64::from(bits(i, 20, 12)), 9) as i64;
            match bits(i, 11, 10) {
                0 => (bytes, 1, load, imm, 2),
                1 => (bytes, 1, load, imm, 1),
                3 => (bytes, 1, load, imm, 3),
                _ => return None,
            }
        } else if bits(i, 11, 10) == 2 && bits(i, 15, 13) & 2 != 0 {
            (bytes, 1, load, 0, 4) // register offset
        } else {
            return None;
        }
    } else {
        return None;
    };
    let rt2 = if pair { bits(i, 14, 10) } else { rt };
    let total = bytes * count;
    let mut slow = vec![c.fp_enabled()];
    // R12: the address (post-index: the base).
    c.ld_sp(R12, rn, true);
    if wb_kind == 4 {
        // Xn + (extended Xm, scaled when S is set).
        c.ld(RCX, bits(i, 20, 16), true);
        match bits(i, 15, 13) {
            2 => c.a.mov(false, RCX, RCX),
            6 => c.a.extend(true, 32, true, RCX, RCX),
            _ => {}
        }
        if bit(i, 12) == 1 {
            c.a.shift_imm(Shift::Shl, true, RCX, bytes.trailing_zeros() as u8);
        }
        c.a.alu(Alu::Add, true, R12, RCX);
    } else if wb_kind != 1 {
        c.a.alu_imm(Alu::Add, true, R12, offset as i32);
    }
    c.a.mov(true, RAX, R12);
    slow.extend(c.fast_lookup(if load { 0 } else { 8 }, total));
    // RAX: host address of the first element.
    for (k, r) in [rt, rt2].into_iter().take(count as usize).enumerate() {
        let at = (k as u32 * bytes) as i32;
        let voff = v_off(r);
        if load {
            if bytes == 16 {
                c.a.load(true, RDX, RAX, at);
                c.a.load(true, RCX, RAX, at + 8);
                c.a.store(true, RBX, voff, RDX);
                c.a.store(true, RBX, voff + 8, RCX);
            } else {
                if at != 0 {
                    c.a.alu_imm(Alu::Add, true, RAX, at);
                }
                c.a.load_sized(bytes, RDX, RAX);
                if at != 0 {
                    c.a.alu_imm(Alu::Sub, true, RAX, at);
                }
                c.a.store(true, RBX, voff, RDX);
                c.a.alu(Alu::Xor, false, RDX, RDX);
                c.a.store(true, RBX, voff + 8, RDX);
            }
        } else if bytes == 16 {
            c.a.load(true, RDX, RBX, voff);
            c.a.store(true, RAX, at, RDX);
            c.a.load(true, RDX, RBX, voff + 8);
            c.a.store(true, RAX, at + 8, RDX);
        } else {
            c.a.load(true, RDX, RBX, voff);
            if at != 0 {
                c.a.alu_imm(Alu::Add, true, RAX, at);
            }
            c.a.store_sized(bytes, RAX, RDX);
            if at != 0 {
                c.a.alu_imm(Alu::Sub, true, RAX, at);
            }
        }
    }
    match wb_kind {
        1 => {
            c.a.alu_imm(Alu::Add, true, R12, offset as i32);
            c.st_sp(R12, rn, true);
        }
        3 => c.st_sp(R12, rn, true),
        _ => {}
    }
    c.slow_path(slow, pc, i);
    Some(())
}

/// The default NaN, and the smallest normal magnitude.
fn fp_consts(double: bool) -> (u64, u64) {
    if double {
        (0x7FF8_0000_0000_0000, 0x0010_0000_0000_0000)
    } else {
        (0x7FC0_0000, 0x0080_0000)
    }
}

/// Finishes an arithmetic result in xmm0: a NaN from non-NaN inputs
/// becomes ARM's default NaN (x86's has the sign set); a result that is
/// exactly the smallest normal number goes to the interpreter (ARM sees
/// underflow before rounding, x86 after); the exception flags go to FPSR;
/// V[d] gets the result (negated for FNMUL).
fn fp_finish(c: &mut Ctx, slow: &mut Vec<Fixup>, d: u32, double: bool, negate: bool) {
    let (dnan, min_normal) = fp_consts(double);
    c.a.movq_from_xmm(RAX, 0);
    if !double {
        c.a.mov(false, RAX, RAX);
    }
    c.a.fp_cmp(double, false, 0, 0);
    let ordered = c.a.jcc(CC_NP);
    c.a.mov_imm(RAX, dnan);
    c.a.bind(ordered);
    c.a.mov(true, RCX, RAX);
    if double {
        c.a.shift_imm(Shift::Shl, true, RCX, 1);
        c.a.shift_imm(Shift::Shr, true, RCX, 1);
    } else {
        c.a.alu_imm(Alu::And, false, RCX, 0x7FFF_FFFF);
    }
    c.a.mov_imm(RDX, min_normal);
    c.a.alu(Alu::Cmp, true, RCX, RDX);
    slow.push(c.a.jcc(CC_E));
    if negate {
        c.a.mov_imm(RCX, if double { 1 << 63 } else { 1 << 31 });
        c.a.alu(Alu::Xor, true, RAX, RCX);
    }
    c.fp_flags();
    c.set_v(d);
}

/// Scalar floating-point (single and double precision): arithmetic,
/// square root, fused multiply-add (on hosts with FMA3), comparisons,
/// conversions, moves and selects, on SSE. Inputs that are NaNs, and
/// non-default FPCR settings, go to the interpreter.
fn fp(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    // Bit 31 is sf in the integer conversions (64-bit general registers):
    // only those have it set.
    let conversion = bits(i, 28, 24) == 0b11110 && bit(i, 21) == 1 && bits(i, 15, 10) == 0;
    if (bit(i, 31) != 0 && !conversion) || bit(i, 30) != 0 || bit(i, 29) != 0 {
        return None;
    }
    let double = match bits(i, 23, 22) {
        0 => false,
        1 => true,
        _ => return None,
    };
    let rd = bits(i, 4, 0);
    let rn = bits(i, 9, 5);
    let rm = bits(i, 20, 16);
    let sign: u64 = if double { 1 << 63 } else { 1 << 31 };
    if bits(i, 28, 24) == 0b11111 {
        // FMADD, FMSUB, FNMADD, FNMSUB.
        if !c.fma {
            return None;
        }
        let ra = bits(i, 14, 10);
        let op = match (bit(i, 21), bit(i, 15)) {
            (0, 0) => 0xB9, // a + n*m
            (0, 1) => 0xBD, // a - n*m
            (1, 0) => 0xBF, // -a - n*m
            _ => 0xBB,      // -a + n*m
        };
        let mut slow = vec![c.fp_enabled(), c.fpcr_default()];
        c.a.movs_load(double, 0, RBX, v_off(ra));
        c.a.movs_load(double, 1, RBX, v_off(rn));
        c.a.movs_load(double, 2, RBX, v_off(rm));
        c.a.fp_cmp(double, false, 0, 1);
        slow.push(c.a.jcc(CC_P));
        c.a.fp_cmp(double, false, 2, 2);
        slow.push(c.a.jcc(CC_P));
        c.fp_begin();
        c.a.fma231(double, op, 0, 1, 2);
        fp_finish(c, &mut slow, rd, double, false);
        c.slow_path(slow, pc, i);
        return Some(());
    }
    if bits(i, 28, 24) != 0b11110 || bit(i, 21) != 1 {
        return None;
    }
    match bits(i, 11, 10) {
        0b10 => {
            // Two-source arithmetic.
            let (op, negate) = match bits(i, 15, 12) {
                0 => (0x59, false), // FMUL
                1 => (0x5E, false), // FDIV
                2 => (0x58, false), // FADD
                3 => (0x5C, false), // FSUB
                8 => (0x59, true),  // FNMUL
                _ => return None,
            };
            let mut slow = vec![c.fp_enabled(), c.fpcr_default()];
            c.a.movs_load(double, 0, RBX, v_off(rn));
            c.a.movs_load(double, 1, RBX, v_off(rm));
            c.a.fp_cmp(double, false, 0, 1);
            slow.push(c.a.jcc(CC_P));
            c.fp_begin();
            c.a.fp_op(double, op, 0, 1);
            fp_finish(c, &mut slow, rd, double, negate);
            c.slow_path(slow, pc, i);
            Some(())
        }
        0b11 => {
            // FCSEL
            let slow = vec![c.fp_enabled()];
            c.test_cond(bits(i, 15, 12));
            c.a.load(double, RAX, RBX, v_off(rn));
            c.a.load(double, RCX, RBX, v_off(rm));
            c.a.cmov(CC_AE, true, RAX, RCX);
            if !double {
                c.a.mov(false, RAX, RAX);
            }
            c.set_v(rd);
            c.slow_path(slow, pc, i);
            Some(())
        }
        0b01 => None, // FCCMP, FCCMPE
        _ => {
            if bits(i, 15, 10) == 0 {
                return fp_convert(c, i, pc, double);
            }
            if bits(i, 14, 10) == 0b10000 {
                let mut slow = vec![c.fp_enabled()];
                match bits(i, 20, 15) {
                    0..=2 => {
                        // FMOV, FABS, FNEG (no FP exceptions).
                        c.a.load(double, RAX, RBX, v_off(rn));
                        c.a.mov_imm(RCX, sign);
                        match bits(i, 20, 15) {
                            1 => {
                                c.a.not(true, RCX);
                                c.a.alu(Alu::And, true, RAX, RCX);
                            }
                            2 => c.a.alu(Alu::Xor, true, RAX, RCX),
                            _ => {}
                        }
                        if !double {
                            c.a.mov(false, RAX, RAX);
                        }
                        c.set_v(rd);
                    }
                    3..=5 => {
                        let opcode = bits(i, 20, 15);
                        // FCVT to single from double, or to double from single.
                        if (opcode == 4 && !double) || (opcode == 5 && double) {
                            return None;
                        }
                        slow.push(c.fpcr_default());
                        c.a.movs_load(double, 0, RBX, v_off(rn));
                        c.a.fp_cmp(double, false, 0, 0);
                        slow.push(c.a.jcc(CC_P));
                        c.fp_begin();
                        let (op, out_double) = match opcode {
                            3 => (0x51, double),
                            _ => (0x5A, !double),
                        };
                        c.a.fp_op(double, op, 0, 0);
                        fp_finish(c, &mut slow, rd, out_double, false);
                    }
                    _ => return None,
                }
                c.slow_path(slow, pc, i);
                return Some(());
            }
            if bits(i, 13, 10) == 0b1000 && bits(i, 15, 14) == 0 && bits(i, 2, 0) == 0 {
                // FCMP, FCMPE (with a register or with zero).
                let signal = bit(i, 4) == 1;
                let mut slow = vec![c.fp_enabled(), c.fpcr_default()];
                c.a.movs_load(double, 0, RBX, v_off(rn));
                if bit(i, 3) == 1 {
                    c.a.xmm_zero(1);
                } else {
                    c.a.movs_load(double, 1, RBX, v_off(rm));
                }
                c.fp_begin();
                c.a.fp_cmp(double, signal, 0, 1);
                // ZF PF CF -> N Z C V: unordered 0011, less 1000, equal
                // 0110, greater 0010.
                c.a.setcc(CC_B, R8);
                c.a.setcc(CC_P, R9);
                c.a.setcc(CC_E, R10);
                c.a.extend(false, 8, false, R8, R8);
                c.a.extend(false, 8, false, R9, R9);
                c.a.extend(false, 8, false, R10, R10);
                c.a.mov(false, RCX, R9);
                c.a.alu_imm(Alu::Xor, false, RCX, 1); // !PF
                c.a.mov(false, RAX, R8);
                c.a.alu(Alu::And, false, RAX, RCX); // N = CF & !PF
                c.a.alu(Alu::And, false, R10, RCX); // Z = ZF & !PF
                c.a.alu_imm(Alu::Xor, false, R8, 1);
                c.a.alu(Alu::Or, false, R8, R9); // C = !CF | PF
                c.a.mov(false, R11, R9); // V = PF
                c.a.mov(false, R9, R10);
                c.a.mov(false, R10, R8);
                c.a.mov(false, R8, RAX);
                c.pack_flags(true);
                c.fp_flags();
                c.slow_path(std::mem::take(&mut slow), pc, i);
                return Some(());
            }
            if bits(i, 12, 10) == 0b100 && bits(i, 9, 5) == 0 {
                // FMOV (immediate)
                let slow = vec![c.fp_enabled()];
                let v = crate::simd::vfp_expand(u64::from(bits(i, 20, 13)), double);
                c.a.mov_imm(RAX, v);
                c.set_v(rd);
                c.slow_path(slow, pc, i);
                return Some(());
            }
            None
        }
    }
}

/// Conversions between floating point and integers, and FMOV between
/// general and FP registers.
fn fp_convert(c: &mut Ctx, i: u32, pc: u64, double: bool) -> Option<()> {
    let sf = bit(i, 31) == 1;
    let rd = bits(i, 4, 0);
    let rn = bits(i, 9, 5);
    let mut slow = vec![c.fp_enabled()];
    match (bits(i, 20, 19), bits(i, 18, 16)) {
        (0, 6) | (0, 7) => {
            // FMOV between W and S, or X and D.
            if sf != double {
                return None;
            }
            if bits(i, 18, 16) == 6 {
                c.a.load(sf, RAX, RBX, v_off(rn));
                c.st(RAX, rd, sf);
            } else {
                c.ld(RAX, rn, sf);
                c.set_v(rd);
            }
        }
        (0, 2) | (0, 3) => {
            // SCVTF, UCVTF
            let unsigned = bits(i, 18, 16) == 3;
            slow.push(c.fpcr_default());
            c.ld(RCX, rn, sf);
            let wide = if unsigned {
                if sf {
                    c.a.test(true, RCX, RCX);
                    slow.push(c.a.jcc(CC_S));
                }
                true
            } else {
                sf
            };
            c.fp_begin();
            c.a.xmm_zero(0);
            c.a.cvt_int_to_fp(double, wide, 0, RCX);
            c.a.movq_from_xmm(RAX, 0);
            if !double {
                c.a.mov(false, RAX, RAX);
            }
            c.fp_flags();
            c.set_v(rd);
        }
        (3, 0) | (3, 1) => {
            // FCVTZS, FCVTZU: out-of-range values and NaNs (which x86
            // turns into its "integer indefinite") go to the interpreter,
            // which saturates.
            let unsigned = bits(i, 18, 16) == 1;
            slow.push(c.fpcr_default());
            c.a.movs_load(double, 0, RBX, v_off(rn));
            c.fp_begin();
            if unsigned {
                c.a.cvt_fp_to_int(double, true, RAX, 0);
                if sf {
                    c.a.test(true, RAX, RAX);
                    slow.push(c.a.jcc(CC_S));
                } else {
                    c.a.mov(true, RCX, RAX);
                    c.a.shift_imm(Shift::Shr, true, RCX, 32);
                    slow.push(c.a.jcc(CC_NE));
                }
            } else {
                c.a.cvt_fp_to_int(double, sf, RAX, 0);
                if sf {
                    c.a.mov_imm(RCX, 1 << 63);
                    c.a.alu(Alu::Cmp, true, RAX, RCX);
                } else {
                    c.a.alu_imm(Alu::Cmp, false, RAX, i32::MIN);
                }
                slow.push(c.a.jcc(CC_E));
            }
            c.fp_flags();
            c.st(RAX, rd, sf);
        }
        _ => return None,
    }
    c.slow_path(slow, pc, i);
    Some(())
}
