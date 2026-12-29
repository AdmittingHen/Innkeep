// SPDX-License-Identifier: GPL-2.0-or-later
//! Advanced SIMD vector (and scalar-form) operations.

use super::{elem, f16_to_f32, set_elem, sext_e, undef, Fp};
use crate::cpu::{bit, bits, ones, Cpu, Exec};

/// Lane shape: element size and count.
fn shape(q: bool, size: u32, scalar: bool) -> (u32, usize) {
    let esize = 8u32 << size;
    let lanes = if scalar {
        1
    } else {
        (if q { 128 } else { 64 } / esize) as usize
    };
    (esize, lanes)
}

/// Saturates to a signed lane, noting saturation in FPSR.QC.
fn sat_signed(v: i128, esize: u32) -> u64 {
    let max = (1i128 << (esize - 1)) - 1;
    let min = -(1i128 << (esize - 1));
    if v < min || v > max {
        super::raise_qc();
    }
    (v.clamp(min, max) as i64 as u64) & ones(esize)
}

/// Saturates to an unsigned lane, noting saturation in FPSR.QC.
fn sat_unsigned(v: i128, esize: u32) -> u64 {
    let max = (1i128 << esize) - 1;
    if v < 0 || v > max {
        super::raise_qc();
    }
    v.clamp(0, max) as u64
}

/// The saturating doubling multiplies' high half: SQDMULH, SQRDMULH (with
/// `round`), and SQRDMLAH / SQRDMLSH (`acc` added or taken away first, at
/// double width). Inputs are lanes of `esize` bits.
fn sqdmulh(a: u64, b: u64, esize: u32, round: bool, acc: Option<(u64, bool)>) -> u64 {
    let (a, b) = (sext_e(a, esize) as i128, sext_e(b, esize) as i128);
    let mut p = 2 * a * b;
    if let Some((acc, sub)) = acc {
        let acc = (sext_e(acc, esize) as i128) << esize;
        p = if sub { acc - p } else { acc + p };
    }
    if round {
        p += 1i128 << (esize - 1);
    }
    sat_signed(p >> esize, esize)
}

/// SQDMULL / SQDMLAL / SQDMLSL on one lane: 2ab saturated to double
/// width, then added to or taken from `acc` with saturation.
fn sqdmull(a: u64, b: u64, esize: u32, acc: Option<(u64, bool)>) -> u64 {
    let wide = esize * 2;
    let p = sat_signed(
        2 * (sext_e(a, esize) as i128) * (sext_e(b, esize) as i128),
        wide,
    );
    match acc {
        None => p,
        Some((acc, sub)) => {
            let (acc, p) = (sext_e(acc, wide) as i128, sext_e(p, wide) as i128);
            sat_signed(if sub { acc - p } else { acc + p }, wide)
        }
    }
}

fn all(esize: u32, b: bool) -> u64 {
    if b {
        ones(esize)
    } else {
        0
    }
}

impl Cpu {
    fn lanes_map(
        &mut self,
        rd: u32,
        q: bool,
        esize: u32,
        lanes: usize,
        mut f: impl FnMut(usize) -> u64,
    ) {
        let mut r = 0u128;
        for e in 0..lanes {
            r = set_elem(r, esize, e, f(e));
        }
        if lanes == 1 && esize <= 64 {
            self.v[rd as usize] = r; // scalar: the rest is zeroed
        } else {
            self.set_vreg(rd, r, q);
        }
    }

