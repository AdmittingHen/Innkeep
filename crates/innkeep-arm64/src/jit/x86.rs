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

/// ALU operations (the /digit of the 0x81 group, and the r/m,r opcodes).
#[derive(Clone, Copy)]
pub enum Alu {
    Add = 0,
    Or = 1,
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
        match bytes {
            8 => self.load(true, dst, base, 0),
            4 => self.load(false, dst, base, 0),
            _ => {
                self.rex(false, dst, base, false);
                self.b(0x0F);
                self.b(if bytes == 2 { 0xB7 } else { 0xB6 });
                self.modrm_mem(dst, base, 0);
            }
        }
    }

    /// Store of the low `bytes` of src to [base].
    pub fn store_sized(&mut self, bytes: u32, base: u8, src: u8) {
        match bytes {
            8 => self.store(true, base, 0, src),
            4 => self.store(false, base, 0, src),
            2 => {
                self.b(0x66);
                self.store(false, base, 0, src);
            }
            _ => {
                self.rex(false, src, base, src >= 4);
                self.b(0x88);
                self.modrm_mem(src, base, 0);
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
