// SPDX-License-Identifier: GPL-2.0-or-later
//! Floating point and Advanced SIMD (NEON): the V registers, FP and
//! vector loads/stores, scalar FP arithmetic and conversions, and the
//! vector integer and FP operations compilers and C libraries use.
//!
//! FP follows ARM's rules where they differ from the host's: NaN
//! propagation and the default NaN, signed zeros in max/min, saturating
//! conversions. Arithmetic is done in the host's round-to-nearest and then
//! moved to FPCR's rounding mode from the sign of its exact error; FPCR.FZ
//! flushes denormal inputs (raising IDC) and tiny results (raising UFC).

use crate::cpu::{bit, bits, extend, ones, sext, Cpu, Exception, Exec};

const DEFAULT_NAN32: u64 = 0x7FC0_0000;
const DEFAULT_NAN64: u64 = 0x7FF8_0000_0000_0000;

#[inline]
fn elem(v: u128, esize: u32, i: usize) -> u64 {
    ((v >> (esize as usize * i)) as u64) & ones(esize)
}

#[inline]
fn set_elem(v: u128, esize: u32, i: usize, x: u64) -> u128 {
    let sh = esize as usize * i;
    let mask = (ones(esize) as u128) << sh;
    (v & !mask) | (((x & ones(esize)) as u128) << sh)
}

fn sext_e(v: u64, esize: u32) -> i64 {
    sext(v & ones(esize), esize) as i64
}

fn undef<T>() -> Result<T, Exception> {
    Err(Exception::undefined())
}

// ---- scalar FP helpers on raw bits (dbl: 64-bit, else 32-bit) ----

fn is_nan(x: u64, dbl: bool) -> bool {
    if dbl {
        f64::from_bits(x).is_nan()
    } else {
        f32::from_bits(x as u32).is_nan()
    }
}

fn is_snan(x: u64, dbl: bool) -> bool {
    is_nan(x, dbl)
        && if dbl {
            x & (1 << 51) == 0
        } else {
            x & (1 << 22) == 0
        }
}

fn quiet(x: u64, dbl: bool) -> u64 {
    if dbl {
        x | (1 << 51)
    } else {
        x | (1 << 22)
    }
}

struct Fp {
    dn: bool,
    /// FPCR.FZ: denormals in and out are zeros.
    fz: bool,
    /// FPCR.AHP: half precision without infinities and NaNs.
    ahp: bool,
    rmode: u32,
    /// Exception flags raised (FPSR's IOC, DZC, OFC, UFC, IXC bits).
    flags: std::cell::Cell<u32>,
}

/// The next value up (`up`) or down from FP bits `r` (one ulp; zeros step
/// to the smallest denormal of the direction, infinities to the largest
/// finite value).
fn step(r: u64, dbl: bool, up: bool) -> u64 {
    let sign_bit: u64 = if dbl { 1 << 63 } else { 1 << 31 };
    let neg = r & sign_bit != 0;
    let mag = r & !sign_bit;
    if mag == 0 {
        return if up { 1 } else { sign_bit | 1 };
    }
    // Away from zero adds to the magnitude, towards zero takes from it.
    if up != neg {
        r + 1
    } else {
        r - 1
    }
}

/// A finite f64's magnitude as an integer times a power of two.
fn decompose(x: f64) -> (u128, i32) {
    let b = x.to_bits();
    let exp = ((b >> 52) & 0x7FF) as i32;
    let frac = u128::from(b & 0x000F_FFFF_FFFF_FFFF);
    if exp == 0 {
        (frac, -1074)
    } else {
        (frac | 1 << 52, exp - 1075)
    }
}

/// The sign (1.0, 0.0 or -1.0) of the exact sum of `terms`, summed into
/// a nonoverlapping expansion (Shewchuk's grow-expansion).
fn exact_sum_sign(terms: &[f64]) -> f64 {
    let mut e: Vec<f64> = Vec::with_capacity(terms.len());
    for &t in terms {
        let mut q = t;
        let mut h = Vec::with_capacity(e.len() + 1);
        for &x in &e {
            let s = q + x;
            let bb = s - q;
            let err = (q - (s - bb)) + (x - bb);
            if err != 0.0 {
                h.push(err);
            }
            q = s;
        }
        if q != 0.0 {
            h.push(q);
        }
        e = h;
    }
    e.last().map_or(0.0, |x| x.signum())
}

/// Compares m1 * 2^e1 with m2 * 2^e2: 1.0, 0.0 or -1.0.
fn cmp_scaled(m1: u128, e1: i32, m2: u128, e2: i32) -> f64 {
    let len = |m: u128| 128 - m.leading_zeros() as i32;
    match (m1 == 0, m2 == 0) {
        (true, true) => return 0.0,
        (true, false) => return -1.0,
        (false, true) => return 1.0,
        _ => {}
    }
    let (t1, t2) = (len(m1) + e1, len(m2) + e2);
    if t1 != t2 {
        return if t1 > t2 { 1.0 } else { -1.0 };
    }
    // Same top bit: line them up (the shift keeps them within 128 bits).
    let (a, b) = if e1 >= e2 {
        (m1 << (e1 - e2), m2)
    } else {
        (m1, m2 << (e2 - e1))
    };
    match a.cmp(&b) {
        std::cmp::Ordering::Greater => 1.0,
        std::cmp::Ordering::Less => -1.0,
        std::cmp::Ordering::Equal => 0.0,
    }
}

