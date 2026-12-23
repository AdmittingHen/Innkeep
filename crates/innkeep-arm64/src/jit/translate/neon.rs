// SPDX-License-Identifier: GPL-2.0-or-later
//! Advanced SIMD (NEON) vector instructions on SSE.
//!
//! The guest's V registers stay in the `Cpu` structure; each instruction
//! loads its operands into xmm0-xmm5, works on them and stores the result
//! (a 64-bit result clears the upper half, as on ARM). Floating point
//! follows the scalar rules: NaN inputs and results, results exactly at
//! the smallest normal magnitude, and non-default FPCR settings go to the
//! interpreter, so what is done here matches ARM bit for bit, flags
//! included. Instructions needing an SSE extension the host lacks, and
//! everything not listed here, also go to the interpreter.

use super::*;

const XA: u8 = 0;
const XB: u8 = 1;
const XC: u8 = 2;
const XT: u8 = 3;
const XU: u8 = 4;
const XK: u8 = 5;

// Packed opcodes (after the 0F escape).
const PAND: &[u8] = &[0xDB];
const PANDN: &[u8] = &[0xDF];
const POR: &[u8] = &[0xEB];
const PXOR: &[u8] = &[0xEF];
const PCMPEQ: [&[u8]; 4] = [&[0x74], &[0x75], &[0x76], &[0x38, 0x29]];
const PCMPGT: [&[u8]; 4] = [&[0x64], &[0x65], &[0x66], &[0x38, 0x37]];
const PADD: [&[u8]; 4] = [&[0xFC], &[0xFD], &[0xFE], &[0xD4]];
const PSUB: [&[u8]; 4] = [&[0xF8], &[0xF9], &[0xFA], &[0xFB]];

impl Ctx {
    /// Loads V[n] into xmm `x` (only the low half for 64-bit vectors,
    /// the rest cleared).
    fn vload(&mut self, x: u8, n: u32, q: bool) {
        if q {
            self.a.movdqu_load(x, RBX, v_off(n));
        } else {
            self.a.movq_load(x, RBX, v_off(n));
        }
    }

    /// Stores xmm `x` to V[d], clearing the upper half for 64-bit vectors.
    fn vstore(&mut self, d: u32, x: u8, q: bool) {
        if !q {
            self.a.movq_rr(x, x);
        }
        self.a.movdqu_store(RBX, v_off(d), x);
    }

    /// Fills both halves of xmm `x` with `v`.
    fn vconst(&mut self, x: u8, v: u64) {
        self.a.mov_imm(RAX, v);
        self.a.movq_to_xmm(x, RAX);
        self.a.packed(true, &[0x6C], x, x); // punpcklqdq
    }

    /// All ones in xmm `x`.
    fn vones(&mut self, x: u8) {
        self.a.packed(true, PCMPEQ[2], x, x);
    }

    fn vzero(&mut self, x: u8) {
        self.a.packed(true, PXOR, x, x);
    }

    /// x = !x (uses XK).
    fn vnot(&mut self, x: u8) {
        self.vones(XK);
        self.a.packed(true, PXOR, x, XK);
    }

    /// Sets FPSR.QC.
    fn set_qc(&mut self) {
        let fpsr = off(offset_of!(Cpu, fpsr));
        self.a.load(true, RDX, RBX, fpsr);
        self.a.mov_imm(RCX, 1 << 27);
        self.a.alu(Alu::Or, true, RDX, RCX);
        self.a.store(true, RBX, fpsr, RDX);
    }

    /// Jumps when a lane of `a` (or of `b`, `c`) is a NaN. Uses XT, XU.
    fn nan_check(&mut self, double: bool, ins: &[u8], slow: &mut Vec<Fixup>) {
        self.a.movaps(XT, ins[0]);
        self.a.packed_imm(double, &[0xC2], XT, XT, 3); // cmpunord
        for &x in &ins[1..] {
            self.a.movaps(XU, x);
            self.a.packed_imm(double, &[0xC2], XU, XU, 3);
            self.a.packed(false, &[0x56], XT, XU); // orps
        }
        self.a.movmsk(double, 0x50, RAX, XT);
        self.a.test(false, RAX, RAX);
        slow.push(self.a.jcc(CC_NE));
    }

