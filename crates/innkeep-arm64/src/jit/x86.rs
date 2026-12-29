// SPDX-License-Identifier: GPL-2.0-or-later
//! A small x86-64 assembler: the instructions the JIT emits.

pub const RAX: u8 = 0;
pub const RCX: u8 = 1;
pub const RDX: u8 = 2;
pub const RBX: u8 = 3;
pub const RSP: u8 = 4;
#[allow(dead_code)] // argument registers on System V only
pub const RSI: u8 = 6;
#[allow(dead_code)]
pub const RDI: u8 = 7;
pub const R8: u8 = 8;
pub const R9: u8 = 9;
pub const R10: u8 = 10;
pub const R11: u8 = 11;
pub const R12: u8 = 12;

/// Condition codes.
pub const CC_O: u8 = 0x0;
pub const CC_B: u8 = 0x2; // carry
pub const CC_AE: u8 = 0x3; // no carry
pub const CC_E: u8 = 0x4;
pub const CC_A: u8 = 0x7;
pub const CC_NE: u8 = 0x5;
pub const CC_S: u8 = 0x8;
pub const CC_P: u8 = 0xA;
pub const CC_NP: u8 = 0xB;
pub const CC_L: u8 = 0xC;
pub const CC_G: u8 = 0xF;

/// ALU operations (the /digit of the 0x81 group, and the r/m,r opcodes).
#[derive(Clone, Copy)]
pub enum Alu {
    Add = 0,
    Or = 1,
    Adc = 2,
    Sbb = 3,
    And = 4,
    Sub = 5,
    Xor = 6,
    Cmp = 7,
}