    pub(crate) fn simd_three_same(&mut self, i: u32, scalar: bool) -> Exec {
        let q = bit(i, 30) == 1;
        let u = bit(i, 29) == 1;
        let size = bits(i, 23, 22);
        let opcode = bits(i, 15, 11);
        let (rd, rn, rm) = (bits(i, 4, 0), bits(i, 9, 5), bits(i, 20, 16));
        let n = self.vreg(rn);
        let m = self.vreg(rm);
        let d = self.vreg(rd);
        if opcode >= 0b11000 {
            return self.fp_three_same(i, scalar);
        }
        if opcode == 0b00011 {
            if scalar {
                return undef();
            }
            let r = match (u, size) {
                (false, 0) => n & m,
                (false, 1) => n & !m,
                (false, 2) => n | m,
                (false, _) => n | !m,
                (true, 0) => n ^ m,
                (true, 1) => (d & n) | (!d & m),
                (true, 2) => (d & !m) | (n & m),
                (true, _) => (d & m) | (n & !m),
            };
            self.set_vreg(rd, r, q);
            return Ok(());
        }
        if !scalar && size == 3 && !q {
            return undef();
        }
        let (esize, lanes) = shape(q, size, scalar);
        let pairwise = matches!(opcode, 0b10100 | 0b10101 | 0b10111);
        if scalar
            && (pairwise
                || matches!(
                    opcode,
                    0b10010
                        | 0b10011
                        | 0b01100
                        | 0b01101
                        | 0b01110
                        | 0b01111
                        | 0b00000
                        | 0b00010
                        | 0b00100
                ))
        {
            return undef();
        }
        let sx = |v: u64| sext_e(v, esize) as i128;
        let ux = |v: u64| i128::from(v & ones(esize));
        let ext = |v: u64| if u { ux(v) } else { sx(v) };
        let mut out = [0u64; 16];
        for (e, slot) in out.iter_mut().enumerate().take(lanes) {
            let (a, b) = if pairwise {
                let src = |k: usize| {
                    if k < lanes {
                        elem(n, esize, k)
                    } else {
                        elem(m, esize, k - lanes)
                    }
                };
                (src(2 * e), src(2 * e + 1))
            } else {
                (elem(n, esize, e), elem(m, esize, e))
            };
            let acc = elem(d, esize, e);
            *slot = match opcode {
                0b00000 => ((ext(a) + ext(b)) >> 1) as u64,
                0b00001 => {
                    if u {
                        sat_unsigned(ux(a) + ux(b), esize)
                    } else {
                        sat_signed(sx(a) + sx(b), esize)
                    }
                }
                0b00010 => ((ext(a) + ext(b) + 1) >> 1) as u64,
                0b00100 => ((ext(a) - ext(b)) >> 1) as u64,
                0b00101 => {
                    if u {
                        sat_unsigned(ux(a) - ux(b), esize)
                    } else {
                        sat_signed(sx(a) - sx(b), esize)
                    }
                }
                0b00110 => all(esize, ext(a) > ext(b)),
                0b00111 => all(esize, ext(a) >= ext(b)),
                0b01000..=0b01011 => {
                    // SSHL/USHL, SQSHL/UQSHL, SRSHL/URSHL, SQRSHL/UQRSHL:
                    // shift by the signed low byte of b (negative: right),
                    // rounding (bit 12) and saturating (bit 11).
                    let round = opcode & 2 != 0;
                    let saturate = opcode & 1 != 0;
                    if scalar && !saturate && esize != 64 {
                        return undef();
                    }
                    let sh = i32::from((b as u8) as i8);
                    let v = ext(a);
                    let r = if sh >= 0 {
                        let sh = sh as u32;
                        if sh >= esize {
                            if saturate && v != 0 {
                                // Saturates to the extreme of v's sign.
                                if v > 0 {
                                    1i128 << 100
                                } else {
                                    -(1i128 << 100)
                                }
                            } else {
                                0
                            }
                        } else {
                            v << sh
                        }
                    } else {
                        let s = ((-sh) as u32).min(esize + 1);
                        if round {
                            (v + (1i128 << (s - 1))) >> s
                        } else {
                            v >> s
                        }
                    };
                    if saturate {
                        if u {
                            sat_unsigned(r, esize)
                        } else {
                            sat_signed(r, esize)
                        }
                    } else {
                        r as u64
                    }
                }
                0b01100 => ext(a).max(ext(b)) as u64,
                0b01101 => ext(a).min(ext(b)) as u64,
                0b01110 => (ext(a) - ext(b)).unsigned_abs() as u64,
                0b01111 => acc.wrapping_add((ext(a) - ext(b)).unsigned_abs() as u64),
                0b10000 => {
                    if u {
                        a.wrapping_sub(b)
                    } else {
                        a.wrapping_add(b)
                    }
                }
                0b10001 => {
                    if u {
                        all(esize, a & ones(esize) == b & ones(esize))
                    } else {
                        all(esize, a & b & ones(esize) != 0)
                    }
                }
                0b10010 => {
                    if u {
                        acc.wrapping_sub(a.wrapping_mul(b))
                    } else {
                        acc.wrapping_add(a.wrapping_mul(b))
                    }
                }
                0b10011 => {
                    if u {
                        if esize != 8 {
                            return undef();
                        }
                        // PMUL: carry-less multiply of bytes.
                        (0..8).fold(
                            0u64,
                            |r, k| if (b >> k) & 1 == 1 { r ^ (a << k) } else { r },
                        )
                    } else {
                        a.wrapping_mul(b)
                    }
                }
                0b10100 => ext(a).max(ext(b)) as u64,
                0b10101 => ext(a).min(ext(b)) as u64,
                0b10111 if !u => a.wrapping_add(b),
                // SQDMULH / SQRDMULH.
                0b10110 if esize == 16 || esize == 32 => sqdmulh(a, b, esize, u, None),
                _ => return undef(),
            } & ones(esize);
        }
        self.lanes_map(rd, q, esize, lanes, |e| out[e]);
        Ok(())
    }