    /// Jumps when a lane of the result in `x` is a NaN or exactly the
    /// smallest normal magnitude. Uses XT, XU, XK.
    fn result_check(&mut self, double: bool, x: u8, slow: &mut Vec<Fixup>) {
        let (abs, min) = if double {
            (0x7FFF_FFFF_FFFF_FFFF, 0x0010_0000_0000_0000)
        } else {
            (0x7FFF_FFFF_7FFF_FFFF, 0x0080_0000_0080_0000)
        };
        self.a.movaps(XT, x);
        self.vconst(XK, abs);
        self.a.packed(false, &[0x54], XT, XK); // andps
        self.a.movaps(XU, XT);
        self.a.packed_imm(double, &[0xC2], XU, XU, 3); // NaN lanes
        self.vconst(XK, min);
        self.a.packed_imm(double, &[0xC2], XT, XK, 0); // == min normal
        self.a.packed(false, &[0x56], XT, XU);
        self.a.movmsk(double, 0x50, RAX, XT);
        self.a.test(false, RAX, RAX);
        slow.push(self.a.jcc(CC_NE));
    }
}

/// A NEON data-processing instruction (bits 28:25 = 0111).
pub(super) fn vector(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    if bit(i, 31) != 0 {
        return None;
    }
    if i & 0x9F20_0400 == 0x0E20_0400 {
        return if bits(i, 15, 11) >= 0b11000 {
            fp_three_same(c, i, pc)
        } else {
            three_same(c, i, pc)
        };
    }
    if i & 0x9F3E_0C00 == 0x0E20_0800 {
        return two_misc(c, i, pc);
    }
    if i & 0x9FE0_8400 == 0x0E00_0400 {
        return copy(c, i, pc);
    }
    if i & 0x9FF8_0400 == 0x0F00_0400 {
        return mod_imm(c, i, pc);
    }
    if i & 0x9F80_0400 == 0x0F00_0400 {
        return shift_imm(c, i, pc);
    }
    if i & 0xBFE0_8400 == 0x2E00_0000 {
        return ext(c, i, pc);
    }
    if i & 0xBF20_8C00 == 0x0E00_0800 {
        return permute(c, i, pc);
    }
    if i & 0x9F00_0400 == 0x0F00_0000 {
        return fp_by_element(c, i, pc);
    }
    None
}

