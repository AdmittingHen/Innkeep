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

struct Ctx {
    a: Asm,
    exits: Vec<Fixup>,
    sp_off: i32,
    el: u32,
    smp: bool,
    /// The virtual page of the block.
    page: u64,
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
        self.check_exit();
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
        self.check_exit();
        self.a.bind(done);
    }

    fn call_interp(&mut self, pc: u64, insn: u32) {
        self.a.mov_imm(A2, pc);
        self.a.mov_imm(A3, u64::from(insn));
        self.a.mov(true, A1, RBX);
        self.a.call_abs(super::interp as *const () as u64);
        self.check_exit();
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
        0b110 => {
            // SBFM / UBFM (BFM goes to the interpreter).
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
        return system(c, i);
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
fn system(c: &mut Ctx, i: u32) -> Option<bool> {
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
                    6 => None, // ISB: back to the dispatcher (code may have changed)
                    _ => None, // CLREX, SB
                };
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
    if op0 < 2 {
        return None;
    }
    let r = sysreg(op0, op1, crn, crm, op2);
    // Registers EL0 may touch; others only at EL1.
    let el0_ok = matches!(
        r,
        reg::TPIDR_EL0 | reg::TPIDRRO_EL0 | reg::NZCV | reg::FPCR | reg::FPSR
    );
    if c.el == 0 && !el0_ok && !(l && r == reg::TPIDRRO_EL0) {
        return None;
    }
    let field = match r {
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
        _ => return None,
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
        return None; // FP/SIMD
    }
    let rt = bits(i, 4, 0);
    let rn = bits(i, 9, 5);
    if bits(i, 29, 27) == 0b101 {
        return pair(c, i, pc);
    }
    if bits(i, 29, 27) != 0b111 {
        return None;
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