    fn fp_three_same(&mut self, i: u32, scalar: bool) -> Exec {
        let q = bit(i, 30) == 1;
        let u = bit(i, 29) == 1;
        let a_bit = bit(i, 23) == 1;
        let dbl = bit(i, 22) == 1;
        if dbl && !q && !scalar {
            return undef();
        }
        let opcode = bits(i, 15, 11);
        let (rd, rn, rm) = (bits(i, 4, 0), bits(i, 9, 5), bits(i, 20, 16));
        let esize = if dbl { 64 } else { 32 };
        let lanes = if scalar {
            1
        } else {
            (if q { 128 } else { 64 } / esize) as usize
        };
        let n = self.vreg(rn);
        let m = self.vreg(rm);
        let d = self.vreg(rd);
        let fp = self.fp();
        let pairwise =
            u && matches!(opcode, 0b11000 | 0b11110) || (u && opcode == 0b11010 && !a_bit);
        let mut out = [0u64; 4];
        for (e, slot) in out.iter_mut().enumerate().take(lanes) {
            let (x, y) = if pairwise {
                let src = |k: usize| {
                    if k < lanes {
                        elem(n, esize, k)
                    } else {
                        elem(m, esize, k - lanes)
                    }
                };
                (src(2 * e), src(2 * e + 1))
            } else {
                (elem(n, esize, e), elem(m, esize, e))
            };
            // FZ: denormal operands are zeros (raising IDC), except that
            // FMAX/FMIN/FMAXNM/FMINNM with a NaN operand leave them (as QEMU).
            let (x, y) = if matches!(opcode, 0b11000 | 0b11110) {
                (x, y) // max_min flushes them itself
            } else {
                (fp.din(x, dbl), fp.din(y, dbl))
            };
            // (The accumulator only for FMLA/FMLS.)
            let acc = elem(d, esize, e);
            let acc = if opcode == 0b11001 && !u {
                fp.din(acc, dbl)
            } else {
                acc
            };
            let cmp = |c: bool| all(esize, c);
            let fx = Fp::to_f64(x, dbl);
            let fy = Fp::to_f64(y, dbl);
            *slot = match (opcode, u, a_bit) {
                (0b11000, _, false) => fp.max_min(x, y, dbl, true, true),
                (0b11000, _, true) => fp.max_min(x, y, dbl, false, true),
                (0b11001, false, false) => fp.fma(acc, x, y, dbl),
                (0b11001, false, true) => fp.fma(acc, fp.neg(x, dbl), y, dbl),
                (0b11010, false, false) | (0b11010, true, false) => fp.add(x, y, dbl),
                (0b11010, false, true) => fp.sub(x, y, dbl),
                (0b11010, true, true) => fp.abs(fp.sub(x, y, dbl), dbl),
                (0b11011, true, false) => fp.mul(x, y, dbl),
                (0b11011, false, false) => fp.mulx(x, y, dbl),
                // Compares: FCMEQ is quiet, the ordered ones signal on
                // any NaN.
                (0b11100, false, false) => {
                    fp.compare_flags(x, y, dbl, false);
                    cmp(fx == fy)
                }
                (0b11100, true, false) => {
                    fp.compare_flags(x, y, dbl, true);
                    cmp(fx >= fy)
                }
                (0b11100, true, true) => {
                    fp.compare_flags(x, y, dbl, true);
                    cmp(fx > fy)
                }
                (0b11101, true, false) => {
                    fp.compare_flags(x, y, dbl, true);
                    cmp(fx.abs() >= fy.abs())
                }
                (0b11101, true, true) => {
                    fp.compare_flags(x, y, dbl, true);
                    cmp(fx.abs() > fy.abs())
                }
                (0b11110, _, false) => fp.max_min(x, y, dbl, true, false),
                (0b11110, _, true) => fp.max_min(x, y, dbl, false, false),
                (0b11111, true, false) => fp.div(x, y, dbl),
                (0b11111, false, false) => {
                    // FRECPS: 2 - x*y
                    let two = if dbl {
                        2.0f64.to_bits()
                    } else {
                        u64::from(2.0f32.to_bits())
                    };
                    fp.fma(two, fp.neg(x, dbl), y, dbl)
                }
                (0b11111, false, true) => {
                    // FRSQRTS: (3 - x*y) / 2
                    let three = if dbl {
                        3.0f64.to_bits()
                    } else {
                        u64::from(3.0f32.to_bits())
                    };
                    let half = if dbl {
                        0.5f64.to_bits()
                    } else {
                        u64::from(0.5f32.to_bits())
                    };
                    fp.mul(fp.fma(three, fp.neg(x, dbl), y, dbl), half, dbl)
                }
                _ => return undef(),
            };
        }
        self.lanes_map(rd, q, esize, lanes, |e| out[e]);
        Ok(())
    }