/// Integer three-same: arithmetic, logic, compares, min/max, multiply,
/// saturating add/subtract, rounding average.
fn three_same(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let u = bit(i, 29) == 1;
    let size = bits(i, 23, 22) as usize;
    let rm = bits(i, 20, 16);
    let rn = bits(i, 9, 5);
    let rd = bits(i, 4, 0);
    let op = bits(i, 15, 11);
    if size == 3 && !q && op != 0b00011 {
        return None;
    }
    let need = |ok: bool| ok.then_some(());
    // Check what the host can do before emitting anything.
    match op {
        0b10000 | 0b00011 => {}
        0b10001 => need(size < 3 || c.sse41)?,
        0b00110 | 0b00111 => need(size < 3 || c.sse42)?,
        0b10011 if !u => need(size == 1 || (size == 2 && c.sse41))?,
        0b01100 | 0b01101 => {
            let sse2 = match (op, u) {
                (0b01100, false) | (0b01101, false) => size == 1, // pmaxsw/pminsw
                _ => size == 0,                                   // pmaxub/pminub
            };
            need(size < 3 && (sse2 || c.sse41))?
        }
        0b00001 | 0b00101 => need(size < 2)?,
        0b00010 if u => need(size < 2)?,
        _ => return None,
    }
    let slow = vec![c.fp_enabled()];
    c.vload(XA, rn, q);
    c.vload(XB, rm, q);
    let mut out = XA;
    match op {
        0b10000 => {
            let t = if u { PSUB } else { PADD };
            c.a.packed(true, t[size], XA, XB);
        }
        0b00011 => match (u, size) {
            (false, 0) => c.a.packed(true, PAND, XA, XB),
            (false, 1) => {
                c.a.packed(true, PANDN, XB, XA); // n & !m
                out = XB;
            }
            (false, 2) => c.a.packed(true, POR, XA, XB),
            (false, _) => {
                c.vnot(XB);
                c.a.packed(true, POR, XA, XB);
            }
            (true, 0) => c.a.packed(true, PXOR, XA, XB),
            (true, 1) => {
                // BSL: m ^ ((n ^ m) & d)
                c.vload(XC, rd, q);
                c.a.packed(true, PXOR, XA, XB);
                c.a.packed(true, PAND, XA, XC);
                c.a.packed(true, PXOR, XA, XB);
            }
            (true, 2) => {
                // BIT: d ^ ((d ^ n) & m)
                c.vload(XC, rd, q);
                c.a.packed(true, PXOR, XA, XC);
                c.a.packed(true, PAND, XA, XB);
                c.a.packed(true, PXOR, XA, XC);
            }
            (true, _) => {
                // BIF: d ^ ((d ^ n) & !m)
                c.vload(XC, rd, q);
                c.a.packed(true, PXOR, XA, XC);
                c.a.packed(true, PANDN, XB, XA);
                c.a.packed(true, PXOR, XB, XC);
                out = XB;
            }
        },
        0b10001 => {
            if u {
                c.a.packed(true, PCMPEQ[size], XA, XB);
            } else {
                // CMTST: (n & m) != 0
                c.a.packed(true, PAND, XA, XB);
                c.vzero(XB);
                c.a.packed(true, PCMPEQ[size], XA, XB);
                c.vnot(XA);
            }
        }
        0b00110 | 0b00111 => {
            if u {
                // Unsigned: flip the sign bits, then compare signed.
                let bias = [
                    0x8080_8080_8080_8080u64,
                    0x8000_8000_8000_8000,
                    0x8000_0000_8000_0000,
                    1 << 63,
                ][size];
                c.vconst(XC, bias);
                c.a.packed(true, PXOR, XA, XC);
                c.a.packed(true, PXOR, XB, XC);
            }
            if op == 0b00110 {
                c.a.packed(true, PCMPGT[size], XA, XB); // n > m
            } else {
                c.a.packed(true, PCMPGT[size], XB, XA); // !(m > n)
                c.vnot(XB);
                out = XB;
            }
        }
        0b10011 => {
            let mul: &[u8] = if size == 1 { &[0xD5] } else { &[0x38, 0x40] };
            c.a.packed(true, mul, XA, XB);
        }
        0b01100 | 0b01101 => {
            let max = op == 0b01100;
            let t: &[u8] = match (max, u, size) {
                (true, false, 0) => &[0x38, 0x3C],
                (true, false, 1) => &[0xEE],
                (true, false, _) => &[0x38, 0x3D],
                (true, true, 0) => &[0xDE],
                (true, true, 1) => &[0x38, 0x3E],
                (true, true, _) => &[0x38, 0x3F],
                (false, false, 0) => &[0x38, 0x38],
                (false, false, 1) => &[0xEA],
                (false, false, _) => &[0x38, 0x39],
                (false, true, 0) => &[0xDA],
                (false, true, 1) => &[0x38, 0x3A],
                (false, true, _) => &[0x38, 0x3B],
            };
            c.a.packed(true, t, XA, XB);
        }
        0b00001 | 0b00101 => {
            // Saturating add/subtract; QC when any lane saturated.
            let add = op == 0b00001;
            let sat: u8 = match (add, u, size) {
                (true, false, 0) => 0xEC,
                (true, false, _) => 0xED,
                (true, true, 0) => 0xDC,
                (true, true, _) => 0xDD,
                (false, false, 0) => 0xE8,
                (false, false, _) => 0xE9,
                (false, true, 0) => 0xD8,
                (false, true, _) => 0xD9,
            };
            c.a.movaps(XC, XA);
            c.a.packed(true, &[sat], XA, XB);
            c.a.packed(true, if add { PADD[size] } else { PSUB[size] }, XC, XB);
            c.a.packed(true, PCMPEQ[0], XC, XA);
            c.a.movmsk(true, 0xD7, RAX, XC);
            c.a.alu_imm(Alu::Cmp, false, RAX, 0xFFFF);
            let same = c.a.jcc(CC_E);
            c.set_qc();
            c.a.bind(same);
        }
        _ => {
            // URHADD
            c.a.packed(true, &[if size == 0 { 0xE0 } else { 0xE3 }], XA, XB);
        }
    }
    c.vstore(rd, out, q);
    c.slow_path(slow, pc, i);
    Some(())
}

