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
    if i & 0xBF20_8C00 == 0x0E00_0000 {
        return tbl(c, i, pc);
    }
    if i & 0x9F3E_0C00 == 0x0E30_0800 {
        return across(c, i, pc);
    }
    if i & 0x9F20_0C00 == 0x0E20_0000 {
        return three_diff(c, i, pc);
    }
    if i & 0x9F20_0400 == 0x0E20_0400 && matches!(bits(i, 15, 11), 0b10111 | 0b10100 | 0b10101) {
        return pairwise(c, i, pc);
    }
    if i & 0x9F20_0400 == 0x0E20_0400 {
        return if bits(i, 15, 11) >= 0b11000 {
            fp_three_same(c, i, pc)
        } else {
            three_same(c, i, pc)
        };
    }
    if i & 0x9F3E_0C00 == 0x0E20_0800 {
        if matches!(bits(i, 16, 12), 0b10010 | 0b10100) {
            return narrow_misc(c, i, pc);
        }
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
        (0b11010, true, false) if c.sse3 => FpOp::Pairwise, // FADDP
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
                    if q {
                        c.a.sse_ops(Some(p), &[0x7C], XA, XB, None); // haddps/pd
                    } else {
                        // 2S: n's pair, then m's.
                        c.a.packed(true, &[0x6C], XA, XB);
                        c.a.sse_ops(Some(p), &[0x7C], XA, XA, None);
                    }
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
        0b10000..=0b10011 => {
            if esize == 64 {
                return None;
            }
            return narrow_shift(c, i, pc, esize, 2 * esize - immhb);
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

/// ZIP1, ZIP2, UZP1, UZP2, TRN1, TRN2.
fn permute(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let size = bits(i, 23, 22) as usize;
    let esize = 8u32 << size;
    if size == 3 && !q {
        return None;
    }
    let op = bits(i, 14, 12);
    if matches!(op, 0b001 | 0b101) && esize < 32 && !c.ssse3 {
        return None;
    }
    let slow = vec![c.fp_enabled()];
    c.vload(XA, bits(i, 9, 5), q);
    c.vload(XB, bits(i, 20, 16), q);
    let lo: [&[u8]; 4] = [&[0x60], &[0x61], &[0x62], &[0x6C]]; // punpckl*
    let hi: [&[u8]; 4] = [&[0x68], &[0x69], &[0x6A], &[0x6D]]; // punpckh*
    match op {
        0b011 => c.a.packed(true, lo[size], XA, XB), // ZIP1
        0b111 => {
            // ZIP2
            if q {
                c.a.packed(true, hi[size], XA, XB);
            } else {
                c.a.packed(true, lo[size], XA, XB);
                c.a.pshift_imm(0x73, 3, XA, 8);
            }
        }
        0b001 | 0b101 => {
            // UZP1 / UZP2: even or odd lanes of n:m.
            let odd = op == 0b101;
            if q {
                c.deinterleave(XA, esize);
                c.deinterleave(XB, esize);
                c.a.packed(true, if odd { hi[3] } else { lo[3] }, XA, XB);
            } else {
                c.a.packed(true, lo[3], XA, XB);
                c.deinterleave(XA, esize);
                if odd {
                    c.a.pshift_imm(0x73, 3, XA, 8);
                }
            }
        }
        0b010 | 0b110 => {
            // TRN1 / TRN2, in 2*esize containers.
            let second = op == 0b110;
            if size == 3 {
                c.a.packed(true, if second { hi[3] } else { lo[3] }, XA, XB);
            } else {
                let sh = [0x71u8, 0x72, 0x73][size];
                let low_mask = [
                    0x00FF_00FF_00FF_00FFu64,
                    0x0000_FFFF_0000_FFFF,
                    0x0000_0000_FFFF_FFFF,
                ][size];
                if second {
                    c.a.pshift_imm(sh, 2, XA, esize as u8); // n's odd lanes down
                    c.vconst(XC, low_mask);
                    c.a.packed(true, PAND, XA, XC);
                    c.a.packed(true, PANDN, XC, XB); // m's odd lanes
                } else {
                    c.a.pshift_imm(sh, 6, XB, esize as u8); // m's even lanes up
                    c.vconst(XC, low_mask);
                    c.a.packed(true, PAND, XA, XC);
                    c.a.packed(true, PANDN, XC, XB);
                }
                c.a.packed(true, POR, XA, XC);
            }
        }
        _ => return None,
    }
    c.vstore(bits(i, 4, 0), XA, q);
    c.slow_path(slow, pc, i);
    Some(())
}

/// LD1 and ST1 (multiple structures, one to four registers), with no
/// offset or post-indexed; the other structure loads and stores go to
/// `structures`.
pub(super) fn ld1_st1(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    if bit(i, 24) == 1 || matches!(bits(i, 15, 12), 0b0000 | 0b0100 | 0b1000) {
        return structures(c, i, pc);
    }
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

// ---- Narrowing, pairwise, across-lane, table lookup, structures ----

impl Ctx {
    /// Fills xmm `x` with the 128-bit constant hi:lo (uses XK).
    fn vconst2(&mut self, x: u8, lo: u64, hi: u64) {
        self.a.mov_imm(RAX, lo);
        self.a.movq_to_xmm(x, RAX);
        self.a.mov_imm(RAX, hi);
        self.a.movq_to_xmm(XK, RAX);
        self.a.packed(true, &[0x6C], x, XK); // punpcklqdq
    }

    /// Narrows the 2*esize lanes of `x` (truncating) into its low half
    /// (uses XK). `dst` is the narrow lane size in bits.
    fn narrow(&mut self, x: u8, dst: u32) {
        match dst {
            8 => {
                self.vconst(XK, 0x00FF_00FF_00FF_00FF);
                self.a.packed(true, PAND, x, XK);
                self.a.packed(true, &[0x67], x, x); // packuswb
            }
            16 => {
                self.a.pshift_imm(0x72, 6, x, 16);
                self.a.pshift_imm(0x72, 4, x, 16);
                self.a.packed(true, &[0x6B], x, x); // packssdw
            }
            _ => self.a.packed_imm(true, &[0x70], x, x, 0x08), // pshufd
        }
    }

    /// Writes the low half of `x` to V[d] (clearing the upper half), or
    /// for the "2" forms to V[d]'s upper half, keeping the lower (uses XT).
    fn store_narrow(&mut self, d: u32, x: u8, upper: bool) {
        if upper {
            self.vload(XT, d, true);
            self.a.packed(true, &[0x6C], XT, x);
            self.vstore(d, XT, true);
        } else {
            self.vstore(d, x, false);
        }
    }

    /// Saturating narrow of `x` into its low half, setting QC when a lane
    /// saturated (the result, widened again, differs from the input).
    /// `kind`: 0 signed to signed, 1 signed to unsigned, 2 unsigned to
    /// unsigned. Uses XC, XU, XT, XK.
    fn sat_narrow(&mut self, x: u8, dst: u32, kind: u32) {
        self.a.movaps(XU, x);
        match (kind, dst) {
            (0, 8) => self.a.packed(true, &[0x63], x, x), // packsswb
            (0, _) => self.a.packed(true, &[0x6B], x, x), // packssdw
            (1, 8) => self.a.packed(true, &[0x67], x, x), // packuswb
            (1, _) => self.a.packed(true, &[0x38, 0x2B], x, x), // packusdw
            (_, 8) => {
                self.vconst(XK, 0x00FF_00FF_00FF_00FF);
                self.a.packed(true, &[0x38, 0x3A], x, XK); // pminuw
                self.a.packed(true, &[0x67], x, x);
            }
            _ => {
                self.vconst(XK, 0x0000_FFFF_0000_FFFF);
                self.a.packed(true, &[0x38, 0x3B], x, XK); // pminud
                self.a.packed(true, &[0x38, 0x2B], x, x);
            }
        }
        // Widen the low half back.
        self.a.movaps(XC, x);
        let unpack = if dst == 8 { 0x60 } else { 0x61 }; // punpcklbw/wd
        if kind == 0 {
            self.a.packed(true, &[unpack], XC, XC);
            if dst == 8 {
                self.a.pshift_imm(0x71, 4, XC, 8);
            } else {
                self.a.pshift_imm(0x72, 4, XC, 16);
            }
        } else {
            self.vzero(XT);
            self.a.packed(true, &[unpack], XC, XT);
        }
        self.a
            .packed(true, PCMPEQ[if dst == 8 { 1 } else { 2 }], XC, XU);
        self.a.movmsk(true, 0xD7, RAX, XC);
        self.a.alu_imm(Alu::Cmp, false, RAX, 0xFFFF);
        let same = self.a.jcc(CC_E);
        self.set_qc();
        self.a.bind(same);
    }

    /// Splits `x` into its even lanes (low half) and odd lanes (high
    /// half). Uses XK.
    fn deinterleave(&mut self, x: u8, esize: u32) {
        match esize {
            8 => {
                self.vconst2(XT, 0x0E0C_0A08_0604_0200, 0x0F0D_0B09_0705_0301);
                self.a.packed(true, &[0x38, 0x00], x, XT); // pshufb
            }
            16 => {
                self.vconst2(XT, 0x0D0C_0908_0504_0100, 0x0F0E_0B0A_0706_0302);
                self.a.packed(true, &[0x38, 0x00], x, XT);
            }
            32 => self.a.packed_imm(true, &[0x70], x, x, 0xD8),
            _ => {}
        }
    }

    /// Stores the scalar in RAX (`bytes` wide) to V[d], the rest cleared.
    fn set_scalar(&mut self, d: u32, bytes: u32) {
        match bytes {
            1 => self.a.extend(false, 8, false, RAX, RAX),
            2 => self.a.extend(false, 16, false, RAX, RAX),
            4 => self.a.mov(false, RAX, RAX),
            _ => {}
        }
        self.a.store(true, RBX, v_off(d), RAX);
        self.a.alu(Alu::Xor, false, RCX, RCX);
        self.a.store(true, RBX, v_off(d) + 8, RCX);
    }
}

/// XTN, SQXTN, UQXTN, SQXTUN (and the "2" forms).
fn narrow_misc(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let u = bit(i, 29) == 1;
    let size = bits(i, 23, 22);
    if size == 3 {
        return None;
    }
    let dst = 8u32 << size;
    let kind = match (bits(i, 16, 12), u) {
        (0b10010, false) => None,   // XTN
        (0b10010, true) => Some(1), // SQXTUN
        (0b10100, false) => Some(0),
        (0b10100, true) => Some(2),
        _ => return None,
    };
    if let Some(k) = kind {
        if dst == 32 || (dst == 16 && k != 0 && !c.sse41) || (k == 2 && !c.sse41) {
            return None;
        }
    }
    let slow = vec![c.fp_enabled()];
    c.vload(XA, bits(i, 9, 5), true);
    match kind {
        None => c.narrow(XA, dst),
        Some(k) => c.sat_narrow(XA, dst, k),
    }
    c.store_narrow(bits(i, 4, 0), XA, q);
    c.slow_path(slow, pc, i);
    Some(())
}

/// SHRN, RSHRN, SQSHRN, UQSHRN, SQSHRUN (and the "2" forms); `dst` is
/// the narrow lane size, `n` the shift.
fn narrow_shift(c: &mut Ctx, i: u32, pc: u64, dst: u32, n: u32) -> Option<()> {
    let q = bit(i, 30) == 1;
    let u = bit(i, 29) == 1;
    let wide = 2 * dst;
    let sh = match wide {
        16 => 0x71u8,
        32 => 0x72,
        _ => 0x73,
    };
    // (arithmetic shift, rounding, saturation kind)
    let (arith, round, kind) = match (bits(i, 15, 11), u) {
        (0b10000, false) => (false, false, None),   // SHRN
        (0b10001, false) => (false, true, None),    // RSHRN
        (0b10010, false) => (true, false, Some(0)), // SQSHRN
        (0b10010, true) => (false, false, Some(2)), // UQSHRN
        (0b10000, true) => (true, false, Some(1)),  // SQSHRUN
        _ => return None,
    };
    if kind.is_some()
        && (dst == 32
            || (dst == 16 && kind != Some(0) && !c.sse41)
            || (kind == Some(2) && !c.sse41))
    {
        return None;
    }
    let slow = vec![c.fp_enabled()];
    c.vload(XA, bits(i, 9, 5), true);
    if round {
        let r = 1u64 << (n - 1);
        let v = match wide {
            16 => r * 0x0001_0001_0001_0001,
            32 => r * 0x0000_0001_0000_0001,
            _ => r,
        };
        c.vconst(XB, v);
        c.a.packed(true, PADD[(wide.trailing_zeros() - 3) as usize], XA, XB);
    }
    c.a.pshift_imm(sh, if arith { 4 } else { 2 }, XA, n as u8);
    match kind {
        None => c.narrow(XA, dst),
        Some(k) => c.sat_narrow(XA, dst, k),
    }
    c.store_narrow(bits(i, 4, 0), XA, q);
    c.slow_path(slow, pc, i);
    Some(())
}

/// ADDP, SMAXP, UMAXP, SMINP, UMINP (vector).
fn pairwise(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let u = bit(i, 29) == 1;
    let size = bits(i, 23, 22) as usize;
    let esize = 8u32 << size;
    if (size == 3 && !q) || (esize < 32 && !c.ssse3) {
        return None;
    }
    let op: &[u8] = match (bits(i, 15, 11), u) {
        (0b10111, false) => PADD[size],
        (0b10100, _) | (0b10101, _) => {
            let max = bits(i, 15, 11) == 0b10100;
            let sse2 = if u { size == 0 } else { size == 1 };
            if size == 3 || !(sse2 || c.sse41) {
                return None;
            }
            match (max, u, size) {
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
            }
        }
        _ => return None,
    };
    let slow = vec![c.fp_enabled()];
    c.vload(XA, bits(i, 9, 5), q);
    c.vload(XB, bits(i, 20, 16), q);
    if q {
        c.deinterleave(XA, esize);
        c.deinterleave(XB, esize);
        c.a.movaps(XC, XA);
        c.a.packed(true, &[0x6C], XA, XB); // evens
        c.a.packed(true, &[0x6D], XC, XB); // odds
        c.a.packed(true, op, XA, XC);
    } else {
        c.a.packed(true, &[0x6C], XA, XB); // n's low half, then m's
        c.deinterleave(XA, esize);
        c.a.movaps(XC, XA);
        c.a.pshift_imm(0x73, 3, XC, 8); // odds down
        c.a.packed(true, op, XA, XC);
    }
    c.vstore(bits(i, 4, 0), XA, q);
    c.slow_path(slow, pc, i);
    Some(())
}

/// Across lanes: ADDV, SMAXV, UMAXV, SMINV, UMINV, SADDLV, UADDLV, and
/// (single precision) FMAXV, FMINV, FMAXNMV, FMINNMV.
fn across(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let u = bit(i, 29) == 1;
    let size = bits(i, 23, 22) as usize;
    let rn = bits(i, 9, 5);
    let rd = bits(i, 4, 0);
    let opcode = bits(i, 16, 12);
    if u && matches!(opcode, 0b01100 | 0b01111) {
        // FP max/min: four single-precision lanes.
        if !q || bit(i, 22) != 0 {
            return None;
        }
        let min = bit(i, 23) == 1;
        let mut slow = vec![c.fp_enabled(), c.fpcr_default()];
        c.vload(XA, rn, true);
        c.nan_check(false, &[XA], &mut slow);
        for imm in [0x4E, 0xB1] {
            c.a.packed_imm(true, &[0x70], XB, XA, imm); // pshufd
                                                        // max/min both ways, combined so that +0 beats -0 (max) and
                                                        // -0 beats +0 (min), as on ARM.
            let (op, comb) = if min { (0x5D, 0x56) } else { (0x5F, 0x54) };
            c.a.movaps(XC, XA);
            c.a.packed(false, &[op], XC, XB);
            c.a.packed(false, &[op], XB, XA);
            c.a.packed(false, &[comb], XC, XB);
            c.a.movaps(XA, XC);
        }
        c.a.sse_ops(Some(0x66), &[0x7E], XA, RAX, None); // movd eax, xmm0
        c.set_scalar(rd, 4);
        c.slow_path(slow, pc, i);
        return Some(());
    }
    if size == 3 || (size == 2 && !q) {
        return None;
    }
    let esize = 8u32 << size;
    let lanes: u64 = if q {
        128 / u64::from(esize)
    } else {
        64 / u64::from(esize)
    };
    match opcode {
        0b00011 => {
            // SADDLV / UADDLV
            let slow = vec![c.fp_enabled()];
            c.vload(XA, rn, q);
            match size {
                0 => {
                    if !u {
                        c.vconst(XB, 0x8080_8080_8080_8080);
                        c.a.packed(true, PXOR, XA, XB);
                        if !q {
                            c.a.movq_rr(XA, XA);
                        }
                    }
                    c.vzero(XB);
                    c.a.packed(true, &[0xF6], XA, XB); // psadbw
                    c.a.movaps(XB, XA);
                    c.a.pshift_imm(0x73, 3, XB, 8);
                    c.a.packed(true, PADD[3], XA, XB);
                    c.a.movq_from_xmm(RAX, XA);
                    if !u {
                        c.a.alu_imm(Alu::Sub, true, RAX, (128 * lanes) as i32);
                    }
                    c.set_scalar(rd, 2);
                }
                1 => {
                    if u {
                        c.vconst(XB, 0x8000_8000_8000_8000);
                        c.a.packed(true, PXOR, XA, XB);
                        if !q {
                            c.a.movq_rr(XA, XA);
                        }
                    }
                    c.vconst(XB, 0x0001_0001_0001_0001);
                    c.a.packed(true, &[0xF5], XA, XB); // pmaddwd
                    for n in [8, 4] {
                        c.a.movaps(XB, XA);
                        c.a.pshift_imm(0x73, 3, XB, n);
                        c.a.packed(true, PADD[2], XA, XB);
                    }
                    c.a.sse_ops(Some(0x66), &[0x7E], XA, RAX, None);
                    if u {
                        c.a.alu_imm(Alu::Add, false, RAX, (32768 * lanes) as i32);
                    }
                    c.set_scalar(rd, 4);
                }
                _ => {
                    c.a.movaps(XB, XA);
                    if u {
                        c.vzero(XC);
                    } else {
                        c.a.movaps(XC, XA);
                        c.a.pshift_imm(0x72, 4, XC, 31); // sign words
                    }
                    c.a.packed(true, &[0x62], XA, XC); // punpckldq
                    c.a.packed(true, &[0x6A], XB, XC); // punpckhdq
                    c.a.packed(true, PADD[3], XA, XB);
                    c.a.movaps(XB, XA);
                    c.a.pshift_imm(0x73, 3, XB, 8);
                    c.a.packed(true, PADD[3], XA, XB);
                    c.a.movq_from_xmm(RAX, XA);
                    c.set_scalar(rd, 8);
                }
            }
            c.slow_path(slow, pc, i);
            Some(())
        }
        0b11011 | 0b01010 | 0b11010 => {
            let op: &[u8] = if opcode == 0b11011 {
                if u {
                    return None;
                }
                PADD[size]
            } else {
                let max = opcode == 0b01010;
                let sse2 = if u { size == 0 } else { size == 1 };
                if !(sse2 || c.sse41) {
                    return None;
                }
                match (max, u, size) {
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
                }
            };
            let slow = vec![c.fp_enabled()];
            c.vload(XA, rn, q);
            if !q && opcode != 0b11011 {
                c.a.packed(true, &[0x6C], XA, XA); // min/max: no zero lanes
            }
            let bytes = esize / 8;
            for n in [8u32, 4, 2, 1] {
                if n >= bytes {
                    c.a.movaps(XB, XA);
                    c.a.pshift_imm(0x73, 3, XB, n as u8); // psrldq
                    c.a.packed(true, op, XA, XB);
                }
            }
            c.a.sse_ops(Some(0x66), &[0x7E], XA, RAX, None);
            c.set_scalar(rd, bytes);
            c.slow_path(slow, pc, i);
            Some(())
        }
        _ => None,
    }
}

/// TBL and TBX (one to four table registers).
fn tbl(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    if !c.ssse3 {
        return None;
    }
    let q = bit(i, 30) == 1;
    let regs = bits(i, 14, 13) + 1;
    let tbx = bit(i, 12) == 1;
    let rn = bits(i, 9, 5);
    let rd = bits(i, 4, 0);
    let slow = vec![c.fp_enabled()];
    c.vload(XA, bits(i, 20, 16), q);
    c.vzero(XB);
    for k in 0..regs {
        // Index - 16k, then +0x70 saturating: in-range lanes keep their
        // low four bits with bit 7 clear; the rest get bit 7 (zero).
        c.a.movaps(XC, XA);
        if k > 0 {
            c.vconst(XT, 0x0101_0101_0101_0101 * u64::from(16 * k));
            c.a.packed(true, PSUB[0], XC, XT);
        }
        c.vconst(XT, 0x7070_7070_7070_7070);
        c.a.packed(true, &[0xDC], XC, XT); // paddusb
        c.vload(XU, (rn + k) % 32, true);
        c.a.packed(true, &[0x38, 0x00], XU, XC); // pshufb
        c.a.packed(true, POR, XB, XU);
    }
    if tbx {
        // Out-of-range lanes keep V[d].
        c.vconst(XT, 0x0101_0101_0101_0101 * u64::from(16 * regs - 1));
        c.a.packed(true, &[0xD8], XA, XT); // psubusb: zero where in range
        c.vzero(XT);
        c.a.packed(true, PCMPEQ[0], XA, XT); // in-range mask
        c.vload(XU, rd, q);
        c.a.packed(true, PANDN, XA, XU);
        c.a.packed(true, POR, XB, XA);
    }
    c.vstore(rd, XB, q);
    c.slow_path(slow, pc, i);
    Some(())
}

/// Scalar pairwise: ADDP (D) and FADDP (S, D).
pub(super) fn scalar_pairwise(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let u = bit(i, 29) == 1;
    let rn = bits(i, 9, 5);
    let rd = bits(i, 4, 0);
    match (bits(i, 16, 12), u) {
        (0b11011, false) if bits(i, 23, 22) == 3 => {
            let slow = vec![c.fp_enabled()];
            c.a.load(true, RAX, RBX, v_off(rn));
            c.a.load(true, RCX, RBX, v_off(rn) + 8);
            c.a.alu(Alu::Add, true, RAX, RCX);
            c.set_scalar(rd, 8);
            c.slow_path(slow, pc, i);
            Some(())
        }
        (0b01101, true) if bit(i, 23) == 0 => {
            let double = bit(i, 22) == 1;
            let bytes = if double { 8 } else { 4 };
            let mut slow = vec![c.fp_enabled(), c.fpcr_default()];
            c.a.movs_load(double, 0, RBX, v_off(rn));
            c.a.movs_load(double, 1, RBX, v_off(rn) + bytes);
            c.a.fp_cmp(double, false, 0, 1);
            slow.push(c.a.jcc(CC_P));
            c.fp_begin();
            c.a.fp_op(double, 0x58, 0, 1);
            fp_finish(c, &mut slow, rd, double, false);
            c.slow_path(slow, pc, i);
            Some(())
        }
        _ => None,
    }
}

/// LD2-LD4 and ST2-ST4 (multiple structures), and LD1-LD4/ST1-ST4 single
/// structure (one lane, or replicated): element by element through
/// general registers.
pub(super) fn structures(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let single = bit(i, 24) == 1;
    let post = bit(i, 23) == 1;
    let load = bit(i, 22) == 1;
    let rm = bits(i, 20, 16);
    let rn = bits(i, 9, 5);
    let rt = bits(i, 4, 0);
    if !post && rm != 0 {
        return None;
    }
    let size = bits(i, 11, 10);
    enum Shape {
        Multi { lanes: u32 },
        Lane { index: u32 },
        Replicate,
    }
    let (selem, bytes, shape) = if single {
        let opcode = bits(i, 15, 13);
        let selem = (((opcode & 1) << 1) | bit(i, 21)) + 1;
        let s = bit(i, 12);
        let qb = u32::from(q);
        match opcode >> 1 {
            0 => (
                selem,
                1,
                Shape::Lane {
                    index: (qb << 3) | (s << 2) | size,
                },
            ),
            1 if size & 1 == 0 => (
                selem,
                2,
                Shape::Lane {
                    index: (qb << 2) | (s << 1) | (size >> 1),
                },
            ),
            2 if size == 0 => (
                selem,
                4,
                Shape::Lane {
                    index: (qb << 1) | s,
                },
            ),
            2 if size == 1 && s == 0 => (selem, 8, Shape::Lane { index: qb }),
            3 if load && s == 0 => (selem, 1 << size, Shape::Replicate),
            _ => return None,
        }
    } else {
        if bit(i, 21) != 0 {
            return None;
        }
        let selem = match bits(i, 15, 12) {
            0b0000 => 4,
            0b0100 => 3,
            0b1000 => 2,
            _ => return None,
        };
        if size == 3 && !q {
            return None;
        }
        let bytes = 1u32 << size;
        (
            selem,
            bytes,
            Shape::Multi {
                lanes: if q { 16 } else { 8 } / bytes,
            },
        )
    };
    let total = match shape {
        Shape::Multi { lanes } => selem * lanes * bytes,
        _ => selem * bytes,
    };
    let mut slow = vec![c.fp_enabled()];
    c.ld_sp(R12, rn, true);
    c.a.mov(true, RAX, R12);
    slow.extend(c.fast_lookup(if load { 0 } else { 8 }, total));
    let reg = |r: u32| v_off((rt + r) % 32);
    match shape {
        Shape::Multi { lanes } => {
            for e in 0..lanes {
                for r in 0..selem {
                    let mem = ((e * selem + r) * bytes) as i32;
                    let v = reg(r) + (e * bytes) as i32;
                    if load {
                        c.a.load_sized_at(bytes, RDX, RAX, mem);
                        c.a.store_sized_at(bytes, RBX, v, RDX);
                    } else {
                        c.a.load_sized_at(bytes, RDX, RBX, v);
                        c.a.store_sized_at(bytes, RAX, mem, RDX);
                    }
                }
            }
            if load && !q {
                c.a.alu(Alu::Xor, false, RDX, RDX);
                for r in 0..selem {
                    c.a.store(true, RBX, reg(r) + 8, RDX);
                }
            }
        }
        Shape::Lane { index } => {
            for r in 0..selem {
                let mem = (r * bytes) as i32;
                let v = reg(r) + (index * bytes) as i32;
                if load {
                    c.a.load_sized_at(bytes, RDX, RAX, mem);
                    c.a.store_sized_at(bytes, RBX, v, RDX);
                } else {
                    c.a.load_sized_at(bytes, RDX, RBX, v);
                    c.a.store_sized_at(bytes, RAX, mem, RDX);
                }
            }
        }
        Shape::Replicate => {
            let k = match bytes {
                1 => 0x0101_0101_0101_0101u64,
                2 => 0x0001_0001_0001_0001,
                4 => 0x0000_0001_0000_0001,
                _ => 1,
            };
            for r in 0..selem {
                c.a.load_sized_at(bytes, RDX, RAX, (r * bytes) as i32);
                if k != 1 {
                    c.a.mov_imm(RCX, k);
                    c.a.imul(true, RDX, RCX);
                }
                c.a.store(true, RBX, reg(r), RDX);
                if !q {
                    c.a.alu(Alu::Xor, false, RDX, RDX);
                }
                c.a.store(true, RBX, reg(r) + 8, RDX);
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

/// Widening ("three different") arithmetic: SADDL/UADDL, SADDW/UADDW,
/// SSUBL/USUBL, SSUBW/USUBW, SMLAL/UMLAL, SMLSL/UMLSL, SMULL/UMULL (and
/// the "2" forms), ADDHN, SUBHN.
fn three_diff(c: &mut Ctx, i: u32, pc: u64) -> Option<()> {
    let q = bit(i, 30) == 1;
    let u = bit(i, 29) == 1;
    let size = bits(i, 23, 22) as usize;
    if size == 3 || !c.sse41 {
        return None;
    }
    let rm = bits(i, 20, 16);
    let rn = bits(i, 9, 5);
    let rd = bits(i, 4, 0);
    let opcode = bits(i, 15, 12);
    if !matches!(
        opcode,
        0b0000 | 0b0001 | 0b0010 | 0b0011 | 0b1000 | 0b1010 | 0b1100
    ) && !(matches!(opcode, 0b0100 | 0b0110) && !u)
    {
        return None;
    }
    let wide = size + 1; // index of the wide lane size
                         // Widens the low (or, with q, high) half of x.
    let widen = |c: &mut Ctx, x: u8| {
        if q {
            c.a.packed_imm(true, &[0x70], x, x, 0xEE);
        }
        let op = [0x20u8, 0x23, 0x25][size] + if u { 0x10 } else { 0 };
        c.a.packed(true, &[0x38, op], x, x);
    };
    let slow = vec![c.fp_enabled()];
    if matches!(opcode, 0b0100 | 0b0110) {
        // ADDHN/SUBHN: the high halves of wide sums, narrowed.
        c.vload(XA, rn, true);
        c.vload(XB, rm, true);
        let t = if opcode == 0b0100 { PADD } else { PSUB };
        c.a.packed(true, t[wide], XA, XB);
        let sh = [0x71u8, 0x72, 0x73][size];
        c.a.pshift_imm(sh, 2, XA, (8u8) << size);
        c.narrow(XA, 8 << size);
        c.store_narrow(rd, XA, q);
        c.slow_path(slow, pc, i);
        return Some(());
    }
    // n: wide already for the W forms.
    if matches!(opcode, 0b0001 | 0b0011) {
        c.vload(XA, rn, true);
    } else {
        c.vload(XA, rn, q);
        widen(c, XA);
    }
    c.vload(XB, rm, q);
    widen(c, XB);
    match opcode {
        0b0000 | 0b0001 => c.a.packed(true, PADD[wide], XA, XB),
        0b0010 | 0b0011 => c.a.packed(true, PSUB[wide], XA, XB),
        _ => {
            match size {
                0 => c.a.packed(true, &[0xD5], XA, XB),       // pmullw
                1 => c.a.packed(true, &[0x38, 0x40], XA, XB), // pmulld
                _ => {
                    // pmuludq / pmuldq on the low dword of each qword.
                    let op: &[u8] = if u { &[0xF4] } else { &[0x38, 0x28] };
                    c.a.packed(true, op, XA, XB);
                }
            }
            if opcode != 0b1100 {
                c.vload(XC, rd, true);
                let t = if opcode == 0b1000 { PADD } else { PSUB };
                c.a.packed(true, t[wide], XC, XA);
                c.a.movaps(XA, XC);
            }
        }
    }
    c.vstore(rd, XA, true);
    c.slow_path(slow, pc, i);
    Some(())
}