    pub(crate) fn simd_two_misc(&mut self, i: u32, scalar: bool) -> Exec {
        let q = bit(i, 30) == 1;
        let u = bit(i, 29) == 1;
        let size = bits(i, 23, 22);
        let opcode = bits(i, 16, 12);
        let (rd, rn) = (bits(i, 4, 0), bits(i, 9, 5));
        let n = self.vreg(rn);
        let d = self.vreg(rd);
        // FP forms: opcodes 01100-01111 and 1x1xx with size<1> selecting.
        let fp_op = matches!(opcode, 0b01100..=0b01111 if size >= 2)
            || matches!(opcode, 0b11000..=0b11111)
            || (matches!(opcode, 0b10110 | 0b10111) && !scalar);
        if fp_op {
            return self.fp_two_misc(i, scalar);
        }
        if !scalar && size == 3 && !q && !matches!(opcode, 0b10010..=0b10100) {
            return undef();
        }
        let (esize, lanes) = shape(q, size, scalar);
        match opcode {
            0b00000 | 0b00001 => {
                // REV64 / REV32 / REV16: reverse elements in containers.
                let container = match (opcode, u) {
                    (0, false) => 64,
                    (0, true) => 32,
                    (1, false) => 16,
                    _ => return undef(),
                };
                if esize >= container {
                    return undef();
                }
                let per = (container / esize) as usize;
                self.lanes_map(rd, q, esize, lanes, |e| {
                    let base = e / per * per;
                    elem(n, esize, base + per - 1 - (e - base))
                });
            }
            0b00010 | 0b00110 => {
                // SADDLP/UADDLP, SADALP/UADALP
                let out_esize = esize * 2;
                let out_lanes = lanes / 2;
                let ext = |v: u64| {
                    if u {
                        v as i128
                    } else {
                        sext_e(v, esize) as i128
                    }
                };
                self.lanes_map(rd, q, out_esize, out_lanes, |e| {
                    let s = ext(elem(n, esize, 2 * e)) + ext(elem(n, esize, 2 * e + 1));
                    let acc = if opcode == 0b00110 {
                        elem(d, out_esize, e)
                    } else {
                        0
                    };
                    acc.wrapping_add(s as u64) & ones(out_esize)
                });
            }
            0b00100 => {
                self.lanes_map(rd, q, esize, lanes, |e| {
                    let v = elem(n, esize, e);
                    if u {
                        u64::from((v << (64 - esize)).leading_zeros().min(esize))
                    } else {
                        // Bits after the sign that equal it: the leading
                        // zeros of x ^ (x >> 1) (whose top bit is 0), less 1.
                        let s = sext_e(v, esize) as u64;
                        let x = (s ^ ((s as i64 >> 1) as u64)) << (64 - esize);
                        u64::from(x.leading_zeros().min(esize) - 1)
                    }
                });
            }
            0b00101 => match (u, size) {
                (false, 0) => {
                    self.lanes_map(rd, q, 8, lanes, |e| u64::from(elem(n, 8, e).count_ones()))
                }
                (true, 0) => self.set_vreg(rd, !n, q),
                (true, 1) => self.lanes_map(rd, q, 8, if q { 16 } else { 8 }, |e| {
                    u64::from((elem(n, 8, e) as u8).reverse_bits())
                }),
                _ => return undef(),
            },
            0b00111 => {
                // SQABS / SQNEG
                self.lanes_map(rd, q, esize, lanes, |e| {
                    let v = sext_e(elem(n, esize, e), esize) as i128;
                    sat_signed(if u { -v } else { v.abs() }, esize)
                });
            }
            0b01000..=0b01010 => {
                self.lanes_map(rd, q, esize, lanes, |e| {
                    let v = sext_e(elem(n, esize, e), esize);
                    all(
                        esize,
                        match (opcode, u) {
                            (0b01000, false) => v > 0,
                            (0b01000, true) => v >= 0,
                            (0b01001, false) => v == 0,
                            (0b01001, true) => v <= 0,
                            _ => v < 0,
                        },
                    )
                });
            }
            0b01011 => {
                self.lanes_map(rd, q, esize, lanes, |e| {
                    let v = sext_e(elem(n, esize, e), esize);
                    (if u {
                        v.wrapping_neg()
                    } else {
                        v.wrapping_abs()
                    }) as u64
                });
            }
            0b10010 | 0b10100 => {
                // XTN/SQXTUN, SQXTN/UQXTN: narrow to half-size lanes, into
                // the upper half for the "2" forms.
                if size == 3 {
                    return undef();
                }
                let src_esize = esize * 2;
                let half_lanes = (64 / esize) as usize;
                // Bit 30 is 1 in every scalar encoding: no "2" form there.
                let q = q && !scalar;
                let mut r = if q { d } else { 0 };
                let base = if q { half_lanes } else { 0 };
                for e in 0..if scalar { 1 } else { half_lanes } {
                    let v = elem(n, src_esize, e);
                    let x = match (opcode, u) {
                        (0b10010, false) => v & ones(esize),
                        (0b10010, true) => sat_unsigned(sext_e(v, src_esize) as i128, esize),
                        (_, false) => sat_signed(sext_e(v, src_esize) as i128, esize),
                        (_, true) => sat_unsigned(v as i128, esize),
                    };
                    r = set_elem(r, esize, base + e, x);
                }
                if scalar {
                    self.v[rd as usize] = r & u128::from(ones(esize));
                } else {
                    self.v[rd as usize] = r;
                    if !q {
                        self.v[rd as usize] &= u128::from(u64::MAX);
                    }
                }
            }
            0b10011 if u => {
                // SHLL: widen and shift by the element size.
                let half = if q { (n >> 64) as u64 } else { n as u64 };
                let out_lanes = (64 / esize) as usize;
                self.lanes_map(rd, true, esize * 2, out_lanes, |e| {
                    elem(half as u128, esize, e) << esize
                });
            }
            _ => return undef(),
        }
        Ok(())
    }