/// Floating-point three-same: FADD, FSUB, FMUL, FDIV, FMLA, FMLS, FADDP,
/// FCMEQ, FCMGE, FCMGT.
fn fp_three_same(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let u = bit(i, 29) == 1;
    let a = bit(i, 23) == 1;
    let double = bit(i, 22) == 1;
    if double && !q {
        return None;
    }
    let rm = bits(i, 20, 16);
    let rn = bits(i, 9, 5);
    let rd = bits(i, 4, 0);
    let op = match (bits(i, 15, 11), u, a) {
        (0b11010, false, false) => FpOp::Arith(0x58), // FADD
        (0b11010, false, true) => FpOp::Arith(0x5C),  // FSUB
        (0b11011, true, false) => FpOp::Arith(0x59),  // FMUL
        (0b11111, true, false) if q => FpOp::Arith(0x5E), // FDIV
        (0b11001, false, false) if c.fma => FpOp::Fma(0xB8), // FMLA
        (0b11001, false, true) if c.fma => FpOp::Fma(0xBC), // FMLS
        (0b11010, true, false) if q && c.sse3 => FpOp::Pairwise, // FADDP
        (0b11100, false, false) => FpOp::Cmp(0, false), // FCMEQ: n == m
        (0b11100, true, false) => FpOp::Cmp(2, true), // FCMGE: m <= n
        (0b11100, true, true) => FpOp::Cmp(1, true),  // FCMGT: m < n
        _ => return None,
    };
    let mut slow = vec![c.fp_enabled(), c.fpcr_default()];
    c.vload(XA, rn, q);
    c.vload(XB, rm, q);
    fp_op(c, &mut slow, op, double, q, rd);
    c.slow_path(slow, pc, i);
    Some(())
}

#[derive(Clone, Copy)]
enum FpOp {
    Arith(u8),
    Fma(u8),
    Pairwise,
    Cmp(u8, bool),
}

/// The shared tail of vector FP arithmetic: operands in XA (n) and XB
/// (m); the result goes to V[d].
fn fp_op(c: &mut Ctx, slow: &mut Vec<Fixup>, op: FpOp, double: bool, q: bool, rd: u32) {
    match op {
        FpOp::Fma(o) => {
            c.vload(XC, rd, q);
            c.nan_check(double, &[XA, XB, XC], slow);
            c.fp_begin();
            c.a.fma231(double, o, XC, XA, XB);
            c.result_check(double, XC, slow);
            c.fp_flags();
            c.vstore(rd, XC, q);
        }
        FpOp::Cmp(pred, swap) => {
            // No NaNs, so no exceptions and no flags.
            c.nan_check(double, &[XA, XB], slow);
            if swap {
                c.a.packed_imm(double, &[0xC2], XB, XA, pred);
                c.vstore(rd, XB, q);
            } else {
                c.a.packed_imm(double, &[0xC2], XA, XB, pred);
                c.vstore(rd, XA, q);
            }
        }
        FpOp::Arith(_) | FpOp::Pairwise => {
            c.nan_check(double, &[XA, XB], slow);
            c.fp_begin();
            match op {
                FpOp::Arith(o) => c.a.packed(double, &[o], XA, XB),
                _ => {
                    let p = if double { 0x66 } else { 0xF2 };
                    c.a.sse_ops(Some(p), &[0x7C], XA, XB, None); // haddps/pd
                }
            }
            c.result_check(double, XA, slow);
            c.fp_flags();
            c.vstore(rd, XA, q);
        }
    }
}