impl Alu {
    fn rr_opcode(self) -> u8 {
        match self {
            Alu::Add => 0x01,
            Alu::Or => 0x09,
            Alu::Adc => 0x11,
            Alu::Sbb => 0x19,
            Alu::And => 0x21,
            Alu::Sub => 0x29,
            Alu::Xor => 0x31,
            Alu::Cmp => 0x39,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Shift {
    Ror = 1,
    Shl = 4,
    Shr = 5,
    Sar = 7,
}

/// A forward jump to patch.
pub struct Fixup(usize);

#[derive(Default)]
pub struct Asm {
    pub buf: Vec<u8>,
}

impl Asm {
    pub fn new() -> Self {
        Self::default()
    }

    fn b(&mut self, x: u8) {
        self.buf.push(x);
    }

    fn d32(&mut self, x: u32) {
        self.buf.extend_from_slice(&x.to_le_bytes());
    }

    fn rex(&mut self, w: bool, r: u8, b: u8, force: bool) {
        let v = 0x40 | (u8::from(w) << 3) | ((r >> 3) << 2) | (b >> 3);
        if v != 0x40 || force {
            self.b(v);
        }
    }

    fn modrm_rr(&mut self, reg: u8, rm: u8) {
        self.b(0xC0 | ((reg & 7) << 3) | (rm & 7));
    }

    /// [base + disp32]; base must not be RSP/R12 or RBP/R13 (no SIB).
    fn modrm_mem(&mut self, reg: u8, base: u8, disp: i32) {
        self.b(0x80 | ((reg & 7) << 3) | (base & 7));
        self.d32(disp as u32);
    }

    /// mov r, [base+disp] (64 or 32 bits).
    pub fn load(&mut self, w: bool, r: u8, base: u8, disp: i32) {
        self.rex(w, r, base, false);
        self.b(0x8B);
        self.modrm_mem(r, base, disp);
    }

    /// mov [base+disp], r.
    pub fn store(&mut self, w: bool, base: u8, disp: i32, r: u8) {
        self.rex(w, r, base, false);
        self.b(0x89);
        self.modrm_mem(r, base, disp);
    }

    /// cmp byte [base+disp], 0.
    pub fn cmp_mem8_zero(&mut self, base: u8, disp: i32) {
        self.rex(false, 0, base, false);
        self.b(0x80);
        self.modrm_mem(7, base, disp);
        self.b(0);
    }

    /// mov dword [base+disp], imm32.
    pub fn store_imm32(&mut self, base: u8, disp: i32, v: u32) {
        self.rex(false, 0, base, false);
        self.b(0xC7);
        self.modrm_mem(0, base, disp);
        self.d32(v);
    }

    /// mov r, imm (picks the short form when it fits).
    pub fn mov_imm(&mut self, r: u8, v: u64) {
        if v <= u64::from(u32::MAX) {
            self.rex(false, 0, r, false);
            self.b(0xB8 + (r & 7));
            self.d32(v as u32);
        } else if (v as i64) >= i64::from(i32::MIN) && (v as i64) <= i64::from(i32::MAX) {
            self.rex(true, 0, r, false);
            self.b(0xC7);
            self.modrm_rr(0, r);
            self.d32(v as u32);
        } else {
            self.rex(true, 0, r, false);
            self.b(0xB8 + (r & 7));
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
    }

    /// mov dst, src.
    pub fn mov(&mut self, w: bool, dst: u8, src: u8) {
        self.rex(w, src, dst, false);
        self.b(0x89);
        self.modrm_rr(src, dst);
    }

    /// op dst, src.
    /// Complements the carry flag.
    pub fn cmc(&mut self) {
        self.b(0xF5);
    }

    pub fn alu(&mut self, op: Alu, w: bool, dst: u8, src: u8) {
        self.rex(w, src, dst, false);
        self.b(op.rr_opcode());
        self.modrm_rr(src, dst);
    }

    /// op dst, imm32 (sign-extended for 64-bit).
    pub fn alu_imm(&mut self, op: Alu, w: bool, dst: u8, imm: i32) {
        self.rex(w, 0, dst, false);
        self.b(0x81);
        self.modrm_rr(op as u8, dst);
        self.d32(imm as u32);
    }

    pub fn test(&mut self, w: bool, a: u8, b: u8) {
        self.rex(w, b, a, false);
        self.b(0x85);
        self.modrm_rr(b, a);
    }

    pub fn shift_imm(&mut self, op: Shift, w: bool, r: u8, n: u8) {
        if n == 0 {
            return;
        }
        self.rex(w, 0, r, false);
        self.b(0xC1);
        self.modrm_rr(op as u8, r);
        self.b(n);
    }

    /// Shift by CL.
    pub fn shift_cl(&mut self, op: Shift, w: bool, r: u8) {
        self.rex(w, 0, r, false);
        self.b(0xD3);
        self.modrm_rr(op as u8, r);
    }

    /// imul dst, src.
    pub fn imul(&mut self, w: bool, dst: u8, src: u8) {
        self.rex(w, dst, src, false);
        self.b(0x0F);
        self.b(0xAF);
        self.modrm_rr(dst, src);
    }

    /// One-operand mul/imul of RAX: high half in RDX.
    pub fn mul_wide(&mut self, signed: bool, src: u8) {
        self.rex(true, 0, src, false);
        self.b(0xF7);
        self.modrm_rr(if signed { 5 } else { 4 }, src);
    }

    pub fn neg(&mut self, w: bool, r: u8) {
        self.rex(w, 0, r, false);
        self.b(0xF7);
        self.modrm_rr(3, r);
    }

    pub fn not(&mut self, w: bool, r: u8) {
        self.rex(w, 0, r, false);
        self.b(0xF7);
        self.modrm_rr(2, r);
    }

    pub fn bswap(&mut self, w: bool, r: u8) {
        self.rex(w, 0, r, false);
        self.b(0x0F);
        self.b(0xC8 + (r & 7));
    }

    /// movzx/movsx dst, src (8 or 16 bits), or movsxd for 32.
    pub fn extend(&mut self, signed: bool, bits: u32, w: bool, dst: u8, src: u8) {
        match bits {
            32 => {
                if signed {
                    self.rex(true, dst, src, false);
                    self.b(0x63);
                    self.modrm_rr(dst, src);
                } else {
                    self.mov(false, dst, src);
                }
            }
            8 | 16 => {
                self.rex(w && signed, dst, src, bits == 8 && src >= 4);
                self.b(0x0F);
                self.b(match (signed, bits) {
                    (false, 8) => 0xB6,
                    (false, _) => 0xB7,
                    (true, 8) => 0xBE,
                    (true, _) => 0xBF,
                });
                self.modrm_rr(dst, src);
            }
            _ => {}
        }
    }

    pub fn setcc(&mut self, cc: u8, r: u8) {
        self.rex(false, 0, r, r >= 4);
        self.b(0x0F);
        self.b(0x90 + cc);
        self.modrm_rr(0, r);
    }

    pub fn cmov(&mut self, cc: u8, w: bool, dst: u8, src: u8) {
        self.rex(w, dst, src, false);
        self.b(0x0F);
        self.b(0x40 + cc);
        self.modrm_rr(dst, src);
    }

    /// bt r, imm8.
    pub fn bt_imm(&mut self, w: bool, r: u8, bit: u8) {
        self.rex(w, 0, r, false);
        self.b(0x0F);
        self.b(0xBA);
        self.modrm_rr(4, r);
        self.b(bit);
    }

    /// bt a, b (bit b of a).
    pub fn bt(&mut self, a: u8, b: u8) {
        self.rex(false, b, a, false);
        self.b(0x0F);
        self.b(0xA3);
        self.modrm_rr(b, a);
    }

    pub fn jcc(&mut self, cc: u8) -> Fixup {
        self.b(0x0F);
        self.b(0x80 + cc);
        let at = self.buf.len();
        self.d32(0);
        Fixup(at)
    }

    pub fn jmp(&mut self) -> Fixup {
        self.b(0xE9);
        let at = self.buf.len();
        self.d32(0);
        Fixup(at)
    }

    /// Points a jump at an earlier position (a loop).
    pub fn bind_to(&mut self, f: Fixup, target: usize) {
        let rel = target as i64 - (f.0 as i64 + 4);
        self.buf[f.0..f.0 + 4].copy_from_slice(&(rel as i32).to_le_bytes());
    }

    /// Points a jump at the current position.
    pub fn bind(&mut self, f: Fixup) {
        let rel = (self.buf.len() - (f.0 + 4)) as i32;
        self.buf[f.0..f.0 + 4].copy_from_slice(&rel.to_le_bytes());
    }

    pub fn call_abs(&mut self, addr: u64) {
        self.mov_imm(RAX, addr);
        self.b(0xFF);
        self.modrm_rr(2, RAX);
    }

    /// cmp r, [base+disp] (64-bit).
    pub fn cmp_mem(&mut self, r: u8, base: u8, disp: i32) {
        self.rex(true, r, base, false);
        self.b(0x3B);
        self.modrm_mem(r, base, disp);
    }

    /// add r, [base+disp] (64-bit).
    pub fn add_mem(&mut self, r: u8, base: u8, disp: i32) {
        self.rex(true, r, base, false);
        self.b(0x03);
        self.modrm_mem(r, base, disp);
    }

    /// Zero-extending load of `bytes` from [base] into dst.
    pub fn load_sized(&mut self, bytes: u32, dst: u8, base: u8) {
        self.load_sized_at(bytes, dst, base, 0);
    }

    /// Zero-extending load of `bytes` from [base+disp] into dst.
    pub fn load_sized_at(&mut self, bytes: u32, dst: u8, base: u8, disp: i32) {
        match bytes {
            8 => self.load(true, dst, base, disp),
            4 => self.load(false, dst, base, disp),
            _ => {
                self.rex(false, dst, base, false);
                self.b(0x0F);
                self.b(if bytes == 2 { 0xB7 } else { 0xB6 });
                self.modrm_mem(dst, base, disp);
            }
        }
    }

    /// Store of the low `bytes` of src to [base].
    pub fn store_sized(&mut self, bytes: u32, base: u8, src: u8) {
        self.store_sized_at(bytes, base, 0, src);
    }

    /// Store of the low `bytes` of src to [base+disp].
    pub fn store_sized_at(&mut self, bytes: u32, base: u8, disp: i32, src: u8) {
        match bytes {
            8 => self.store(true, base, disp, src),
            4 => self.store(false, base, disp, src),
            2 => {
                self.b(0x66);
                self.store(false, base, disp, src);
            }
            _ => {
                self.rex(false, src, base, src >= 4);
                self.b(0x88);
                self.modrm_mem(src, base, disp);
            }
        }
    }

    /// sub dword [base+disp], imm8.
    pub fn sub_mem32_imm8(&mut self, base: u8, disp: i32, v: i8) {
        self.rex(false, 0, base, false);
        self.b(0x83);
        self.modrm_mem(5, base, disp);
        self.b(v as u8);
    }

    /// add qword [base+disp], imm32.
    pub fn add_mem64_imm(&mut self, base: u8, disp: i32, v: i32) {
        self.rex(true, 0, base, false);
        self.b(0x81);
        self.modrm_mem(0, base, disp);
        self.d32(v as u32);
    }

    /// lea r, [rip + target - end of this instruction], for a position in
    /// this buffer.
    pub fn lea_rip(&mut self, r: u8, target: usize) {
        self.rex(true, r, 0, false);
        self.b(0x8D);
        self.b(((r & 7) << 3) | 5);
        let end = self.buf.len() + 4;
        self.d32((target as i64 - end as i64) as i32 as u32);
    }

    /// Where the rel32 of a jump is.
    pub fn fixup_pos(f: &Fixup) -> usize {
        f.0
    }

    pub fn mfence(&mut self) {
        self.buf.extend_from_slice(&[0x0F, 0xAE, 0xF0]);
    }

    /// cqo / cdq: sign-extend RAX into RDX.
    pub fn sign_extend_rax(&mut self, w: bool) {
        if w {
            self.b(0x48);
        }
        self.b(0x99);
    }

    /// div/idiv RDX:RAX by r.
    pub fn div(&mut self, signed: bool, w: bool, r: u8) {
        self.rex(w, 0, r, false);
        self.b(0xF7);
        self.modrm_rr(if signed { 7 } else { 6 }, r);
    }

    /// bsr dst, src (ZF set when src is zero).
    pub fn bsr(&mut self, w: bool, dst: u8, src: u8) {
        self.rex(w, dst, src, false);
        self.b(0x0F);
        self.b(0xBD);
        self.modrm_rr(dst, src);
    }

    pub fn push(&mut self, r: u8) {
        self.rex(false, 0, r, false);
        self.b(0x50 + (r & 7));
    }

    pub fn pop(&mut self, r: u8) {
        self.rex(false, 0, r, false);
        self.b(0x58 + (r & 7));
    }

    pub fn ret(&mut self) {
        self.b(0xC3);
    }

    pub fn add_rsp(&mut self, n: i8) {
        self.b(0x48);
        self.b(0x83);
        self.modrm_rr(0, RSP);
        self.b(n as u8);
    }

    /// Sized read-modify-write on [base] (base not RSP/RBP/R12/R13):
    /// `opcode8` is the 8-bit form's opcode bytes; the wider forms add 1.
    fn rmw_sized(&mut self, lock: bool, bytes: u32, opcode8: &[u8], base: u8, src: u8) {
        if lock {
            self.b(0xF0);
        }
        if bytes == 2 {
            self.b(0x66);
        }
        self.rex(bytes == 8, src, base, bytes == 1 && src >= 4);
        let (last, head) = opcode8.split_last().expect("opcode");
        self.buf.extend_from_slice(head);
        self.b(if bytes == 1 { *last } else { last + 1 });
        self.b(((src & 7) << 3) | (base & 7));
    }

    /// lock cmpxchg [base], src (compares with RAX; ZF on success).
    pub fn lock_cmpxchg(&mut self, bytes: u32, base: u8, src: u8) {
        self.rmw_sized(true, bytes, &[0x0F, 0xB0], base, src);
    }

    /// lock cmpxchg16b [r9]: compares RDX:RAX with the 16 bytes there and,
    /// if equal, stores RCX:RBX (ZF set); else loads them into RDX:RAX.
    pub fn lock_cmpxchg16b_r9(&mut self) {
        for b in [0xF0, 0x49, 0x0F, 0xC7, 0x09] {
            self.b(b);
        }
    }

    /// lock xadd [base], src (src gets the old value).
    pub fn lock_xadd(&mut self, bytes: u32, base: u8, src: u8) {
        self.rmw_sized(true, bytes, &[0x0F, 0xC0], base, src);
    }

    /// xchg [base], src (locked by itself).
    pub fn xchg_mem(&mut self, bytes: u32, base: u8, src: u8) {
        self.rmw_sized(false, bytes, &[0x86], base, src);
    }

    // ---- SSE (xmm0-xmm7 only) ----

    /// prefix 0F op /r with xmm `reg` and [base+disp32].
    fn sse_mem(&mut self, prefix: Option<u8>, op: u8, reg: u8, base: u8, disp: i32) {
        if let Some(p) = prefix {
            self.b(p);
        }
        self.rex(false, 0, base, false);
        self.b(0x0F);
        self.b(op);
        self.modrm_mem(reg, base, disp);
    }

    /// prefix [REX.W] 0F op /r, register to register (reg, rm).
    fn sse_rr(&mut self, prefix: Option<u8>, w: bool, op: u8, reg: u8, rm: u8) {
        if let Some(p) = prefix {
            self.b(p);
        }
        self.rex(w, reg, rm, false);
        self.b(0x0F);
        self.b(op);
        self.modrm_rr(reg, rm);
    }

    fn sd_ss(double: bool) -> Option<u8> {
        Some(if double { 0xF2 } else { 0xF3 })
    }

    /// movsd/movss xmm, [base+disp] (upper part zeroed).
    pub fn movs_load(&mut self, double: bool, x: u8, base: u8, disp: i32) {
        self.sse_mem(Self::sd_ss(double), 0x10, x, base, disp);
    }

    /// movq r64, xmm.
    pub fn movq_from_xmm(&mut self, r: u8, x: u8) {
        self.sse_rr(Some(0x66), true, 0x7E, x, r);
    }

    /// movq xmm, r64.
    pub fn movq_to_xmm(&mut self, x: u8, r: u8) {
        self.sse_rr(Some(0x66), true, 0x6E, x, r);
    }

    /// Scalar arithmetic: 0x58 add, 0x59 mul, 0x5C sub, 0x5E div, 0x51 sqrt,
    /// 0x5A convert to the other precision.
    pub fn fp_op(&mut self, double: bool, op: u8, dst: u8, src: u8) {
        self.sse_rr(Self::sd_ss(double), false, op, dst, src);
    }

    /// ucomisd/ucomiss (or comisd/comiss when `signal`).
    pub fn fp_cmp(&mut self, double: bool, signal: bool, a: u8, b: u8) {
        let p = if double { Some(0x66) } else { None };
        self.sse_rr(p, false, if signal { 0x2F } else { 0x2E }, a, b);
    }

    /// xorps x, x.
    pub fn xmm_zero(&mut self, x: u8) {
        self.sse_rr(None, false, 0x57, x, x);
    }

    /// cvtsi2sd/ss xmm, r32/r64.
    pub fn cvt_int_to_fp(&mut self, double: bool, w: bool, x: u8, r: u8) {
        self.sse_rr(Self::sd_ss(double), w, 0x2A, x, r);
    }

    /// cvttsd2si/cvttss2si r32/r64, xmm.
    pub fn cvt_fp_to_int(&mut self, double: bool, w: bool, r: u8, x: u8) {
        self.sse_rr(Self::sd_ss(double), w, 0x2C, r, x);
    }

    /// ldmxcsr [base+disp].
    pub fn ldmxcsr(&mut self, base: u8, disp: i32) {
        self.sse_mem(None, 0xAE, 2, base, disp);
    }

    /// stmxcsr [base+disp].
    pub fn stmxcsr(&mut self, base: u8, disp: i32) {
        self.sse_mem(None, 0xAE, 3, base, disp);
    }

    /// VEX FMA, 231 form: dst = op(src1 * src2, dst). `op`: 0xB9 vfmadd,
    /// 0xBB vfmsub, 0xBD vfnmadd, 0xBF vfnmsub. xmm0-7 only.
    pub fn fma231(&mut self, double: bool, op: u8, dst: u8, src1: u8, src2: u8) {
        self.b(0xC4);
        self.b(0xE2); // R, X, B clear (inverted); map 0F38
        self.b((u8::from(double) << 7) | ((!src1 & 0xF) << 3) | 0x01); // W, vvvv, L=0, pp=66
        self.b(op);
        self.modrm_rr(dst, src2);
    }

    // ---- Packed SSE (xmm0-xmm7; generated code uses xmm0-xmm5, which
    // every host ABI lets a function clobber) ----

    /// prefix 0F <op...> /r, register to register (xmm `reg`, xmm or GPR
    /// `rm`), then an optional immediate.
    pub fn sse_ops(&mut self, prefix: Option<u8>, op: &[u8], reg: u8, rm: u8, imm: Option<u8>) {
        if let Some(p) = prefix {
            self.b(p);
        }
        self.rex(false, reg, rm, false);
        self.b(0x0F);
        for &o in op {
            self.b(o);
        }
        self.modrm_rr(reg, rm);
        if let Some(i) = imm {
            self.b(i);
        }
    }

    /// A packed operation, dst = dst op src. `op` is what follows the
    /// 0F escape; the 66 prefix is given separately (`p66`).
    pub fn packed(&mut self, p66: bool, op: &[u8], dst: u8, src: u8) {
        self.sse_ops(p66.then_some(0x66), op, dst, src, None);
    }

    /// The same with an immediate byte.
    pub fn packed_imm(&mut self, p66: bool, op: &[u8], dst: u8, src: u8, imm: u8) {
        self.sse_ops(p66.then_some(0x66), op, dst, src, Some(imm));
    }

    /// Shift every lane by an immediate: `op` 0x71 (16-bit), 0x72 (32),
    /// 0x73 (64); `ext` 2 logical right, 4 arithmetic right, 6 left.
    pub fn pshift_imm(&mut self, op: u8, ext: u8, x: u8, n: u8) {
        self.sse_ops(Some(0x66), &[op], ext, x, Some(n));
    }

    /// movdqu xmm, [base+disp].
    pub fn movdqu_load(&mut self, x: u8, base: u8, disp: i32) {
        self.sse_mem(Some(0xF3), 0x6F, x, base, disp);
    }

    /// movdqu [base+disp], xmm.
    pub fn movdqu_store(&mut self, base: u8, disp: i32, x: u8) {
        self.sse_mem(Some(0xF3), 0x7F, x, base, disp);
    }

    /// movq xmm, [base+disp] (the upper half cleared).
    pub fn movq_load(&mut self, x: u8, base: u8, disp: i32) {
        self.sse_mem(Some(0xF3), 0x7E, x, base, disp);
    }

    /// movq xmm, xmm: keeps the low half, clears the upper one.
    pub fn movq_rr(&mut self, dst: u8, src: u8) {
        self.sse_ops(Some(0xF3), &[0x7E], dst, src, None);
    }

    /// movaps xmm, xmm.
    pub fn movaps(&mut self, dst: u8, src: u8) {
        self.sse_ops(None, &[0x28], dst, src, None);
    }

    /// pmovmskb / movmskps / movmskpd r32, xmm: `op` (0xD7 with 66,
    /// 0x50 without, 0x50 with 66).
    pub fn movmsk(&mut self, p66: bool, op: u8, r: u8, x: u8) {
        self.sse_ops(p66.then_some(0x66), &[op], r, x, None);
    }

    pub fn sub_rsp(&mut self, n: i8) {
        self.b(0x48);
        self.b(0x83);
        self.modrm_rr(5, RSP);
        self.b(n as u8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings_match_a_reference_assembler() {
        let mut a = Asm::new();
        a.load(true, RAX, RBX, 0x10); // mov rax, [rbx+0x10]
        a.store(false, RBX, 0x20, R9); // mov [rbx+0x20], r9d
        a.alu(Alu::Add, true, RAX, RCX); // add rax, rcx
        a.alu_imm(Alu::Cmp, false, RDX, -1); // cmp edx, -1
        a.shift_imm(Shift::Sar, true, R10, 3); // sar r10, 3
        a.setcc(CC_O, R8); // seto r8b
        a.extend(true, 32, true, RAX, RCX); // movsxd rax, ecx
        a.extend(false, 8, false, RAX, RSI); // movzx eax, sil
        a.cmov(CC_AE, true, RAX, RCX); // cmovae rax, rcx
        a.mov_imm(RCX, 0x1234_5678_9ABC); // movabs rcx, ...
        let base = a.buf.len();
        a.lock_cmpxchg(4, R9, RDX); // lock cmpxchg [r9], edx
        a.lock_cmpxchg(1, R9, RSI); // lock cmpxchg [r9], sil
        a.lock_xadd(8, R9, RDX); // lock xadd [r9], rdx
        a.xchg_mem(2, R9, RDX); // xchg [r9], dx
        a.movs_load(true, 1, RBX, 0x10); // movsd xmm1, [rbx+0x10]
        a.movq_from_xmm(RAX, 0); // movq rax, xmm0
        a.movq_to_xmm(2, R10); // movq xmm2, r10
        a.fp_op(false, 0x58, 0, 1); // addss xmm0, xmm1
        a.fp_cmp(true, false, 0, 1); // ucomisd xmm0, xmm1
        a.cvt_int_to_fp(true, true, 0, RCX); // cvtsi2sd xmm0, rcx
        a.cvt_fp_to_int(false, false, RAX, 1); // cvttss2si eax, xmm1
        a.stmxcsr(RBX, 0x40); // stmxcsr [rbx+0x40]
        a.fma231(true, 0xB9, 0, 1, 2); // vfmadd231sd xmm0, xmm1, xmm2
        a.fma231(false, 0xBF, 0, 1, 2); // vfnmsub231ss xmm0, xmm1, xmm2
        let packed = a.buf.len();
        a.packed(true, &[0xFE], 0, 1); // paddd xmm0, xmm1
        a.packed(true, &[0x38, 0x40], 2, 3); // pmulld xmm2, xmm3
        a.packed_imm(false, &[0xC2], 4, 5, 3); // cmpunordps xmm4, xmm5
        a.packed_imm(true, &[0x3A, 0x0F], 0, 1, 7); // palignr xmm0, xmm1, 7
        a.pshift_imm(0x72, 4, 1, 5); // psrad xmm1, 5
        a.movdqu_load(0, RBX, 0x100); // movdqu xmm0, [rbx+0x100]
        a.movdqu_store(RBX, 0x110, 2); // movdqu [rbx+0x110], xmm2
        a.movq_load(1, RBX, 0x120); // movq xmm1, [rbx+0x120]
        a.movq_rr(0, 0); // movq xmm0, xmm0
        a.movaps(3, 4); // movaps xmm3, xmm4
        a.movmsk(true, 0xD7, RAX, 1); // pmovmskb eax, xmm1
        a.movmsk(false, 0x50, RCX, 2); // movmskps ecx, xmm2
        assert_eq!(
            a.buf[packed..],
            [
                0x66, 0x0F, 0xFE, 0xC1, //
                0x66, 0x0F, 0x38, 0x40, 0xD3, //
                0x0F, 0xC2, 0xE5, 0x03, //
                0x66, 0x0F, 0x3A, 0x0F, 0xC1, 0x07, //
                0x66, 0x0F, 0x72, 0xE1, 0x05, //
                0xF3, 0x0F, 0x6F, 0x83, 0x00, 0x01, 0, 0, //
                0xF3, 0x0F, 0x7F, 0x93, 0x10, 0x01, 0, 0, //
                0xF3, 0x0F, 0x7E, 0x8B, 0x20, 0x01, 0, 0, //
                0xF3, 0x0F, 0x7E, 0xC0, //
                0x0F, 0x28, 0xDC, //
                0x66, 0x0F, 0xD7, 0xC1, //
                0x0F, 0x50, 0xCA, //
            ]
        );
        a.buf.truncate(packed);
        assert_eq!(
            a.buf[base..],
            [
                0xF0, 0x41, 0x0F, 0xB1, 0x11, //
                0xF0, 0x41, 0x0F, 0xB0, 0x31, //
                0xF0, 0x49, 0x0F, 0xC1, 0x11, //
                0x66, 0x41, 0x87, 0x11, //
                0xF2, 0x0F, 0x10, 0x8B, 0x10, 0, 0, 0, //
                0x66, 0x48, 0x0F, 0x7E, 0xC0, //
                0x66, 0x49, 0x0F, 0x6E, 0xD2, //
                0xF3, 0x0F, 0x58, 0xC1, //
                0x66, 0x0F, 0x2E, 0xC1, //
                0xF2, 0x48, 0x0F, 0x2A, 0xC1, //
                0xF3, 0x0F, 0x2C, 0xC1, //
                0x0F, 0xAE, 0x9B, 0x40, 0, 0, 0, //
                0xC4, 0xE2, 0xF1, 0xB9, 0xC2, //
                0xC4, 0xE2, 0x71, 0xBF, 0xC2, //
            ]
        );
        a.buf.truncate(base);
        assert_eq!(
            a.buf,
            [
                0x48, 0x8B, 0x83, 0x10, 0, 0, 0, //
                0x44, 0x89, 0x8B, 0x20, 0, 0, 0, //
                0x48, 0x01, 0xC8, //
                0x81, 0xFA, 0xFF, 0xFF, 0xFF, 0xFF, //
                0x49, 0xC1, 0xFA, 0x03, //
                0x41, 0x0F, 0x90, 0xC0, //
                0x48, 0x63, 0xC1, //
                0x40, 0x0F, 0xB6, 0xC6, //
                0x48, 0x0F, 0x43, 0xC1, //
                0x48, 0xB9, 0xBC, 0x9A, 0x78, 0x56, 0x34, 0x12, 0, 0,
            ]
        );
    }
}