    fn fp_two_misc(&mut self, i: u32, scalar: bool) -> Exec {
        let q = bit(i, 30) == 1;
        let u = bit(i, 29) == 1;
        let a_bit = bit(i, 23) == 1;
        let dbl = bit(i, 22) == 1;
        let opcode = bits(i, 16, 12);
        let (rd, rn) = (bits(i, 4, 0), bits(i, 9, 5));
        let n = self.vreg(rn);
        let fp = self.fp();
        if opcode == 0b10110 || opcode == 0b10111 {
            // FCVTN/FCVTN2 (narrow), FCVTL/FCVTL2 (widen); half<->single
            // or single<->double by sz.
            // (BFCVTN, size 10, needs FEAT_BF16, which isn't offered.)
            if u || a_bit {
                return undef();
            }
            let narrow = opcode == 0b10110;
            if narrow {
                let src_es = if dbl { 64 } else { 32 };
                let dst_es = src_es / 2;
                let lanes = (128 / src_es) as usize;
                let mut r = if q { self.vreg(rd) } else { 0 };
                let base = if q { lanes } else { 0 };
                for e in 0..lanes {
                    let v = elem(n, src_es, e);
                    let x = if dbl {
                        let f = f64::from_bits(v);
                        if f.is_nan() {
                            super::DEFAULT_NAN32 | ((v >> 32) & 0x8000_0000)
                        } else {
                            fp.to_single(Fp::to_f64(fp.din(v, true), true))
                        }
                    } else {
                        fp.to_half(f64::from(f32::from_bits(v as u32)))
                    };
                    r = set_elem(r, dst_es, base + e, x);
                }
                self.set_vreg(rd, r, q);
            } else {
                let dst_es = if dbl { 64 } else { 32 };
                let src_es = dst_es / 2;
                let lanes = (128 / dst_es) as usize;
                let src = if q { n >> 64 } else { n };
                self.lanes_map(rd, true, dst_es, lanes, |e| {
                    let v = elem(src, src_es, e);
                    if dbl {
                        f64::from(f32::from_bits(v as u32)).to_bits()
                    } else {
                        u64::from(f16_to_f32(v as u16).to_bits())
                    }
                });
            }
            return Ok(());
        }
        if dbl && !q && !scalar {
            return undef();
        }
        let esize = if dbl { 64 } else { 32 };
        let lanes = if scalar {
            1
        } else {
            (if q { 128 } else { 64 } / esize) as usize
        };
        let mut out = [0u64; 4];
        for (e, slot) in out.iter_mut().enumerate().take(lanes) {
            let x = elem(n, esize, e);
            let x = if matches!(opcode, 0b01100..=0b01110) && a_bit {
                fp.din(x, dbl)
            } else {
                x
            };
            let fx = Fp::to_f64(x, dbl);
            let cmp = |c: bool| all(esize, c);
            if matches!(opcode, 0b01100..=0b01110) && a_bit {
                // Compares with zero: FCMEQ quiet, the others signal.
                fp.compare_flags(x, 0, dbl, !(opcode == 0b01101 && !u));
            }
            *slot = match (opcode, u, a_bit) {
                (0b01100, false, true) => cmp(fx > 0.0),
                (0b01100, true, true) => cmp(fx >= 0.0),
                (0b01101, false, true) => cmp(fx == 0.0),
                (0b01101, true, true) => cmp(fx <= 0.0),
                (0b01110, false, true) => cmp(fx < 0.0),
                (0b01111, false, true) => fp.abs(x, dbl),
                (0b01111, true, true) => fp.neg(x, dbl),
                (0b11111, true, true) => fp.sqrt(x, dbl),
                (0b11000, false, false) => fp.round_int(x, dbl, 0),
                (0b11000, true, false) => fp.round_int(x, dbl, 4),
                (0b11000, false, true) => fp.round_int(x, dbl, 1),
                (0b11001, false, false) => fp.round_int(x, dbl, 2),
                (0b11001, false, true) => fp.round_int(x, dbl, 3),
                (0b11001, true, false) => {
                    // FRINTX: inexact when the value changes.
                    let r = fp.round_int(x, dbl, fp.rmode);
                    if !super::is_nan(x, dbl) && r != x {
                        fp.raise(super::IXC);
                    }
                    r
                }
                (0b11001, true, true) => fp.round_int(x, dbl, fp.rmode),
                (0b11010, _, false) => fp.to_int(x, dbl, 0, !u, dbl, 0),
                (0b11010, _, true) => fp.to_int(x, dbl, 1, !u, dbl, 0),
                (0b11011, _, false) => fp.to_int(x, dbl, 2, !u, dbl, 0),
                (0b11011, _, true) => fp.to_int(x, dbl, 3, !u, dbl, 0),
                (0b11100, _, false) => fp.to_int(x, dbl, 4, !u, dbl, 0),
                (0b11101, _, false) => fp.int_to_fp(x, !u, dbl, dbl, 0),
                (0b11101, false, true) => fp.recip_estimate(x, dbl),
                (0b11101, true, true) => fp.rsqrt_estimate(x, dbl),
                _ => return undef(),
            };
        }
        self.lanes_map(rd, q, esize, lanes, |e| out[e]);
        Ok(())
    }

    pub(crate) fn simd_across(&mut self, i: u32) -> Exec {
        let q = bit(i, 30) == 1;
        let u = bit(i, 29) == 1;
        let size = bits(i, 23, 22);
        let opcode = bits(i, 16, 12);
        let (rd, rn) = (bits(i, 4, 0), bits(i, 9, 5));
        let n = self.vreg(rn);
        if matches!(opcode, 0b01100 | 0b01111) {
            // FMAXNMV/FMINNMV/FMAXV/FMINV (single precision, 4 lanes).
            if !u || !q || size & 1 != 0 {
                return undef();
            }
            let fp = self.fp();
            let min = size & 2 != 0;
            let num = opcode == 0b01100;
            let f = |a: u64, b: u64| fp.max_min(a, b, false, !min, num);
            let r = f(
                f(elem(n, 32, 0), elem(n, 32, 1)),
                f(elem(n, 32, 2), elem(n, 32, 3)),
            );
            self.set_scalar(rd, r, 32);
            return Ok(());
        }
        if size == 3 || (size == 2 && !q) {
            return undef();
        }
        let (esize, lanes) = shape(q, size, false);
        let ext = |v: u64| {
            if u {
                v as i128
            } else {
                sext_e(v, esize) as i128
            }
        };
        let vals: Vec<i128> = (0..lanes).map(|e| ext(elem(n, esize, e))).collect();
        let (r, out_es) = match opcode {
            0b00011 => (vals.iter().sum::<i128>() as u64, esize * 2),
            0b01010 => (*vals.iter().max().expect("lanes") as u64, esize),
            0b11010 => (*vals.iter().min().expect("lanes") as u64, esize),
            0b11011 if !u => (vals.iter().sum::<i128>() as u64, esize),
            _ => return undef(),
        };
        self.set_scalar(rd, r, out_es);
        Ok(())
    }