/// FMLA, FMLS and FMUL by element (single and double precision).
fn fp_by_element(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    if bit(i, 29) != 0 || bit(i, 23) != 1 {
        return None;
    }
    let double = bit(i, 22) == 1;
    let (l, h) = (bit(i, 21), bit(i, 11));
    let rm = bits(i, 20, 16);
    let rn = bits(i, 9, 5);
    let rd = bits(i, 4, 0);
    let op = match bits(i, 15, 12) {
        0b0001 if c.fma => FpOp::Fma(0xB8),
        0b0101 if c.fma => FpOp::Fma(0xBC),
        0b1001 => FpOp::Arith(0x59),
        _ => return None,
    };
    let (index, bytes) = if double {
        if l != 0 || !q {
            return None;
        }
        (h, 8)
    } else {
        ((h << 1) | l, 4)
    };
    let mut slow = vec![c.fp_enabled(), c.fpcr_default()];
    c.vload(XA, rn, q);
    c.a.movs_load(double, XB, RBX, v_off(rm) + (index * bytes) as i32);
    if double {
        c.a.packed(true, &[0x14], XB, XB); // unpcklpd
    } else {
        c.a.packed_imm(false, &[0xC6], XB, XB, 0); // shufps: broadcast
        if !q {
            c.a.movq_rr(XB, XB);
        }
    }
    fp_op(c, &mut slow, op, double, q, rd);
    c.slow_path(slow, pc, i);
    Some(())
}

/// Two-register miscellaneous: NOT, NEG, ABS, compares with zero, FABS,
/// FNEG, FSQRT, SCVTF and FCVTZS (single precision).
fn two_misc(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let u = bit(i, 29) == 1;
    let size = bits(i, 23, 22) as usize;
    let double = bit(i, 22) == 1;
    let fp_hi = bit(i, 23) == 1;
    let rn = bits(i, 9, 5);
    let rd = bits(i, 4, 0);
    let op = bits(i, 16, 12);
    let int_ok = size < 3 || q;
    match (op, u) {
        (0b00101, true) if size == 0 => {
            // NOT
            let slow = vec![c.fp_enabled()];
            c.vload(XA, rn, q);
            c.vnot(XA);
            c.vstore(rd, XA, q);
            c.slow_path(slow, pc, i);
        }
        (0b01011, _) if int_ok => {
            if !u && (size == 3 || !c.ssse3) {
                return None;
            }
            let slow = vec![c.fp_enabled()];
            c.vload(XA, rn, q);
            if u {
                // NEG
                c.vzero(XB);
                c.a.packed(true, PSUB[size], XB, XA);
                c.vstore(rd, XB, q);
            } else {
                // ABS: pabsb/w/d
                c.a.packed(true, &[0x38, 0x1C + size as u8], XA, XA);
                c.vstore(rd, XA, q);
            }
            c.slow_path(slow, pc, i);
        }
        (0b01000, _) | (0b01001, _) | (0b01010, false) if int_ok => {
            let eq = op == 0b01001 && !u;
            if size == 3 && !(if eq { c.sse41 } else { c.sse42 }) {
                return None;
            }
            let slow = vec![c.fp_enabled()];
            c.vload(XA, rn, q);
            c.vzero(XB);
            let out = match (op, u) {
                (0b01000, false) => {
                    c.a.packed(true, PCMPGT[size], XA, XB); // a > 0
                    XA
                }
                (0b01000, true) => {
                    c.a.packed(true, PCMPGT[size], XB, XA); // !(0 > a)
                    c.vnot(XB);
                    XB
                }
                (0b01001, false) => {
                    c.a.packed(true, PCMPEQ[size], XA, XB); // a == 0
                    XA
                }
                (0b01001, true) => {
                    c.a.packed(true, PCMPGT[size], XA, XB); // !(a > 0)
                    c.vnot(XA);
                    XA
                }
                _ => {
                    c.a.packed(true, PCMPGT[size], XB, XA); // 0 > a
                    XB
                }
            };
            c.vstore(rd, out, q);
            c.slow_path(slow, pc, i);
        }
        (0b01111, _) if fp_hi && (q || !double) => {
            // FABS / FNEG: the sign bit only, NaNs included.
            let slow = vec![c.fp_enabled()];
            c.vload(XA, rn, q);
            let sign = if double {
                1 << 63
            } else {
                0x8000_0000_8000_0000
            };
            if u {
                c.vconst(XB, sign);
                c.a.packed(true, PXOR, XA, XB);
            } else {
                c.vconst(XB, !sign);
                c.a.packed(true, PAND, XA, XB);
            }
            c.vstore(rd, XA, q);
            c.slow_path(slow, pc, i);
        }
        (0b11111, true) if fp_hi && (q || !double) => {
            // FSQRT
            let mut slow = vec![c.fp_enabled(), c.fpcr_default()];
            c.vload(XA, rn, q);
            c.nan_check(double, &[XA], &mut slow);
            c.fp_begin();
            c.a.packed(double, &[0x51], XA, XA);
            c.result_check(double, XA, &mut slow);
            c.fp_flags();
            c.vstore(rd, XA, q);
            c.slow_path(slow, pc, i);
        }
        (0b11101, false) if !fp_hi && !double => {
            // SCVTF (32-bit lanes): cvtdq2ps.
            let slow = vec![c.fp_enabled(), c.fpcr_default()];
            c.vload(XA, rn, q);
            c.fp_begin();
            c.a.packed(false, &[0x5B], XA, XA);
            c.fp_flags();
            c.vstore(rd, XA, q);
            c.slow_path(slow, pc, i);
        }
        (0b11011, false) if fp_hi && !double => {
            // FCVTZS (32-bit lanes): cvttps2dq; NaN and out-of-range lanes
            // (x86's 0x80000000) go to the interpreter.
            let mut slow = vec![c.fp_enabled(), c.fpcr_default()];
            c.vload(XA, rn, q);
            c.fp_begin();
            c.a.sse_ops(Some(0xF3), &[0x5B], XA, XA, None);
            c.vconst(XB, 0x8000_0000_8000_0000);
            c.a.movaps(XT, XA);
            c.a.packed(true, PCMPEQ[2], XT, XB);
            c.a.movmsk(false, 0x50, RAX, XT);
            c.a.test(false, RAX, RAX);
            slow.push(c.a.jcc(CC_NE));
            c.fp_flags();
            c.vstore(rd, XA, q);
            c.slow_path(slow, pc, i);
        }
        _ => return None,
    }
    Some(())
}