thread_local! {
    /// Exception flags of the FP contexts dropped during an instruction
    /// (vector instructions create theirs deep inside).
    static FP_RAISED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Notes that a saturating instruction saturated (FPSR.QC).
pub(crate) fn raise_qc() {
    FP_RAISED.with(|r| r.set(r.get() | 1 << 27));
}

impl Drop for Fp {
    fn drop(&mut self) {
        let f = self.flags.get();
        if f != 0 {
            FP_RAISED.with(|r| r.set(r.get() | f));
        }
    }
}

const IOC: u32 = 1;
const DZC: u32 = 2;
const OFC: u32 = 4;
const UFC: u32 = 8;
const IXC: u32 = 16;
const IDC: u32 = 128;
const MIN_NORMAL64: f64 = f64::MIN_POSITIVE;
const MIN_NORMAL32: f64 = f32::MIN_POSITIVE as f64;

/// The kinds of arithmetic whose flags [`Fp::arith_flags`] works out.
#[derive(Clone, Copy, PartialEq)]
enum Op {
    Add,
    Mul,
    Div,
    Sqrt,
    Fma,
}

impl Fp {
    fn raise(&self, f: u32) {
        self.flags.set(self.flags.get() | f);
    }

    /// The flags of an arithmetic result `r` from non-NaN operands, with
    /// round to nearest: invalid (a NaN came out), divide by zero,
    /// overflow, underflow (tiny before rounding, and inexact) and
    /// inexact. `ops` are the operands as f64 (exact for singles); `r`
    /// the result as f64. Exactness comes from error-free transformations
    /// (TwoSum, FMA residuals).
    /// Returns the exact result minus `r` (only its sign and whether it is
    /// zero mean anything), 0 for exact and special results.
    fn arith_flags(&self, op: Op, ops: &[f64], r: f64, dbl: bool) -> f64 {
        if r.is_nan() {
            self.raise(IOC);
            return 0.0;
        }
        let finite = ops.iter().all(|x| x.is_finite());
        if op == Op::Div && ops[1] == 0.0 && ops[0] != 0.0 && ops[0].is_finite() {
            self.raise(DZC);
            return 0.0;
        }
        if r.is_infinite() {
            if finite {
                self.raise(OFC | IXC);
                // The exact result was finite: nearer zero.
                return -r.signum();
            }
            return 0.0;
        }
        if !finite {
            return 0.0;
        }
        // The exact result minus the rounded one: only its sign and
        // whether it is zero matter. For singles the f64 computation is
        // the reference (exact for +, -, *).
        let two_sum = |x: f64, y: f64, s: f64| {
            let bb = s - x;
            (x - (s - bb)) + (y - bb)
        };
        // Products and quotients are checked in integers. Near the bottom
        // of the range FMA residuals aren't exact, so square roots are
        // checked 2^1000 higher and fused multiply-adds 2^600 higher.
        const UP: f64 = 4.149_515_568_880_993e180; // 2^600
        let exact_minus_r = if dbl {
            match op {
                Op::Add => two_sum(ops[0], ops[1], r),
                Op::Mul => {
                    // Exactly, in integers: |a|*|b| against |r|.
                    let ((ma, ea), (mb, eb)) = (decompose(ops[0]), decompose(ops[1]));
                    let (mr, er) = decompose(r);
                    let sign = if (ops[0] < 0.0) != (ops[1] < 0.0) {
                        -1.0
                    } else {
                        1.0
                    };
                    sign * cmp_scaled(ma * mb, ea + eb, mr, er)
                }
                Op::Div => {
                    // Exactly, in integers: |a|/|b| against |r|: |a| against |r|*|b|.
                    let ((ma, ea), (mb, eb)) = (decompose(ops[0]), decompose(ops[1]));
                    let (mr, er) = decompose(r);
                    let sign = if (ops[0] < 0.0) != (ops[1] < 0.0) {
                        -1.0
                    } else {
                        1.0
                    };
                    sign * cmp_scaled(ma, ea, mr * mb, er + eb)
                }
                Op::Sqrt if ops[0] < 1e-250 => {
                    let r2 = r * UP / 2f64.powi(100); // 2^500
                    (-r2).mul_add(r2, ops[0] * UP * 2f64.powi(400)) // a * 2^1000
                }
                Op::Sqrt => (-r).mul_add(r, ops[0]),
                Op::Fma => {
                    // a*b = p + ep exactly (TwoProduct), then the exact
                    // sign of p + ep + c - r from an expansion.
                    // Near the bottom of the range the TwoProduct residual
                    // isn't exact, so work 2^600 higher when that stays in
                    // range; with a huge addend the tiny product only
                    // breaks a tie.
                    const TINY: f64 = 1.4916681462400413e-154; // 2^-510
                    let (a, b, c, r) = (ops[0], ops[1], ops[2], r);
                    let p = a * b;
                    if p.abs() < TINY && a != 0.0 && b != 0.0 {
                        if c.abs().max(r.abs()) < f64::MAX / UP && (p * UP).abs() >= TINY {
                            let (a, c, r) = (a * UP, c * UP, r * UP);
                            let p = a * b;
                            let ep = a.mul_add(b, -p);
                            exact_sum_sign(&[ep, p, c, -r])
                        } else {
                            let s = exact_sum_sign(&[c, -r]);
                            if s != 0.0 {
                                s
                            } else {
                                (a * b.signum()).signum()
                            }
                        }
                    } else {
                        let ep = a.mul_add(b, -p);
                        exact_sum_sign(&[ep, p, c, -r])
                    }
                }
            }
        } else {
            let (reference, residual) = match op {
                Op::Add => {
                    let s = ops[0] + ops[1];
                    (s, two_sum(ops[0], ops[1], s))
                }
                Op::Mul => (ops[0] * ops[1], 0.0),
                Op::Div => {
                    let q = ops[0] / ops[1];
                    (q, (-q).mul_add(ops[1], ops[0]) * ops[1].signum())
                }
                Op::Sqrt => {
                    let q = ops[0].sqrt();
                    (q, (-q).mul_add(q, ops[0]))
                }
                // Single-precision products are exact in f64, so the
                // sign of a*b + c - r comes exactly from an expansion.
                Op::Fma => (r, exact_sum_sign(&[ops[0] * ops[1], ops[2], -r])),
            };
            let e = reference - r;
            if e == 0.0 {
                residual
            } else {
                e
            }
        };
        if exact_minus_r == 0.0 {
            return 0.0;
        }
        self.raise(IXC);
        let min = if dbl { MIN_NORMAL64 } else { MIN_NORMAL32 };
        // Tiny before rounding: the result is below the normal range, or
        // was rounded up to its bottom.
        if r.abs() < min || (r.abs() == min && exact_minus_r.signum() != r.signum()) {
            self.raise(UFC);
        }
        exact_minus_r
    }

    /// A double to single precision (not NaN), in FPCR's rounding mode,
    /// with its flags and FZ's flush of tiny results.
    fn to_single(&self, x: f64) -> u64 {
        let r = u64::from((x as f32).to_bits());
        self.finish(Op::Add, &[x, 0.0], r, false)
    }

    /// A single or double (as f64, exact) to half precision, in FPCR's
    /// rounding mode, raising inexact, underflow and overflow. NaNs keep
    /// their top payload bits, quieted (or become the default NaN).
    fn to_half(&self, x: f64) -> u64 {
        if self.ahp {
            return self.to_half_ahp(x);
        }
        if x.is_nan() {
            if self.dn {
                return 0x7E00;
            }
            return u64::from(f32_to_f16(x as f32)) | 0x200;
        }
        let sign: u64 = if x.is_sign_negative() { 0x8000 } else { 0 };
        let a = x.abs();
        if a.is_infinite() {
            return sign | 0x7C00;
        }
        if a == 0.0 {
            return sign;
        }
        let neg = sign != 0;
        let mode = self.rmode;
        let round = |q: f64| match mode {
            1 => {
                if neg {
                    q.floor()
                } else {
                    q.ceil()
                }
            }
            2 => {
                if neg {
                    q.ceil()
                } else {
                    q.floor()
                }
            }
            3 => q.floor(),
            _ => q.round_ties_even(),
        };
        let min_normal = 2f64.powi(-14);
        let e = if a < min_normal {
            -14
        } else {
            a.log2().floor() as i32
        };
        // Guard log2's rounding: the exponent with 2^e <= a < 2^(e+1).
        let e = if a < min_normal {
            -14
        } else if 2f64.powi(e) > a {
            e - 1
        } else if 2f64.powi(e + 1) <= a {
            e + 1
        } else {
            e
        };
        let quantum = 2f64.powi(e - 10);
        let q = a / quantum;
        let n = round(q);
        let inexact = n != q;
        let v = n * quantum;
        if inexact {
            self.raise(IXC);
            if a < min_normal {
                self.raise(UFC);
            }
        }
        if v >= 65536.0 {
            self.raise(OFC | IXC);
            let to_max = mode == 3 || (mode == 1 && neg) || (mode == 2 && !neg);
            return sign | if to_max { 0x7BFF } else { 0x7C00 };
        }
        if v < min_normal {
            return sign | n as u64; // denormal (or, at 1024, the smallest normal)
        }
        let ev = if v >= 2f64.powi(e + 1) { e + 1 } else { e };
        let frac = (v / 2f64.powi(ev - 10)) as u64 - 1024;
        sign | ((ev + 15) as u64) << 10 | frac
    }

    /// FRECPE: ARM's reciprocal estimate (FPRecipEstimate), bit for bit.
    fn recip_estimate(&self, a: u64, dbl: bool) -> u64 {
        let a = self.din(a, dbl);
        if let Some(n) = self.nans(&[a], dbl) {
            self.snan_flags(&[a], dbl);
            return n;
        }
        let (n, f) = if dbl { (64u32, 52u32) } else { (32, 23) };
        let sign_bit = 1u64 << (n - 1);
        let sign = a & sign_bit != 0;
        let x = Self::to_f64(a, dbl).abs();
        let inf = if dbl {
            0x7FF0_0000_0000_0000
        } else {
            0x7F80_0000
        };
        let max_normal = if dbl {
            0x7FEF_FFFF_FFFF_FFFF
        } else {
            0x7F7F_FFFF
        };
        let sbit = if sign { sign_bit } else { 0 };
        if x.is_infinite() {
            return sbit;
        }
        if x == 0.0 {
            self.raise(DZC);
            return sbit | inf;
        }
        let tiny = if dbl {
            2f64.powi(-1024)
        } else {
            2f64.powi(-128)
        };
        if x < tiny {
            self.raise(OFC | IXC);
            let to_inf = match self.rmode {
                0 => true,
                1 => !sign,
                2 => sign,
                _ => false,
            };
            return sbit | if to_inf { inf } else { max_normal };
        }
        if self.fz && x >= if dbl { 2f64.powi(1022) } else { 2f64.powi(126) } {
            self.raise(UFC);
            return sbit;
        }
        let mut exp = ((a >> f) & ((1 << (n - 1 - f)) - 1)) as i64;
        let mut frac = a & ((1 << f) - 1);
        if exp == 0 {
            if frac >> (f - 1) == 0 {
                exp = -1;
                frac = (frac << 2) & ((1 << f) - 1);
            } else {
                frac = (frac << 1) & ((1 << f) - 1);
            }
        }
        let scaled = 256 | (frac >> (f - 8));
        let mut result_exp = if dbl { 2045 - exp } else { 253 - exp };
        let est = {
            let a = scaled * 2 + 1;
            let b = (1u64 << 19) / a;
            b.div_ceil(2)
        };
        let mut fraction = (est & 0xFF) << (f - 8);
        if result_exp == 0 {
            fraction = (1 << (f - 1)) | (fraction >> 1);
        } else if result_exp == -1 {
            fraction = (1 << (f - 2)) | (fraction >> 2);
            result_exp = 0;
        }
        sbit | ((result_exp as u64) << f) | fraction
    }

    /// FRSQRTE: ARM's reciprocal square root estimate (FPRSqrtEstimate).
    fn rsqrt_estimate(&self, a: u64, dbl: bool) -> u64 {
        let a = self.din(a, dbl);
        if let Some(n) = self.nans(&[a], dbl) {
            self.snan_flags(&[a], dbl);
            return n;
        }
        let (n, f) = if dbl { (64u32, 52u32) } else { (32, 23) };
        let sign_bit = 1u64 << (n - 1);
        let sign = a & sign_bit != 0;
        let x = Self::to_f64(a, dbl).abs();
        let inf = if dbl {
            0x7FF0_0000_0000_0000
        } else {
            0x7F80_0000
        };
        if x == 0.0 {
            self.raise(DZC);
            return if sign { sign_bit } else { 0 } | inf;
        }
        if sign {
            self.raise(IOC);
            return self.default_nan(dbl);
        }
        if x.is_infinite() {
            return 0;
        }
        let mut exp = ((a >> f) & ((1 << (n - 1 - f)) - 1)) as i64;
        let mut frac = a & ((1 << f) - 1);
        if exp == 0 {
            while frac >> (f - 1) == 0 {
                frac = (frac << 1) & ((1 << f) - 1);
                exp -= 1;
            }
            frac = (frac << 1) & ((1 << f) - 1);
        }
        let scaled = if exp & 1 == 0 {
            256 | (frac >> (f - 8))
        } else {
            128 | (frac >> (f - 7))
        };
        let result_exp = if dbl {
            (3068 - exp) / 2
        } else {
            (380 - exp) / 2
        };
        let est = {
            let mut a = scaled;
            if a < 256 {
                a = a * 2 + 1;
            } else {
                a = (a >> 1) << 1;
                a = (a + 1) * 2;
            }
            let mut b = 512u64;
            while a * (b + 1) * (b + 1) < (1 << 28) {
                b += 1;
            }
            b.div_ceil(2)
        };
        ((result_exp as u64) << f) | ((est & 0xFF) << (f - 8))
    }

    /// Alternative half precision: exponent 31 is ordinary numbers (up
    /// to 131008); NaNs become zero and infinities and overflows the
    /// largest value, raising invalid.
    fn to_half_ahp(&self, x: f64) -> u64 {
        let sign: u64 = if x.is_sign_negative() { 0x8000 } else { 0 };
        if x.is_nan() {
            self.raise(IOC);
            return 0;
        }
        if x.is_infinite() {
            self.raise(IOC);
            return sign | 0x7FFF;
        }
        let a = x.abs();
        if a == 0.0 {
            return sign;
        }
        let neg = sign != 0;
        let mode = self.rmode;
        let round = |q: f64| match mode {
            1 => {
                if neg {
                    q.floor()
                } else {
                    q.ceil()
                }
            }
            2 => {
                if neg {
                    q.ceil()
                } else {
                    q.floor()
                }
            }
            3 => q.floor(),
            _ => q.round_ties_even(),
        };
        let min_normal = 2f64.powi(-14);
        let mut e = if a < min_normal {
            -14
        } else {
            a.log2().floor() as i32
        };
        if a >= min_normal {
            if 2f64.powi(e) > a {
                e -= 1;
            } else if 2f64.powi(e + 1) <= a {
                e += 1;
            }
        }
        let quantum = 2f64.powi(e - 10);
        let q = a / quantum;
        let n = round(q);
        let v = n * quantum;
        if v >= 131072.0 {
            self.raise(IOC);
            return sign | 0x7FFF;
        }
        if n != q {
            self.raise(IXC);
            if a < min_normal {
                self.raise(UFC);
            }
        }
        if v < min_normal {
            return sign | n as u64;
        }
        let ev = if v >= 2f64.powi(e + 1) { e + 1 } else { e };
        let frac = (v / 2f64.powi(ev - 10)) as u64 - 1024;
        sign | ((ev + 15) as u64) << 10 | frac
    }

    /// A denormal input under FZ: a zero of its sign, raising IDC.
    fn din(&self, a: u64, dbl: bool) -> u64 {
        if !self.fz {
            return a;
        }
        let (exp, frac, sign) = if dbl {
            ((a >> 52) & 0x7FF, a & ((1 << 52) - 1), a & (1 << 63))
        } else {
            ((a >> 23) & 0xFF, a & ((1 << 23) - 1), a & (1 << 31))
        };
        if exp == 0 && frac != 0 {
            self.raise(IDC);
            sign
        } else {
            a
        }
    }

    /// Finishes an arithmetic result `r` (rounded to nearest by the host):
    /// flags, FPCR's rounding mode, and FZ's flush of tiny results.
    fn finish(&self, op: Op, ops: &[f64], r: u64, dbl: bool) -> u64 {
        let before = self.flags.get();
        let e = self.arith_flags(op, ops, Self::to_f64(r, dbl), dbl);
        let mut r = r;
        // An exact zero sum of addends that aren't both +0 is -0 when
        // rounding towards minus infinity (the host gave +0).
        if self.rmode == 2 && e == 0.0 && r == 0 {
            let neg = |x: f64| x.is_sign_negative();
            let minus = match op {
                Op::Add => neg(ops[0]) || neg(ops[1]),
                Op::Fma => (neg(ops[0]) != neg(ops[1])) || neg(ops[2]),
                _ => false,
            };
            if minus {
                r = if dbl { 1 << 63 } else { 1 << 31 };
            }
        }
        if e != 0.0 && !is_nan(r, dbl) {
            let neg = Self::sign(r, dbl);
            let up = match self.rmode {
                1 => e > 0.0,
                2 => false,
                3 => neg && e > 0.0,
                _ => false,
            };
            let down = match self.rmode {
                2 => e < 0.0,
                3 => !neg && e < 0.0,
                _ => false,
            };
            if up || down {
                let was_inf = Self::to_f64(r, dbl).is_infinite();
                r = step(r, dbl, up);
                if !was_inf && Self::to_f64(r, dbl).is_infinite() {
                    self.raise(OFC);
                }
            }
        }
        if self.fz {
            let tiny_now = self.flags.get() & UFC != 0 && before & UFC == 0;
            let x = Self::to_f64(r, dbl);
            let min = if dbl { MIN_NORMAL64 } else { MIN_NORMAL32 };
            if (tiny_now || (x != 0.0 && x.abs() < min)) && !x.is_nan() {
                r = if Self::sign(r, dbl) {
                    if dbl {
                        1 << 63
                    } else {
                        1 << 31
                    }
                } else {
                    0
                };
                self.flags
                    .set(before | UFC | (self.flags.get() & !(UFC | IXC) & !before));
            }
        }
        r
    }

    /// Invalid operation for signalling NaN operands.
    fn snan_flags(&self, ops: &[u64], dbl: bool) {
        if ops.iter().any(|&x| is_snan(x, dbl)) {
            self.raise(IOC);
        }
    }

    fn default_nan(&self, dbl: bool) -> u64 {
        if dbl {
            DEFAULT_NAN64
        } else {
            DEFAULT_NAN32
        }
    }

    /// ProcessNaNs over the operands, in order.
    fn nans(&self, ops: &[u64], dbl: bool) -> Option<u64> {
        let pick = ops
            .iter()
            .find(|&&x| is_snan(x, dbl))
            .or_else(|| ops.iter().find(|&&x| is_nan(x, dbl)))?;
        Some(if self.dn {
            self.default_nan(dbl)
        } else {
            quiet(*pick, dbl)
        })
    }

    fn result(&self, r: u64, ops: &[u64], dbl: bool) -> u64 {
        if is_nan(r, dbl) {
            self.nans(ops, dbl).unwrap_or(self.default_nan(dbl))
        } else {
            r
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn bin(
        &self,
        a: u64,
        b: u64,
        dbl: bool,
        op: Op,
        negate_b: bool,
        f32op: fn(f32, f32) -> f32,
        f64op: fn(f64, f64) -> f64,
    ) -> u64 {
        let (a, b) = (self.din(a, dbl), self.din(b, dbl));
        if let Some(n) = self.nans(&[a, b], dbl) {
            self.snan_flags(&[a, b], dbl);
            return n;
        }
        let r = if dbl {
            f64op(f64::from_bits(a), f64::from_bits(b)).to_bits()
        } else {
            u64::from(f32op(f32::from_bits(a as u32), f32::from_bits(b as u32)).to_bits())
        };
        let (x, mut y) = (Self::to_f64(a, dbl), Self::to_f64(b, dbl));
        if negate_b {
            y = -y;
        }
        let r = self.finish(op, &[x, y], r, dbl);
        self.result(r, &[a, b], dbl)
    }

    fn add(&self, a: u64, b: u64, dbl: bool) -> u64 {
        self.bin(a, b, dbl, Op::Add, false, |x, y| x + y, |x, y| x + y)
    }
    fn sub(&self, a: u64, b: u64, dbl: bool) -> u64 {
        self.bin(a, b, dbl, Op::Add, true, |x, y| x - y, |x, y| x - y)
    }
    fn mul(&self, a: u64, b: u64, dbl: bool) -> u64 {
        self.bin(a, b, dbl, Op::Mul, false, |x, y| x * y, |x, y| x * y)
    }
    /// FMULX: as FMUL, except that infinity times zero is 2 (of the
    /// product's sign) rather than invalid.
    fn mulx(&self, a: u64, b: u64, dbl: bool) -> u64 {
        let (fa, fb) = (self.din(a, dbl), self.din(b, dbl));
        let (x, y) = (Self::to_f64(fa, dbl), Self::to_f64(fb, dbl));
        if !x.is_nan()
            && !y.is_nan()
            && ((x.is_infinite() && y == 0.0) || (x == 0.0 && y.is_infinite()))
        {
            let neg = Self::sign(fa, dbl) != Self::sign(fb, dbl);
            let two = if dbl {
                2.0f64.to_bits()
            } else {
                u64::from(2.0f32.to_bits())
            };
            return if neg { self.neg(two, dbl) } else { two };
        }
        self.mul(a, b, dbl)
    }

    fn div(&self, a: u64, b: u64, dbl: bool) -> u64 {
        self.bin(a, b, dbl, Op::Div, false, |x, y| x / y, |x, y| x / y)
    }

    fn neg(&self, a: u64, dbl: bool) -> u64 {
        a ^ if dbl { 1 << 63 } else { 1 << 31 }
    }

    fn abs(&self, a: u64, dbl: bool) -> u64 {
        a & if dbl { !(1u64 << 63) } else { 0x7FFF_FFFF }
    }

    /// a*b + c, fused.
    fn fma(&self, c: u64, a: u64, b: u64, dbl: bool) -> u64 {
        let (c, a, b) = (self.din(c, dbl), self.din(a, dbl), self.din(b, dbl));
        if let Some(n) = self.nans(&[c, a, b], dbl) {
            self.snan_flags(&[c, a, b], dbl);
            // inf * 0 is invalid even with a quiet NaN addend, and then
            // gives the default NaN (FPMulAdd).
            let (x, y) = (Self::to_f64(a, dbl), Self::to_f64(b, dbl));
            if (x.is_infinite() && y == 0.0) || (x == 0.0 && y.is_infinite()) {
                self.raise(IOC);
                if !is_snan(c, dbl) {
                    return self.default_nan(dbl);
                }
            }
            return n;
        }
        let r = if dbl {
            f64::from_bits(a)
                .mul_add(f64::from_bits(b), f64::from_bits(c))
                .to_bits()
        } else {
            u64::from(
                f32::from_bits(a as u32)
                    .mul_add(f32::from_bits(b as u32), f32::from_bits(c as u32))
                    .to_bits(),
            )
        };
        let ops = [
            Self::to_f64(a, dbl),
            Self::to_f64(b, dbl),
            Self::to_f64(c, dbl),
        ];
        let r = self.finish(Op::Fma, &ops, r, dbl);
        self.result(r, &[c, a, b], dbl)
    }

    fn sqrt(&self, a: u64, dbl: bool) -> u64 {
        let a = self.din(a, dbl);
        if let Some(n) = self.nans(&[a], dbl) {
            self.snan_flags(&[a], dbl);
            return n;
        }
        let r = if dbl {
            f64::from_bits(a).sqrt().to_bits()
        } else {
            u64::from(f32::from_bits(a as u32).sqrt().to_bits())
        };
        let r = self.finish(Op::Sqrt, &[Self::to_f64(a, dbl)], r, dbl);
        self.result(r, &[a], dbl)
    }

    fn to_f64(a: u64, dbl: bool) -> f64 {
        if dbl {
            f64::from_bits(a)
        } else {
            f64::from(f32::from_bits(a as u32))
        }
    }

    fn sign(a: u64, dbl: bool) -> bool {
        if dbl {
            a >> 63 != 0
        } else {
            (a >> 31) & 1 != 0
        }
    }

    fn max_min(&self, a: u64, b: u64, dbl: bool, max: bool, num: bool) -> u64 {
        // FZ flushes denormal operands, unless a NaN is involved (as QEMU).
        let (a, b) = if is_nan(a, dbl) || is_nan(b, dbl) {
            (a, b)
        } else {
            (self.din(a, dbl), self.din(b, dbl))
        };
        if num {
            self.snan_flags(&[a, b], dbl);
            // maxNum/minNum: a quiet NaN loses to a number.
            let qa = is_nan(a, dbl) && !is_snan(a, dbl);
            let qb = is_nan(b, dbl) && !is_snan(b, dbl);
            if qa && !is_nan(b, dbl) {
                return b;
            }
            if qb && !is_nan(a, dbl) {
                return a;
            }
        }
        if let Some(n) = self.nans(&[a, b], dbl) {
            self.snan_flags(&[a, b], dbl);
            return n;
        }
        let (x, y) = (Self::to_f64(a, dbl), Self::to_f64(b, dbl));
        if x == 0.0 && y == 0.0 {
            // +0 beats -0 for max, -0 for min.
            let (sa, sb) = (Self::sign(a, dbl), Self::sign(b, dbl));
            return if max == (sa && !sb) { b } else { a };
        }
        if (x > y) == max {
            a
        } else {
            b
        }
    }

    /// NZCV for FCMP (FCMPE when `signal`: any NaN is invalid), raising
    /// the flags.
    fn compare_flags(&self, a: u64, b: u64, dbl: bool, signal: bool) -> u32 {
        let (a, b) = (self.din(a, dbl), self.din(b, dbl));
        let any_nan = is_nan(a, dbl) || is_nan(b, dbl);
        if (signal && any_nan) || is_snan(a, dbl) || is_snan(b, dbl) {
            self.raise(IOC);
        }
        Self::compare(a, b, dbl)
    }

    /// NZCV for FCMP.
    fn compare(a: u64, b: u64, dbl: bool) -> u32 {
        let (x, y) = (Self::to_f64(a, dbl), Self::to_f64(b, dbl));
        if x.is_nan() || y.is_nan() {
            0b0011
        } else if x == y {
            0b0110
        } else if x < y {
            0b1000
        } else {
            0b0010
        }
    }

    /// Rounds to an integral value: rmode 0 nearest-even, 1 +inf, 2 -inf,
    /// 3 zero, 4 nearest-away.
    fn round_int(&self, a: u64, dbl: bool, rmode: u32) -> u64 {
        let a = self.din(a, dbl);
        if let Some(n) = self.nans(&[a], dbl) {
            self.snan_flags(&[a], dbl);
            return n;
        }
        fn r64(x: f64, m: u32) -> f64 {
            match m {
                0 => x.round_ties_even(),
                1 => x.ceil(),
                2 => x.floor(),
                3 => x.trunc(),
                _ => x.round(),
            }
        }
        fn r32(x: f32, m: u32) -> f32 {
            match m {
                0 => x.round_ties_even(),
                1 => x.ceil(),
                2 => x.floor(),
                3 => x.trunc(),
                _ => x.round(),
            }
        }
        if dbl {
            r64(f64::from_bits(a), rmode).to_bits()
        } else {
            u64::from(r32(f32::from_bits(a as u32), rmode).to_bits())
        }
    }

    /// FP to integer, saturating, NaN to 0.
    fn to_int(&self, a: u64, dbl: bool, rmode: u32, signed: bool, size64: bool, fbits: u32) -> u64 {
        let a = self.din(a, dbl);
        let mut x = Self::to_f64(a, dbl);
        if fbits > 0 {
            x *= (2.0f64).powi(fbits as i32);
        }
        // Single-precision values are exact as f64, so rounding there is
        // the same.
        let unrounded = x;
        let x = match rmode {
            0 => x.round_ties_even(),
            1 => x.ceil(),
            2 => x.floor(),
            3 => x.trunc(),
            _ => x.round(),
        };
        // Out of range (or NaN): saturated, invalid; else inexact if
        // rounding changed the value.
        let (lo, hi) = match (signed, size64) {
            (true, true) => (-9_223_372_036_854_775_808.0, 9_223_372_036_854_775_808.0),
            (true, false) => (-2_147_483_648.0, 2_147_483_648.0),
            (false, true) => (0.0, 18_446_744_073_709_551_616.0),
            (false, false) => (0.0, 4_294_967_296.0),
        };
        if x.is_nan() || x < lo || x >= hi {
            self.raise(IOC);
        } else if x != unrounded {
            self.raise(IXC);
        }
        match (signed, size64) {
            (true, true) => x as i64 as u64,
            (true, false) => x as i32 as u32 as u64,
            (false, true) => x as u64,
            (false, false) => x as u32 as u64,
        }
    }

    /// Integer (or fixed point with `fbits` fraction bits) to FP, in
    /// FPCR's rounding mode, raising inexact when the value doesn't fit.
    fn int_to_fp(&self, v: u64, signed: bool, size64: bool, dbl: bool, fbits: u32) -> u64 {
        let mut r = Self::from_int(v, signed, size64, dbl, fbits);
        let exact: i128 = match (signed, size64) {
            (true, true) => i128::from(v as i64),
            (true, false) => i128::from(v as u32 as i32),
            (false, true) => i128::from(v),
            (false, false) => i128::from(v as u32),
        };
        // r * 2^fbits is the integer rounded to r's precision.
        let back = Self::to_f64(r, dbl) * (2.0f64).powi(fbits as i32);
        let diff = exact - back as i128;
        if diff != 0 {
            self.raise(IXC);
            let neg = exact < 0;
            let up = match self.rmode {
                1 => diff > 0,
                3 => neg && diff > 0,
                _ => false,
            };
            let down = match self.rmode {
                2 => diff < 0,
                3 => !neg && diff < 0,
                _ => false,
            };
            if up || down {
                r = step(r, dbl, up);
            }
        }
        r
    }

    fn from_int(v: u64, signed: bool, size64: bool, dbl: bool, fbits: u32) -> u64 {
        let scale = (2.0f64).powi(-(fbits as i32));
        if dbl {
            let x = match (signed, size64) {
                (true, true) => v as i64 as f64,
                (true, false) => v as u32 as i32 as f64,
                (false, true) => v as f64,
                (false, false) => v as u32 as f64,
            };
            (if fbits > 0 { x * scale } else { x }).to_bits()
        } else {
            let x = match (signed, size64) {
                (true, true) => v as i64 as f32,
                (true, false) => v as u32 as i32 as f32,
                (false, true) => v as f32,
                (false, false) => v as u32 as f32,
            };
            u64::from((if fbits > 0 { x * scale as f32 } else { x }).to_bits())
        }
    }
}

/// Half precision to single.
fn f16_to_f32(h: u16) -> f32 {
    let sign = u32::from(h >> 15) << 31;
    let exp = u32::from((h >> 10) & 0x1F);
    let frac = u32::from(h & 0x3FF);
    let bits = match exp {
        0 if frac == 0 => sign,
        0 => {
            // Subnormal: normalise.
            let mut e = 127 - 15 + 1;
            let mut f = frac;
            while f & 0x400 == 0 {
                f <<= 1;
                e -= 1;
            }
            sign | ((e as u32) << 23) | ((f & 0x3FF) << 13)
        }
        0x1F => sign | 0x7F80_0000 | (frac << 13) | if frac != 0 { 0x40_0000 } else { 0 },
        _ => sign | ((exp + 127 - 15) << 23) | (frac << 13),
    };
    f32::from_bits(bits)
}

/// Single to half precision, rounding to nearest even.
fn f32_to_f16(x: f32) -> u16 {
    let b = x.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xFF) as i32;
    let frac = b & 0x7F_FFFF;
    if exp == 0xFF {
        return sign
            | 0x7C00
            | if frac != 0 {
                0x200 | (frac >> 13) as u16
            } else {
                0
            };
    }
    let e = exp - 127 + 15;
    if e >= 0x1F {
        return sign | 0x7C00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = frac | 0x80_0000;
        let shift = (14 - e) as u32;
        let mut h = m >> shift;
        let rem = m & ((1 << shift) - 1);
        let half = 1 << (shift - 1);
        if rem > half || (rem == half && h & 1 == 1) {
            h += 1;
        }
        return sign | h as u16;
    }
    let mut h = ((e as u32) << 10) | (frac >> 13);
    let rem = frac & 0x1FFF;
    if rem > 0x1000 || (rem == 0x1000 && h & 1 == 1) {
        h += 1;
    }
    sign | h as u16
}

/// AdvSIMDExpandImm.
pub(crate) fn expand_imm(op: u32, cmode: u32, imm8: u64) -> u64 {
    let rep32 = |x: u64| x | (x << 32);
    let rep16 = |x: u64| rep32(x | (x << 16));
    match cmode >> 1 {
        0 => rep32(imm8),
        1 => rep32(imm8 << 8),
        2 => rep32(imm8 << 16),
        3 => rep32(imm8 << 24),
        4 => rep16(imm8),
        5 => rep16(imm8 << 8),
        6 => {
            if cmode & 1 == 0 {
                rep32((imm8 << 8) | 0xFF)
            } else {
                rep32((imm8 << 16) | 0xFFFF)
            }
        }
        _ => match (cmode & 1, op) {
            (0, 0) => imm8 * 0x0101_0101_0101_0101,
            (0, _) => (0..8).fold(0, |acc, k| {
                acc | if (imm8 >> k) & 1 == 1 {
                    0xFF << (8 * k)
                } else {
                    0
                }
            }),
            (_, 0) => rep32(vfp_expand(imm8, false)),
            _ => vfp_expand(imm8, true),
        },
    }
}

/// VFPExpandImm: an 8-bit FP immediate.
pub(crate) fn vfp_expand(imm8: u64, dbl: bool) -> u64 {
    let sign = (imm8 >> 7) & 1;
    let b6 = (imm8 >> 6) & 1;
    let low = (imm8 >> 4) & 3;
    if dbl {
        let exp = ((b6 ^ 1) << 10) | (if b6 == 1 { 0xFF } else { 0 } << 2) | low;
        (sign << 63) | (exp << 52) | ((imm8 & 0xF) << 48)
    } else {
        let exp = ((b6 ^ 1) << 7) | (if b6 == 1 { 0x1F } else { 0 } << 2) | low;
        (sign << 31) | (exp << 23) | ((imm8 & 0xF) << 19)
    }
}

impl Cpu {
    fn fp(&self) -> Fp {
        Fp {
            dn: (self.fpcr >> 25) & 1 == 1,
            fz: (self.fpcr >> 24) & 1 == 1,
            ahp: (self.fpcr >> 26) & 1 == 1,
            rmode: ((self.fpcr >> 22) & 3) as u32,
            flags: std::cell::Cell::new(0),
        }
    }

    fn vreg(&self, r: u32) -> u128 {
        self.v[r as usize]
    }

    /// Writes a vector result: the upper half is zeroed for 64-bit ones.
    fn set_vreg(&mut self, r: u32, v: u128, q: bool) {
        self.v[r as usize] = if q { v } else { v & u128::from(u64::MAX) };
    }

    /// Writes a scalar: the rest of the register is zeroed.
    fn set_scalar(&mut self, r: u32, v: u64, esize: u32) {
        self.v[r as usize] = u128::from(v & ones(esize));
    }

    fn scalar(&self, r: u32, esize: u32) -> u64 {
        (self.v[r as usize] as u64) & ones(esize)
    }

    fn read_vec(&mut self, va: u64, bytes: usize) -> Result<u128, Exception> {
        Ok(match bytes {
            16 => {
                u128::from(self.read(va, 8)?)
                    | (u128::from(self.read(va.wrapping_add(8), 8)?) << 64)
            }
            n => u128::from(self.read(va, n)?),
        })
    }

    fn write_vec(&mut self, va: u64, bytes: usize, v: u128) -> Exec {
        match bytes {
            16 => {
                self.write(va, 8, v as u64)?;
                self.write(va.wrapping_add(8), 8, (v >> 64) as u64)
            }
            n => self.write(va, n, v as u64),
        }
    }

    // ---- loads and stores ----

    pub(crate) fn simd_load_store(&mut self, i: u32) -> Exec {
        let rt = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        if bit(i, 31) == 0 && bits(i, 29, 24) == 0b001100 {
            return self.ld_st_multiple(i);
        }
        if bit(i, 31) == 0 && bits(i, 29, 24) == 0b001101 {
            return self.ld_st_single(i);
        }
        if bits(i, 29, 27) == 0b011 && bits(i, 25, 24) == 0 {
            // LDR (literal) S/D/Q.
            let bytes = match bits(i, 31, 30) {
                0 => 4,
                1 => 8,
                2 => 16,
                _ => return undef(),
            };
            let addr = self
                .pc
                .wrapping_add(sext(u64::from(bits(i, 23, 5)) << 2, 21));
            let v = self.read_vec(addr, bytes)?;
            self.v[rt as usize] = v;
            return Ok(());
        }
        if bits(i, 29, 27) == 0b101 {
            // LDP/STP S/D/Q.
            let bytes: usize = match bits(i, 31, 30) {
                0 => 4,
                1 => 8,
                2 => 16,
                _ => return undef(),
            };
            let l = bit(i, 22) == 1;
            let rt2 = bits(i, 14, 10);
            let off = sext(u64::from(bits(i, 21, 15)), 7).wrapping_mul(bytes as u64);
            let base = self.xsp(rn);
            let (addr, wb) = match bits(i, 24, 23) {
                0 | 2 => (base.wrapping_add(off), None),
                1 => (base, Some(base.wrapping_add(off))),
                _ => (base.wrapping_add(off), Some(base.wrapping_add(off))),
            };
            if l {
                let a = self.read_vec(addr, bytes)?;
                let b = self.read_vec(addr.wrapping_add(bytes as u64), bytes)?;
                self.v[rt as usize] = a;
                self.v[rt2 as usize] = b;
            } else {
                let (a, b) = (self.vreg(rt), self.vreg(rt2));
                self.write_vec(addr, bytes, a)?;
                self.write_vec(addr.wrapping_add(bytes as u64), bytes, b)?;
            }
            if let Some(w) = wb {
                self.set_xsp(rn, w, true);
            }
            return Ok(());
        }
        if bits(i, 29, 27) == 0b111 {
            let size = bits(i, 31, 30);
            let opc = bits(i, 23, 22);
            let (bytes, load) = match (size, opc) {
                (0, 2) => (16usize, false),
                (0, 3) => (16, true),
                (s, 0) => (1usize << s, false),
                (s, 1) => (1usize << s, true),
                _ => return undef(),
            };
            let scale = bytes.trailing_zeros();
            let (addr, wb) = if bit(i, 24) == 1 {
                (
                    self.xsp(rn)
                        .wrapping_add(u64::from(bits(i, 21, 10)) << scale),
                    None,
                )
            } else if bit(i, 21) == 0 {
                let imm = sext(u64::from(bits(i, 20, 12)), 9);
                let base = self.xsp(rn);
                match bits(i, 11, 10) {
                    0 => (base.wrapping_add(imm), None),
                    1 => (base, Some(base.wrapping_add(imm))),
                    3 => (base.wrapping_add(imm), Some(base.wrapping_add(imm))),
                    _ => return undef(),
                }
            } else if bits(i, 11, 10) == 2 {
                let option = bits(i, 15, 13);
                if option & 2 == 0 {
                    return undef();
                }
                let shift = if bit(i, 12) == 1 { scale } else { 0 };
                let off = extend(self.xr(bits(i, 20, 16)), option, shift);
                (self.xsp(rn).wrapping_add(off), None)
            } else {
                return undef();
            };
            if load {
                let v = self.read_vec(addr, bytes)?;
                self.v[rt as usize] = v;
            } else {
                let v = self.vreg(rt);
                self.write_vec(addr, bytes, v)?;
            }
            if let Some(w) = wb {
                self.set_xsp(rn, w, true);
            }
            return Ok(());
        }
        undef()
    }

    /// LD1-LD4 / ST1-ST4 (multiple structures).
    fn ld_st_multiple(&mut self, i: u32) -> Exec {
        let q = bit(i, 30) == 1;
        let l = bit(i, 22) == 1;
        let post = bit(i, 23) == 1;
        if bit(i, 21) != 0 || (!post && bits(i, 20, 16) != 0) {
            return undef();
        }
        let (rpt, selem) = match bits(i, 15, 12) {
            0b0000 => (1, 4),
            0b0010 => (4, 1),
            0b0100 => (1, 3),
            0b0110 => (3, 1),
            0b0111 => (1, 1),
            0b1000 => (1, 2),
            0b1010 => (2, 1),
            _ => return undef(),
        };
        let size = bits(i, 11, 10);
        if size == 3 && !q && selem > 1 {
            return undef();
        }
        let esize = 8u32 << size;
        let ebytes = (esize / 8) as u64;
        let elements = if q { 128 / esize } else { 64 / esize } as usize;
        let rt = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let base = self.xsp(rn);
        let mut addr = base;
        let mut regs: Vec<u128> = (0..4).map(|k| self.vreg((rt + k) % 32)).collect();
        for r in 0..rpt {
            for e in 0..elements {
                for s in 0..selem {
                    let idx = ((r + s) % 4) as usize;
                    if l {
                        let v = self.read(addr, ebytes as usize)?;
                        regs[idx] = set_elem(regs[idx], esize, e, v);
                    } else {
                        let v = elem(regs[idx], esize, e);
                        self.write(addr, ebytes as usize, v)?;
                    }
                    addr = addr.wrapping_add(ebytes);
                }
            }
        }
        if l {
            for k in 0..(rpt * selem) {
                self.set_vreg((rt + k) % 32, regs[k as usize], q);
            }
        }
        if post {
            let rm = bits(i, 20, 16);
            let inc = if rm == 31 {
                addr.wrapping_sub(base)
            } else {
                self.xr(rm)
            };
            self.set_xsp(rn, base.wrapping_add(inc), true);
        }
        Ok(())
    }

    /// LD1-LD4 / ST1-ST4 (single structure, one lane) and LD1R-LD4R.
    fn ld_st_single(&mut self, i: u32) -> Exec {
        let q = bit(i, 30) == 1;
        let l = bit(i, 22) == 1;
        let r = bit(i, 21);
        let post = bit(i, 23) == 1;
        if !post && bits(i, 20, 16) != 0 {
            return undef();
        }
        let opcode = bits(i, 15, 13);
        let s = bit(i, 12);
        let size = bits(i, 11, 10);
        let selem = (((opcode & 1) << 1) | r) + 1;
        let qs = (u32::from(q) << 3) | (s << 2) | size;
        let (esize, index, replicate) = match opcode >> 1 {
            0 => (8u32, qs as usize, false),
            1 if size & 1 == 0 => (16, (qs >> 1) as usize, false),
            2 if size == 0 => (32, (qs >> 2) as usize, false),
            2 if size == 1 && s == 0 => (64, (qs >> 3) as usize, false),
            3 if l && s == 0 => (8 << size, 0, true),
            _ => return undef(),
        };
        let ebytes = u64::from(esize / 8);
        let rt = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let base = self.xsp(rn);
        let mut addr = base;
        for k in 0..selem {
            let reg = (rt + k) % 32;
            if replicate {
                let v = self.read(addr, ebytes as usize)?;
                let mut out = 0u128;
                for e in 0..(128 / esize) as usize {
                    out = set_elem(out, esize, e, v);
                }
                self.set_vreg(reg, out, q);
            } else if l {
                let v = self.read(addr, ebytes as usize)?;
                let cur = self.vreg(reg);
                self.v[reg as usize] = set_elem(cur, esize, index, v);
            } else {
                let v = elem(self.vreg(reg), esize, index);
                self.write(addr, ebytes as usize, v)?;
            }
            addr = addr.wrapping_add(ebytes);
        }
        if post {
            let rm = bits(i, 20, 16);
            let inc = if rm == 31 {
                addr.wrapping_sub(base)
            } else {
                self.xr(rm)
            };
            self.set_xsp(rn, base.wrapping_add(inc), true);
        }
        Ok(())
    }

    // ---- data processing ----

    pub(crate) fn simd_dp(&mut self, i: u32) -> Exec {
        FP_RAISED.with(|f| f.set(0));
        let r = self.simd_dp_inner(i);
        self.fpsr |= u64::from(FP_RAISED.with(|f| f.take()));
        r
    }

    fn simd_dp_inner(&mut self, i: u32) -> Exec {
        // Scalar FP and FP/integer conversions: x0x11110 ...
        if i & 0x5F00_0000 == 0x1E00_0000 {
            // S (bit 29) is always 0; M/sf (bit 31) only in the conversions
            // to and from integers and fixed point.
            let conversion = bit(i, 21) == 0 || bits(i, 15, 10) == 0;
            if bit(i, 29) == 1 || (bit(i, 31) == 1 && !conversion) {
                return undef();
            }
            return self.fp_scalar(i);
        }
        if i & 0xFF00_0000 == 0x1F00_0000 {
            return self.fp_3src(i);
        }
        if bit(i, 31) != 0 {
            return undef();
        }
        let scalar = bit(i, 28) == 1;
        if i & 0x9FE0_8400 == 0x0E00_0400 {
            return self.simd_copy(i);
        }
        if i & 0xDFE0_8400 == 0x5E00_0400 {
            // Scalar DUP (element): MOV Bd/Hd/Sd/Dd, Vn.T[i].
            let imm5 = bits(i, 20, 16);
            let size = imm5.trailing_zeros();
            if size > 3 {
                return undef();
            }
            let esize = 8 << size;
            let v = elem(
                self.vreg(bits(i, 9, 5)),
                esize,
                (imm5 >> (size + 1)) as usize,
            );
            self.set_scalar(bits(i, 4, 0), v, esize);
            return Ok(());
        }
        if i & 0x9FF8_0400 == 0x0F00_0400 {
            return self.simd_mod_imm(i);
        }
        if i & 0x9F80_0400 == 0x0F00_0400 || i & 0xDF80_0400 == 0x5F00_0400 {
            return self.simd_shift_imm(i, scalar);
        }
        if i & 0xBF20_8C00 == 0x0E00_0000 {
            return self.simd_tbl(i);
        }
        if i & 0xBF20_8C00 == 0x0E00_0800 {
            return self.simd_permute(i);
        }
        if i & 0xBFE0_8400 == 0x2E00_0000 {
            // EXT
            let q = bit(i, 30) == 1;
            let imm4 = bits(i, 14, 11);
            let n = self.vreg(bits(i, 9, 5));
            let m = self.vreg(bits(i, 20, 16));
            let r = if q {
                if imm4 == 0 {
                    n
                } else {
                    (n >> (8 * imm4)) | (m << (128 - 8 * imm4))
                }
            } else {
                if imm4 > 7 {
                    return undef();
                }
                let n = n & u128::from(u64::MAX);
                let m = m & u128::from(u64::MAX);
                ((n | (m << 64)) >> (8 * imm4)) & u128::from(u64::MAX)
            };
            self.set_vreg(bits(i, 4, 0), r, q);
            return Ok(());
        }
        if i & 0x9F20_0400 == 0x0E20_0400 || i & 0xDF20_0400 == 0x5E20_0400 {
            return self.simd_three_same(i, scalar);
        }
        if i & 0x9F3E_0C00 == 0x0E20_0800 || i & 0xDF3E_0C00 == 0x5E20_0800 {
            return self.simd_two_misc(i, scalar);
        }
        if i & 0x9F3E_0C00 == 0x0E30_0800 {
            return self.simd_across(i);
        }
        if i & 0xDF3E_0C00 == 0x5E30_0800 {
            return self.simd_scalar_pairwise(i);
        }
        if i & 0x9F20_0C00 == 0x0E20_0000 {
            return self.simd_three_diff(i);
        }
        if i & 0x9F00_0400 == 0x0F00_0000 || i & 0xDF00_0400 == 0x5F00_0000 {
            return self.simd_by_element(i, scalar);
        }
        if i & 0x9F20_8400 == 0x0E00_8400 || i & 0xDF20_8400 == 0x5E00_8400 {
            return self.simd_three_same_extra(i, scalar);
        }
        undef()
    }

    fn fp_type(i: u32) -> Result<bool, Exception> {
        match bits(i, 23, 22) {
            0 => Ok(false),
            1 => Ok(true),
            _ => undef(),
        }
    }

    fn fp_scalar(&mut self, i: u32) -> Exec {
        let fp = self.fp();
        self.fp_scalar_with(i, &fp)
    }

    fn fp_scalar_with(&mut self, i: u32, fp: &Fp) -> Exec {
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let rm = bits(i, 20, 16);
        if bit(i, 21) == 0 {
            // Conversion to/from fixed point.
            let dbl = Self::fp_type(i)?;
            let sf = bit(i, 31) == 1;
            let scale = bits(i, 15, 10);
            let fbits = 64 - scale;
            if !sf && scale < 32 {
                return undef();
            }
            let esize = if dbl { 64 } else { 32 };
            match bits(i, 20, 16) {
                0b00010 | 0b00011 => {
                    let v = fp.int_to_fp(self.xr(rn), bits(i, 20, 16) == 2, sf, dbl, fbits);
                    self.set_scalar(rd, v, esize);
                }
                0b11000 | 0b11001 => {
                    let v = fp.to_int(
                        self.scalar(rn, esize),
                        dbl,
                        3,
                        bits(i, 20, 16) == 0b11000,
                        sf,
                        fbits,
                    );
                    self.set_x(rd, v, sf);
                }
                _ => return undef(),
            }
            return Ok(());
        }
        match bits(i, 11, 10) {
            0 => {
                if bits(i, 15, 10) == 0 {
                    return self.fp_int_conv(i);
                }
                if bits(i, 14, 10) == 0b10000 {
                    return self.fp_1src(i);
                }
                if bits(i, 13, 10) == 0b1000 {
                    // FCMP / FCMPE
                    let dbl = Self::fp_type(i)?;
                    let esize = if dbl { 64 } else { 32 };
                    let a = self.scalar(rn, esize);
                    let b = if bit(i, 3) == 1 {
                        0
                    } else {
                        self.scalar(rm, esize)
                    };
                    self.nzcv = fp.compare_flags(a, b, dbl, bit(i, 4) == 1);
                    return Ok(());
                }
                if bits(i, 12, 10) == 0b100 {
                    // FMOV (scalar, immediate)
                    let dbl = Self::fp_type(i)?;
                    let v = vfp_expand(u64::from(bits(i, 20, 13)), dbl);
                    self.set_scalar(rd, v, if dbl { 64 } else { 32 });
                    return Ok(());
                }
                undef()
            }
            1 => {
                // FCCMP / FCCMPE
                let dbl = Self::fp_type(i)?;
                let esize = if dbl { 64 } else { 32 };
                if self.cond(bits(i, 15, 12)) {
                    self.nzcv = fp.compare_flags(
                        self.scalar(rn, esize),
                        self.scalar(rm, esize),
                        dbl,
                        bit(i, 4) == 1,
                    );
                } else {
                    self.nzcv = bits(i, 3, 0);
                }
                Ok(())
            }
            2 => {
                let dbl = Self::fp_type(i)?;
                let esize = if dbl { 64 } else { 32 };
                let a = self.scalar(rn, esize);
                let b = self.scalar(rm, esize);
                let r = match bits(i, 15, 12) {
                    0 => fp.mul(a, b, dbl),
                    1 => fp.div(a, b, dbl),
                    2 => fp.add(a, b, dbl),
                    3 => fp.sub(a, b, dbl),
                    4 => fp.max_min(a, b, dbl, true, false),
                    5 => fp.max_min(a, b, dbl, false, false),
                    6 => fp.max_min(a, b, dbl, true, true),
                    7 => fp.max_min(a, b, dbl, false, true),
                    8 => fp.neg(fp.mul(a, b, dbl), dbl),
                    _ => return undef(),
                };
                self.set_scalar(rd, r, esize);
                Ok(())
            }
            _ => {
                // FCSEL
                let dbl = Self::fp_type(i)?;
                let esize = if dbl { 64 } else { 32 };
                let v = if self.cond(bits(i, 15, 12)) {
                    self.scalar(rn, esize)
                } else {
                    self.scalar(rm, esize)
                };
                self.set_scalar(rd, v, esize);
                Ok(())
            }
        }
    }

    fn fp_1src(&mut self, i: u32) -> Exec {
        let fp = self.fp();
        self.fp_1src_with(i, &fp)
    }

    fn fp_1src_with(&mut self, i: u32, fp: &Fp) -> Exec {
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let ty = bits(i, 23, 22);
        let opcode = bits(i, 20, 15);
        // FCVT between precisions (half included).
        if opcode & 0b111100 == 0b000100 {
            let to = opcode & 3;
            let src_size = match ty {
                0 => 32,
                1 => 64,
                3 => 16,
                _ => return undef(),
            };
            let a = self.scalar(rn, src_size);
            // Through f64, which holds all three exactly.
            let x: f64 = match ty {
                0 => f64::from(f32::from_bits(a as u32)),
                1 => f64::from_bits(a),
                _ => f64::from(f16_to_f32(a as u16)),
            };
            let nan = x.is_nan();
            let src_snan = match ty {
                0 => is_snan(a, false),
                1 => is_snan(a, true),
                _ => (a & 0x7C00) == 0x7C00 && (a & 0x3FF) != 0 && (a & 0x200) == 0,
            };
            if src_snan {
                fp.raise(IOC);
            }
            // FZ flushes single and double sources.
            let x = if !nan && ty <= 1 {
                Fp::to_f64(fp.din(a, ty == 1), ty == 1)
            } else {
                x
            };
            let (v, size) = match to {
                0 => {
                    let r = if nan {
                        if fp.dn {
                            DEFAULT_NAN32
                        } else {
                            // Keep the top payload bits, quieted.
                            let payload = match ty {
                                1 => (a >> 29) & 0x3F_FFFF,
                                _ => (a & 0x3FF) << 13,
                            };
                            ((a >> (src_size - 1)) & 1) << 31 | 0x7FC0_0000 | payload
                        }
                    } else {
                        fp.to_single(x)
                    };
                    (r, 32)
                }
                1 => {
                    let r = if nan {
                        if fp.dn {
                            DEFAULT_NAN64
                        } else {
                            let payload = match ty {
                                0 => (a & 0x3F_FFFF) << 29,
                                _ => (a & 0x3FF) << 42,
                            };
                            ((a >> (src_size - 1)) & 1) << 63 | 0x7FF8_0000_0000_0000 | payload
                        }
                    } else {
                        x.to_bits()
                    };
                    (r, 64)
                }
                3 => (fp.to_half(x), 16),
                _ => return undef(),
            };
            self.set_scalar(rd, v, size);
            return Ok(());
        }
        let dbl = Self::fp_type(i)?;
        let esize = if dbl { 64 } else { 32 };
        let a = self.scalar(rn, esize);
        let r = match opcode {
            0 => a,
            1 => fp.abs(a, dbl),
            2 => fp.neg(a, dbl),
            3 => fp.sqrt(a, dbl),
            8 => fp.round_int(a, dbl, 0),
            9 => fp.round_int(a, dbl, 1),
            10 => fp.round_int(a, dbl, 2),
            11 => fp.round_int(a, dbl, 3),
            12 => fp.round_int(a, dbl, 4),
            14 | 15 => {
                let r = fp.round_int(a, dbl, fp.rmode);
                if opcode == 14 && !is_nan(a, dbl) && r != a {
                    fp.raise(IXC);
                }
                r
            }
            _ => return undef(),
        };
        self.set_scalar(rd, r, esize);
        Ok(())
    }

    fn fp_int_conv(&mut self, i: u32) -> Exec {
        let fp = self.fp();
        self.fp_int_conv_with(i, &fp)
    }

    fn fp_int_conv_with(&mut self, i: u32, fp: &Fp) -> Exec {
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let sf = bit(i, 31) == 1;
        let ty = bits(i, 23, 22);
        let rmode = bits(i, 20, 19);
        let opcode = bits(i, 18, 16);
        // FMOV between general and FP registers.
        match (sf, ty, rmode, opcode) {
            (false, 0, 0, 6) => {
                let v = self.scalar(rn, 32);
                self.set_x(rd, v, false);
                return Ok(());
            }
            (false, 0, 0, 7) => {
                let v = self.xr(rn);
                self.set_scalar(rd, v, 32);
                return Ok(());
            }
            (true, 1, 0, 6) => {
                let v = self.scalar(rn, 64);
                self.set_x(rd, v, true);
                return Ok(());
            }
            (true, 1, 0, 7) => {
                let v = self.xr(rn);
                self.set_scalar(rd, v, 64);
                return Ok(());
            }
            (true, 2, 1, 6) => {
                let v = (self.vreg(rn) >> 64) as u64;
                self.set_x(rd, v, true);
                return Ok(());
            }
            (true, 2, 1, 7) => {
                let cur = self.vreg(rd) & u128::from(u64::MAX);
                self.v[rd as usize] = cur | (u128::from(self.xr(rn)) << 64);
                return Ok(());
            }
            _ => {}
        }
        let dbl = match ty {
            0 => false,
            1 => true,
            _ => return undef(),
        };
        let esize = if dbl { 64 } else { 32 };
        let mode = match (rmode, opcode) {
            (0, 0 | 1) => 0, // N: nearest even
            (0, 4 | 5) => 4, // A: nearest, ties away
            (1, 0 | 1) => 1, // P
            (2, 0 | 1) => 2, // M
            (3, 0 | 1) => 3, // Z
            (0, 2 | 3) => {
                let v = fp.int_to_fp(self.xr(rn), opcode == 2, sf, dbl, 0);
                self.set_scalar(rd, v, esize);
                return Ok(());
            }
            _ => return undef(),
        };
        let signed = opcode & 1 == 0;
        let v = fp.to_int(self.scalar(rn, esize), dbl, mode, signed, sf, 0);
        self.set_x(rd, v, sf);
        Ok(())
    }

    fn fp_3src(&mut self, i: u32) -> Exec {
        let fp = self.fp();
        self.fp_3src_with(i, &fp)
    }

    fn fp_3src_with(&mut self, i: u32, fp: &Fp) -> Exec {
        let dbl = Self::fp_type(i)?;
        let esize = if dbl { 64 } else { 32 };
        let a = self.scalar(bits(i, 14, 10), esize);
        let n = self.scalar(bits(i, 9, 5), esize);
        let m = self.scalar(bits(i, 20, 16), esize);
        let r = match (bit(i, 21), bit(i, 15)) {
            (0, 0) => fp.fma(a, n, m, dbl),                           // FMADD
            (0, 1) => fp.fma(a, fp.neg(n, dbl), m, dbl),              // FMSUB
            (1, 0) => fp.fma(fp.neg(a, dbl), fp.neg(n, dbl), m, dbl), // FNMADD
            _ => fp.fma(fp.neg(a, dbl), n, m, dbl),                   // FNMSUB
        };
        self.set_scalar(bits(i, 4, 0), r, esize);
        Ok(())
    }

    fn simd_copy(&mut self, i: u32) -> Exec {
        let q = bit(i, 30) == 1;
        let op = bit(i, 29);
        let imm5 = bits(i, 20, 16);
        let imm4 = bits(i, 14, 11);
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let size = imm5.trailing_zeros();
        if size > 3 {
            return undef();
        }
        let esize = 8 << size;
        let index = (imm5 >> (size + 1)) as usize;
        let lanes = (if q { 128 } else { 64 } / esize) as usize;
        match (op, imm4) {
            (0, 0) => {
                // DUP (element)
                let v = elem(self.vreg(rn), esize, index);
                let r = (0..lanes).fold(0u128, |acc, e| set_elem(acc, esize, e, v));
                self.set_vreg(rd, r, q);
            }
            (0, 1) => {
                // DUP (general)
                let v = self.xr(rn);
                let r = (0..lanes).fold(0u128, |acc, e| set_elem(acc, esize, e, v));
                self.set_vreg(rd, r, q);
            }
            (0, 3) => {
                // INS (general)
                let cur = self.vreg(rd);
                self.v[rd as usize] = set_elem(cur, esize, index, self.xr(rn));
            }
            (0, 5) => {
                // SMOV
                let v = sext_e(elem(self.vreg(rn), esize, index), esize) as u64;
                self.set_x(rd, v, q);
            }
            (0, 7) => {
                // UMOV
                let v = elem(self.vreg(rn), esize, index);
                self.set_x(rd, v, true);
            }
            (1, _) => {
                // INS (element)
                let src = (imm4 >> size) as usize;
                let v = elem(self.vreg(rn), esize, src);
                let cur = self.vreg(rd);
                self.v[rd as usize] = set_elem(cur, esize, index, v);
            }
            _ => return undef(),
        }
        Ok(())
    }

    fn simd_mod_imm(&mut self, i: u32) -> Exec {
        let q = bit(i, 30) == 1;
        let op = bit(i, 29);
        let cmode = bits(i, 15, 12);
        let imm8 = u64::from((bits(i, 18, 16) << 5) | bits(i, 9, 5));
        let rd = bits(i, 4, 0);
        if cmode == 0xF && op == 1 && !q {
            return undef();
        }
        let imm = expand_imm(op, cmode, imm8);
        let imm128 = u128::from(imm) | (u128::from(imm) << 64);
        let orr_bic = cmode & 1 == 1 && cmode < 12;
        let r = if orr_bic {
            let cur = self.vreg(rd);
            if op == 0 {
                cur | imm128
            } else {
                cur & !imm128
            }
        } else if op == 1 && cmode < 14 {
            !imm128 // MVNI
        } else {
            imm128
        };
        self.set_vreg(rd, r, q);
        Ok(())
    }

    fn simd_tbl(&mut self, i: u32) -> Exec {
        let q = bit(i, 30) == 1;
        let len = bits(i, 14, 13) as usize + 1;
        let tbx = bit(i, 12) == 1;
        let rn = bits(i, 9, 5);
        let table: Vec<u8> = (0..len)
            .flat_map(|k| self.vreg((rn + k as u32) % 32).to_le_bytes())
            .collect();
        let idx = self.vreg(bits(i, 20, 16)).to_le_bytes();
        let rd = bits(i, 4, 0);
        let mut out = self.vreg(rd).to_le_bytes();
        let n = if q { 16 } else { 8 };
        for k in 0..n {
            let j = idx[k] as usize;
            if j < table.len() {
                out[k] = table[j];
            } else if !tbx {
                out[k] = 0;
            }
        }
        self.set_vreg(rd, u128::from_le_bytes(out), q);
        Ok(())
    }

    fn simd_permute(&mut self, i: u32) -> Exec {
        let q = bit(i, 30) == 1;
        let size = bits(i, 23, 22);
        if size == 3 && !q {
            return undef();
        }
        let esize = 8 << size;
        let lanes = (if q { 128 } else { 64 } / esize) as usize;
        let n = self.vreg(bits(i, 9, 5));
        let m = self.vreg(bits(i, 20, 16));
        let half = lanes / 2;
        let mut r = 0u128;
        let op = bits(i, 14, 12);
        let part = (op >> 2) as usize; // 0: first, 1: second
        for e in 0..lanes {
            let v = match op & 3 {
                1 => {
                    // UZP: even (or odd) elements of n:m
                    let src = 2 * e + part;
                    if src < lanes {
                        elem(n, esize, src)
                    } else {
                        elem(m, esize, src - lanes)
                    }
                }
                2 => {
                    // TRN
                    let pair = e / 2;
                    if e % 2 == 0 {
                        elem(n, esize, 2 * pair + part)
                    } else {
                        elem(m, esize, 2 * pair + part)
                    }
                }
                3 => {
                    // ZIP
                    let base = part * half;
                    if e % 2 == 0 {
                        elem(n, esize, base + e / 2)
                    } else {
                        elem(m, esize, base + e / 2)
                    }
                }
                _ => return undef(),
            };
            r = set_elem(r, esize, e, v);
        }
        self.set_vreg(bits(i, 4, 0), r, q);
        Ok(())
    }
}

mod vector;

#[cfg(test)]
mod flag_tests {
    use super::*;

    fn fp() -> Fp {
        Fp {
            dn: false,
            fz: false,
            ahp: false,
            rmode: 0,
            flags: std::cell::Cell::new(0),
        }
    }

    #[test]
    fn tiny_products_underflow() {
        let f = fp();
        let r = f.mul(1e-300f64.to_bits(), 1e-10f64.to_bits(), true);
        eprintln!("r {:e} flags {:#x}", f64::from_bits(r), f.flags.get());
        assert_eq!(f.flags.get() & (UFC | IXC), UFC | IXC);
    }
}