    pub(crate) fn simd_scalar_pairwise(&mut self, i: u32) -> Exec {
        let u = bit(i, 29) == 1;
        let size = bits(i, 23, 22);
        let opcode = bits(i, 16, 12);
        let (rd, rn) = (bits(i, 4, 0), bits(i, 9, 5));
        let n = self.vreg(rn);
        if !u && opcode == 0b11011 && size == 3 {
            self.set_scalar(rd, elem(n, 64, 0).wrapping_add(elem(n, 64, 1)), 64);
            return Ok(());
        }
        if !u {
            return undef();
        }
        let dbl = size & 1 == 1;
        let esize = if dbl { 64 } else { 32 };
        let fp = self.fp();
        let (a, b) = (elem(n, esize, 0), elem(n, esize, 1));
        let min = size & 2 != 0;
        let r = match opcode {
            0b01100 => fp.max_min(a, b, dbl, !min, true),
            0b01101 if !min => fp.add(a, b, dbl),
            0b01111 => fp.max_min(a, b, dbl, !min, false),
            _ => return undef(),
        };
        self.set_scalar(rd, r, esize);
        Ok(())
    }

    pub(crate) fn simd_three_diff(&mut self, i: u32) -> Exec {
        let q = bit(i, 30) == 1;
        let u = bit(i, 29) == 1;
        let size = bits(i, 23, 22);
        if size == 3 {
            return undef();
        }
        let opcode = bits(i, 15, 12);
        let (rd, rn, rm) = (bits(i, 4, 0), bits(i, 9, 5), bits(i, 20, 16));
        let esize = 8u32 << size;
        let wide = esize * 2;
        let lanes = (64 / esize) as usize;
        let n = self.vreg(rn);
        let m = self.vreg(rm);
        let d = self.vreg(rd);
        let half = |v: u128| if q { v >> 64 } else { v };
        let ext = |v: u64, es: u32| {
            if u {
                i128::from(v & ones(es))
            } else {
                sext_e(v, es) as i128
            }
        };
        if matches!(opcode, 0b0100 | 0b0110) {
            // ADDHN/RADDHN/SUBHN: high halves of wide sums, narrowed.
            let mut r = if q { d } else { 0 };
            let base = if q { lanes } else { 0 };
            for e in 0..lanes {
                let (a, b) = (elem(n, wide, e), elem(m, wide, e));
                let mut s = if opcode == 0b0100 {
                    a.wrapping_add(b)
                } else {
                    a.wrapping_sub(b)
                } & ones(wide);
                if u {
                    s = s.wrapping_add(1 << (esize - 1)) & ones(wide);
                }
                r = set_elem(r, esize, base + e, s >> esize);
            }
            self.set_vreg(rd, r, true);
            if !q {
                self.v[rd as usize] &= u128::from(u64::MAX);
            }
            return Ok(());
        }
        let hn = half(n);
        let hm = half(m);
        self.lanes_map(rd, true, wide, lanes, |e| {
            let acc = elem(d, wide, e);
            let b = ext(elem(hm, esize, e), esize);
            let a_narrow = ext(elem(hn, esize, e), esize);
            let a_wide = ext(elem(n, wide, e), wide);
            let r: i128 = match opcode {
                0b0000 => a_narrow + b,
                0b0001 => a_wide + b,
                0b0010 => a_narrow - b,
                0b0011 => a_wide - b,
                0b0101 => acc as i128 + (a_narrow - b).abs(),
                0b0111 => (a_narrow - b).abs(),
                0b1000 => acc as i128 + a_narrow * b,
                0b1010 => acc as i128 - a_narrow * b,
                0b1100 => a_narrow * b,
                // SQDMULL, SQDMLAL, SQDMLSL: doubled, saturating.
                0b1101 | 0b1001 | 0b1011 if !u && esize > 8 => {
                    let p = sext_e(sat_signed(2 * a_narrow * b, wide), wide) as i128;
                    match opcode {
                        0b1101 => p,
                        0b1001 => sext_e(acc, wide) as i128 + p,
                        _ => sext_e(acc, wide) as i128 - p,
                    }
                }
                0b1110 if !u && esize == 8 => {
                    let (x, y) = (elem(hn, 8, e), elem(hm, 8, e));
                    (0..8).fold(0i128, |r, k| {
                        if (y >> k) & 1 == 1 {
                            r ^ ((x as i128) << k)
                        } else {
                            r
                        }
                    })
                }
                _ => return 0,
            };
            if matches!(opcode, 0b1001 | 0b1011) {
                return sat_signed(r, wide);
            }
            (r as u64) & ones(wide)
        });
        if !matches!(
            opcode,
            0b0000 | 0b0001 | 0b0010 | 0b0011 | 0b0101 | 0b0111 | 0b1000 | 0b1010 | 0b1100
        ) && !(opcode == 0b1110 && !u && esize == 8)
            && !(matches!(opcode, 0b1001 | 0b1011 | 0b1101) && !u && esize > 8)
        {
            return undef();
        }
        Ok(())
    }