/// Shifts by an immediate: SHL, SSHR, USHR, SSRA, USRA, SSHLL/USHLL
/// (SXTL/UXTL).
fn shift_imm(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let u = bit(i, 29) == 1;
    let immh = bits(i, 22, 19);
    let immhb = bits(i, 22, 16);
    let hsb = 31 - immh.leading_zeros();
    let esize = 8u32 << hsb;
    let rn = bits(i, 9, 5);
    let rd = bits(i, 4, 0);
    let op = bits(i, 15, 11);
    let lane_op = |esize: u32| match esize {
        16 => Some(0x71u8),
        32 => Some(0x72),
        64 => Some(0x73),
        _ => None,
    };
    match op {
        0b00000 | 0b00010 | 0b01010 => {
            if esize == 64 && !q {
                return None;
            }
            let sh = lane_op(esize)?;
            let (ext, n) = if op == 0b01010 {
                if u {
                    return None; // SLI
                }
                (6u8, immhb - esize)
            } else {
                if !u && esize == 64 {
                    return None; // no 64-bit arithmetic shift
                }
                (if u { 2 } else { 4 }, 2 * esize - immhb)
            };
            let slow = vec![c.fp_enabled()];
            c.vload(XA, rn, q);
            c.a.pshift_imm(sh, ext, XA, n as u8);
            if op == 0b00010 {
                c.vload(XB, rd, q);
                c.a.packed(true, PADD[hsb as usize], XA, XB);
            }
            c.vstore(rd, XA, q);
            c.slow_path(slow, pc, i);
        }
        0b10100 => {
            // SSHLL/USHLL: widen the low (or, for the "2" form, high) half.
            if esize == 64 || !c.sse41 {
                return None;
            }
            let n = immhb - esize;
            let slow = vec![c.fp_enabled()];
            c.vload(XA, rn, q);
            if q {
                c.a.packed_imm(true, &[0x70], XA, XA, 0xEE); // pshufd: high half down
            }
            let widen = [0x20u8, 0x23, 0x25][hsb as usize] + if u { 0x10 } else { 0 };
            c.a.packed(true, &[0x38, widen], XA, XA);
            if n != 0 {
                c.a.pshift_imm(lane_op(2 * esize)?, 6, XA, n as u8);
            }
            c.vstore(rd, XA, true);
            c.slow_path(slow, pc, i);
        }
        _ => return None,
    }
    Some(())
}