    pub(crate) fn simd_shift_imm(&mut self, i: u32, scalar: bool) -> Exec {
        let q = bit(i, 30) == 1;
        let u = bit(i, 29) == 1;
        let immh = bits(i, 22, 19);
        let immhb = bits(i, 22, 16);
        let opcode = bits(i, 15, 11);
        let (rd, rn) = (bits(i, 4, 0), bits(i, 9, 5));
        if immh == 0 {
            return undef();
        }
        let hs = 31 - immh.leading_zeros();
        let esize = 8u32 << hs;
        let n = self.vreg(rn);
        let d = self.vreg(rd);
        let narrow = matches!(opcode, 0b10000..=0b10011);
        let widen = opcode == 0b10100;
        if (narrow || widen) && esize == 64 {
            return undef();
        }
        if !scalar && !narrow && !widen && esize == 64 && !q {
            return undef();
        }
        let rshift = 2 * esize - immhb;
        let lshift = immhb - esize;
        if widen {
            // SSHLL/USHLL (SXTL/UXTL).
            let src = if q { n >> 64 } else { n };
            let lanes = (64 / esize) as usize;
            self.lanes_map(rd, true, esize * 2, lanes, |e| {
                let v = elem(src, esize, e);
                let x = if u { v } else { sext_e(v, esize) as u64 };
                (x << lshift) & ones(esize * 2)
            });
            return Ok(());
        }
        if narrow {
            // SHRN/RSHRN/SQSHRN/UQSHRN/SQSHRUN/SQRSHRUN: from 2*esize lanes.
            let src_es = esize * 2;
            let lanes = if scalar { 1 } else { (64 / esize) as usize };
            let mut r = if q && !scalar { d } else { 0 };
            let base = if q && !scalar { lanes } else { 0 };
            for e in 0..lanes {
                let v = elem(n, src_es, e);
                let round = opcode & 1 == 1;
                // SHRN/RSHRN take plain bits; SQSHRUN and SQSHRN signed
                // input; UQSHRN unsigned.
                let plain = opcode < 0b10010 && !u;
                let signed_in = !plain && !(u && opcode >= 0b10010);
                let x = if signed_in {
                    sext_e(v, src_es) as i128
                } else {
                    v as i128
                };
                let shifted = (x + if round { 1i128 << (rshift - 1) } else { 0 }) >> rshift;
                let out = if plain {
                    (shifted as u64) & ones(esize)
                } else if u {
                    sat_unsigned(shifted, esize)
                } else {
                    sat_signed(shifted, esize)
                };
                r = set_elem(r, esize, base + e, out);
            }
            if scalar {
                self.v[rd as usize] = r & u128::from(ones(esize));
            } else {
                self.v[rd as usize] = if q { r } else { r & u128::from(u64::MAX) };
            }
            return Ok(());
        }
        let lanes = if scalar {
            1
        } else {
            (if q { 128 } else { 64 } / esize) as usize
        };
        let fp = self.fp();
        let mut out = [0u64; 16];
        for (e, slot) in out.iter_mut().enumerate().take(lanes) {
            let v = elem(n, esize, e);
            let acc = elem(d, esize, e);
            let sx = sext_e(v, esize) as i128;
            let ux = v as i128;
            let ext = if u { ux } else { sx };
            let rsh = |x: i128, round: bool| {
                (x + if round { 1i128 << (rshift - 1) } else { 0 }) >> rshift
            };
            *slot = match opcode {
                0b00000 => rsh(ext, false) as u64,
                0b00010 => acc.wrapping_add(rsh(ext, false) as u64),
                0b00100 => rsh(ext, true) as u64,
                0b00110 => acc.wrapping_add(rsh(ext, true) as u64),
                0b01000 if u => {
                    // SRI
                    let mask = if rshift >= esize {
                        0
                    } else {
                        ones(esize) >> rshift
                    };
                    (acc & !mask) | ((v >> rshift.min(63)) & mask)
                }
                0b01010 => {
                    if u {
                        // SLI
                        let mask = ones(esize) << lshift;
                        (acc & !mask) | ((v << lshift) & mask)
                    } else {
                        v << lshift
                    }
                }
                0b01110 => {
                    let x = ext << lshift;
                    if u {
                        sat_unsigned(x, esize)
                    } else {
                        sat_signed(x, esize)
                    }
                }
                0b01100 if u => sat_unsigned(sx << lshift, esize), // SQSHLU
                0b11100 => {
                    if esize < 32 {
                        return undef();
                    }
                    fp.int_to_fp(v, !u, esize == 64, esize == 64, rshift)
                }
                0b11111 => {
                    if esize < 32 {
                        return undef();
                    }
                    fp.to_int(v, esize == 64, 3, !u, esize == 64, rshift)
                }
                _ => return undef(),
            } & ones(esize);
        }
        self.lanes_map(rd, q, esize, lanes, |e| out[e]);
        Ok(())
    }