/// MOVI, MVNI, ORR, BIC (vector, immediate) and FMOV (vector, immediate).
fn mod_imm(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let op = bit(i, 29);
    let cmode = bits(i, 15, 12);
    let imm8 = u64::from((bits(i, 18, 16) << 5) | bits(i, 9, 5));
    let rd = bits(i, 4, 0);
    if cmode == 0xF && op == 1 && !q {
        return None;
    }
    let imm = crate::simd::expand_imm(op, cmode, imm8);
    let orr_bic = cmode & 1 == 1 && cmode < 12;
    let slow = vec![c.fp_enabled()];
    let halves: &[i32] = if q { &[0, 8] } else { &[0] };
    for &h in halves {
        if orr_bic {
            c.a.load(true, RAX, RBX, v_off(rd) + h);
            if op == 0 {
                c.a.mov_imm(RCX, imm);
                c.a.alu(Alu::Or, true, RAX, RCX);
            } else {
                c.a.mov_imm(RCX, !imm);
                c.a.alu(Alu::And, true, RAX, RCX);
            }
        } else if op == 1 && cmode < 14 {
            c.a.mov_imm(RAX, !imm); // MVNI
        } else {
            c.a.mov_imm(RAX, imm);
        }
        c.a.store(true, RBX, v_off(rd) + h, RAX);
    }
    if !q {
        c.a.alu(Alu::Xor, false, RAX, RAX);
        c.a.store(true, RBX, v_off(rd) + 8, RAX);
    }
    c.slow_path(slow, pc, i);
    Some(())
}

/// DUP (element, general), INS (general, element), SMOV, UMOV.
fn copy(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let op = bit(i, 29);
    let imm5 = bits(i, 20, 16);
    let imm4 = bits(i, 14, 11);
    let size = imm5.trailing_zeros();
    if size > 3 {
        return None;
    }
    let bytes = 1u32 << size;
    let index = imm5 >> (size + 1);
    let rn = bits(i, 9, 5);
    let rd = bits(i, 4, 0);
    // Loads element `idx` of V[r] (zero-extended) into RDX.
    let load_elem = |c: &mut Ctx, r: u32, idx: u32| {
        c.a.mov(true, RAX, RBX);
        c.a.alu_imm(Alu::Add, true, RAX, v_off(r) + (idx * bytes) as i32);
        c.a.load_sized(bytes, RDX, RAX);
    };
    // Replicates the element in RDX across V[rd].
    let dup = |c: &mut Ctx| {
        let k = [
            0x0101_0101_0101_0101u64,
            0x0001_0001_0001_0001,
            0x0000_0001_0000_0001,
            1,
        ][size as usize];
        if k != 1 {
            c.a.mov_imm(RCX, k);
            c.a.imul(true, RDX, RCX);
        }
        c.a.store(true, RBX, v_off(rd), RDX);
        if !q {
            c.a.alu(Alu::Xor, false, RDX, RDX);
        }
        c.a.store(true, RBX, v_off(rd) + 8, RDX);
    };
    if op == 1 {
        // INS (element)
        let slow = vec![c.fp_enabled()];
        load_elem(c, rn, imm4 >> size);
        c.a.mov(true, RAX, RBX);
        c.a.alu_imm(Alu::Add, true, RAX, v_off(rd) + (index * bytes) as i32);
        c.a.store_sized(bytes, RAX, RDX);
        c.slow_path(slow, pc, i);
        return Some(());
    }
    match imm4 {
        0b0000 | 0b0001 => {
            if size == 3 && !q {
                return None;
            }
            let slow = vec![c.fp_enabled()];
            if imm4 == 0 {
                load_elem(c, rn, index);
            } else {
                c.ld(RDX, rn, true);
                match size {
                    0 => c.a.extend(false, 8, false, RDX, RDX),
                    1 => c.a.extend(false, 16, false, RDX, RDX),
                    2 => c.a.mov(false, RDX, RDX),
                    _ => {}
                }
            }
            dup(c);
            c.slow_path(slow, pc, i);
        }
        0b0011 => {
            // INS (general)
            let slow = vec![c.fp_enabled()];
            c.ld(RDX, rn, true);
            c.a.mov(true, RAX, RBX);
            c.a.alu_imm(Alu::Add, true, RAX, v_off(rd) + (index * bytes) as i32);
            c.a.store_sized(bytes, RAX, RDX);
            c.slow_path(slow, pc, i);
        }
        0b0101 | 0b0111 => {
            let signed = imm4 == 0b0101;
            let ok = if signed {
                size < 2 || (size == 2 && q)
            } else {
                (size == 3) == q
            };
            if !ok {
                return None;
            }
            let slow = vec![c.fp_enabled()];
            load_elem(c, rn, index);
            if signed {
                c.a.extend(true, 8 << size, q, RDX, RDX);
            }
            c.st(RDX, rd, q);
            c.slow_path(slow, pc, i);
        }
        _ => return None,
    }
    Some(())
}