    pub(crate) fn simd_by_element(&mut self, i: u32, scalar: bool) -> Exec {
        let q = bit(i, 30) == 1;
        let u = bit(i, 29) == 1;
        let size = bits(i, 23, 22);
        let opcode = bits(i, 15, 12);
        let (l, mbit, h) = (bit(i, 21), bit(i, 20), bit(i, 11));
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let n = self.vreg(rn);
        let d = self.vreg(rd);
        let fp_op = matches!(opcode, 0b0001 | 0b0101 | 0b1001);
        if fp_op {
            let dbl = size & 1 == 1;
            if size < 2 || (dbl && l == 1) || (dbl && !q && !scalar) {
                return undef();
            }
            let rm = (mbit << 4) | bits(i, 19, 16);
            let index = if dbl { h } else { (h << 1) | l } as usize;
            let esize = if dbl { 64 } else { 32 };
            let lanes = if scalar {
                1
            } else {
                (if q { 128 } else { 64 } / esize) as usize
            };
            let y = elem(self.vreg(rm), esize, index);
            let fp = self.fp();
            let mut out = [0u64; 4];
            for (e, slot) in out.iter_mut().enumerate().take(lanes) {
                let x = elem(n, esize, e);
                let acc = elem(d, esize, e);
                *slot = match opcode {
                    0b0001 if !u => fp.fma(acc, x, y, dbl),
                    0b0101 if !u => fp.fma(acc, fp.neg(x, dbl), y, dbl),
                    0b1001 if u => fp.mulx(x, y, dbl),
                    0b1001 => fp.mul(x, y, dbl),
                    _ => return undef(),
                };
            }
            self.lanes_map(rd, q, esize, lanes, |e| out[e]);
            return Ok(());
        }
        let sq = matches!(opcode, 0b1100 | 0b1101 | 0b1111 | 0b0011 | 0b0111 | 0b1011);
        if scalar && !sq {
            return undef();
        }
        let (rm, index) = match size {
            1 => (bits(i, 19, 16), ((h << 2) | (l << 1) | mbit) as usize),
            2 => ((mbit << 4) | bits(i, 19, 16), ((h << 1) | l) as usize),
            _ => return undef(),
        };
        let esize = 8u32 << size;
        let y = elem(self.vreg(rm), esize, index);
        match opcode {
            0b0000 | 0b0100 | 0b1000 => {
                if (opcode != 0b1000) != u {
                    return undef();
                }
                let lanes = (if q { 128 } else { 64 } / esize) as usize;
                self.lanes_map(rd, q, esize, lanes, |e| {
                    let p = elem(n, esize, e).wrapping_mul(y);
                    let acc = elem(d, esize, e);
                    (match opcode {
                        0b0000 => acc.wrapping_add(p),
                        0b0100 => acc.wrapping_sub(p),
                        _ => p,
                    }) & ones(esize)
                });
            }
            0b1010 | 0b0010 | 0b0110 => {
                // SMULL/UMULL, SMLAL/UMLAL, SMLSL/UMLSL (by element).
                let wide = esize * 2;
                let lanes = (64 / esize) as usize;
                let src = if q { n >> 64 } else { n };
                let ext = |v: u64| {
                    if u {
                        v as i128
                    } else {
                        sext_e(v, esize) as i128
                    }
                };
                let yy = ext(y);
                self.lanes_map(rd, true, wide, lanes, |e| {
                    let p = ext(elem(src, esize, e)) * yy;
                    let acc = elem(d, wide, e) as i128;
                    ((match opcode {
                        0b1010 => p,
                        0b0010 => acc + p,
                        _ => acc - p,
                    }) as u64)
                        & ones(wide)
                });
            }
            // SQDMULH, SQRDMULH (U=0); SQRDMLAH (0b1101, U=1), SQRDMLSH
            // (0b1111, U=1).
            0b1100 | 0b1101 | 0b1111 => {
                let (round, acc) = match (opcode, u) {
                    (0b1100, false) => (false, None),
                    (0b1101, false) => (true, None),
                    (0b1101, true) => (true, Some(false)),
                    (0b1111, true) => (true, Some(true)),
                    _ => return undef(),
                };
                let lanes = if scalar {
                    1
                } else {
                    (if q { 128 } else { 64 } / esize) as usize
                };
                self.lanes_map(rd, q, esize, lanes, |e| {
                    let acc = acc.map(|sub| (elem(d, esize, e), sub));
                    sqdmulh(elem(n, esize, e), y, esize, round, acc)
                });
            }
            // SQDMULL, SQDMLAL, SQDMLSL (by element), Q=1 for the "2" forms.
            0b1011 | 0b0011 | 0b0111 => {
                if u {
                    return undef();
                }
                let wide = esize * 2;
                let acc = match opcode {
                    0b1011 => None,
                    0b0011 => Some(false),
                    _ => Some(true),
                };
                let (lanes, src) = if scalar {
                    (1, n)
                } else {
                    ((64 / esize) as usize, if q { n >> 64 } else { n })
                };
                self.lanes_map(rd, !scalar, wide, lanes, |e| {
                    let acc = acc.map(|sub| (elem(d, wide, e), sub));
                    sqdmull(elem(src, esize, e), y, esize, acc)
                });
            }
            _ => return undef(),
        }
        Ok(())
    }

    /// The "three same extra" group: SQRDMLAH and SQRDMLSH (ARMv8.1 RDM),
    /// vector and scalar.
    pub(crate) fn simd_three_same_extra(&mut self, i: u32, scalar: bool) -> Exec {
        let q = bit(i, 30) == 1;
        let u = bit(i, 29) == 1;
        let size = bits(i, 23, 22);
        let opcode = bits(i, 14, 11);
        if !u || !(size == 1 || size == 2) || opcode > 1 {
            return undef();
        }
        let (rd, rn, rm) = (bits(i, 4, 0), bits(i, 9, 5), bits(i, 20, 16));
        let (n, m, d) = (self.vreg(rn), self.vreg(rm), self.vreg(rd));
        let (esize, lanes) = shape(q, size, scalar);
        self.lanes_map(rd, q, esize, lanes, |e| {
            sqdmulh(
                elem(n, esize, e),
                elem(m, esize, e),
                esize,
                true,
                Some((elem(d, esize, e), opcode == 1)),
            )
        });
        Ok(())
    }
}