/// EXT (128-bit).
fn ext(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    if bit(i, 30) != 1 || !c.ssse3 {
        return None;
    }
    let slow = vec![c.fp_enabled()];
    c.vload(XA, bits(i, 9, 5), true);
    c.vload(XB, bits(i, 20, 16), true);
    c.a.packed_imm(true, &[0x3A, 0x0F], XB, XA, bits(i, 14, 11) as u8); // palignr
    c.vstore(bits(i, 4, 0), XB, true);
    c.slow_path(slow, pc, i);
    Some(())
}

/// ZIP1, ZIP2 and (32/64-bit lanes) UZP1, UZP2.
fn permute(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let size = bits(i, 23, 22) as usize;
    if size == 3 && !q {
        return None;
    }
    let (opc, imm): (&[u8], Option<u8>) = match bits(i, 14, 12) {
        0b011 => ([&[0x60u8][..], &[0x61], &[0x62], &[0x6C]][size], None),
        0b111 if q => ([&[0x68u8][..], &[0x69], &[0x6A], &[0x6D]][size], None),
        0b001 if q && size == 2 => (&[0xC6], Some(0x88)),
        0b101 if q && size == 2 => (&[0xC6], Some(0xDD)),
        0b001 if size == 3 => (&[0x6C], None),
        0b101 if size == 3 => (&[0x6D], None),
        _ => return None,
    };
    let slow = vec![c.fp_enabled()];
    c.vload(XA, bits(i, 9, 5), q);
    c.vload(XB, bits(i, 20, 16), q);
    match imm {
        Some(v) => c.a.packed_imm(false, opc, XA, XB, v), // shufps
        None => c.a.packed(true, opc, XA, XB),
    }
    c.vstore(bits(i, 4, 0), XA, q);
    c.slow_path(slow, pc, i);
    Some(())
}

/// LD1 and ST1 (multiple structures, one to four registers), with no
/// offset or post-indexed.
pub(super) fn ld1_st1(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let post = bit(i, 23) == 1;
    let load = bit(i, 22) == 1;
    if bit(i, 21) != 0 || (!post && bits(i, 20, 16) != 0) {
        return None;
    }
    let regs = match bits(i, 15, 12) {
        0b0111 => 1u32,
        0b1010 => 2,
        0b0110 => 3,
        0b0010 => 4,
        _ => return None,
    };
    let rm = bits(i, 20, 16);
    let rn = bits(i, 9, 5);
    let rt = bits(i, 4, 0);
    let bytes = if q { 16 } else { 8 };
    let total = regs * bytes;
    let mut slow = vec![c.fp_enabled()];
    c.ld_sp(R12, rn, true);
    c.a.mov(true, RAX, R12);
    slow.extend(c.fast_lookup(if load { 0 } else { 8 }, total));
    for k in 0..regs {
        let voff = v_off((rt + k) % 32);
        let at = (k * bytes) as i32;
        if load {
            c.a.load(true, RDX, RAX, at);
            c.a.store(true, RBX, voff, RDX);
            if q {
                c.a.load(true, RDX, RAX, at + 8);
            } else {
                c.a.alu(Alu::Xor, false, RDX, RDX);
            }
            c.a.store(true, RBX, voff + 8, RDX);
        } else {
            c.a.load(true, RDX, RBX, voff);
            c.a.store(true, RAX, at, RDX);
            if q {
                c.a.load(true, RDX, RBX, voff + 8);
                c.a.store(true, RAX, at + 8, RDX);
            }
        }
    }
    if post {
        if rm == 31 {
            c.a.alu_imm(Alu::Add, true, R12, total as i32);
        } else {
            c.ld(RCX, rm, true);
            c.a.alu(Alu::Add, true, R12, RCX);
        }
        c.st_sp(R12, rn, true);
    }
    c.slow_path(slow, pc, i);
    Some(())
}
