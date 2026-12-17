// SPDX-License-Identifier: GPL-2.0-or-later
//! An interpreter for the 16-bit real-mode subset of x86.
//!
//! This is the first step of the software engine. It runs real-mode boot
//! code (the stage every x86 guest, BIOS or bootloader starts in) on any host
//! CPU. Protected mode, long mode, ARM64 and the JIT come in later
//! milestones; the structure (decode, execute, exit on I/O) stays the same.

use openbox_core::{CpuRegisters, Error, GuestMemory, RealModeEntry, Result, VcpuExit};

// Register numbers as encoded in x86 instructions.
const AX: usize = 0;
const CX: usize = 1;
const DX: usize = 2;
const BX: usize = 3;
const SP: usize = 4;
const BP: usize = 5;
const SI: usize = 6;
const DI: usize = 7;

// Segment register numbers as encoded in x86 instructions.
const ES: usize = 0;
const CS: usize = 1;
const SS: usize = 2;
const DS: usize = 3;

pub const FLAG_CF: u16 = 0x0001;
pub const FLAG_PF: u16 = 0x0004;
pub const FLAG_AF: u16 = 0x0010;
pub const FLAG_ZF: u16 = 0x0040;
pub const FLAG_SF: u16 = 0x0080;
pub const FLAG_IF: u16 = 0x0200;
pub const FLAG_DF: u16 = 0x0400;
pub const FLAG_OF: u16 = 0x0800;
const FLAGS_FIXED: u16 = 0x0002;

/// Real mode sees 1 MiB (A20 gate disabled).
const ADDRESS_MASK: u32 = 0xF_FFFF;

/// A decoded ModRM operand.
#[derive(Debug, Clone, Copy)]
enum Operand {
    Reg(usize),
    Mem { seg: usize, off: u16 },
}

#[derive(Debug, Clone, Copy)]
enum Alu {
    Add,
    Or,
    Adc,
    Sbb,
    And,
    Sub,
    Xor,
    Cmp,
}

impl Alu {
    fn from_index(i: u8) -> Self {
        match i & 7 {
            0 => Alu::Add,
            1 => Alu::Or,
            2 => Alu::Adc,
            3 => Alu::Sbb,
            4 => Alu::And,
            5 => Alu::Sub,
            6 => Alu::Xor,
            _ => Alu::Cmp,
        }
    }
}

/// The result of executing one instruction.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Continue,
    Exit(VcpuExit),
}

/// Where the value of a pending `IN` goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingIn {
    Al,
    Ax,
}

#[derive(Debug, Clone)]
pub struct Cpu {
    regs: [u16; 8],
    sregs: [u16; 4],
    ip: u16,
    flags: u16,
    pending_in: Option<PendingIn>,
    /// Segment override prefix for the current instruction.
    seg_override: Option<usize>,
    /// Address of the current instruction, for error reports.
    inst_cs: u16,
    inst_ip: u16,
}

impl Cpu {
    pub fn new(entry: &RealModeEntry) -> Self {
        let mut cpu = Self {
            regs: [0; 8],
            sregs: [0; 4],
            ip: entry.ip,
            flags: FLAGS_FIXED,
            pending_in: None,
            seg_override: None,
            inst_cs: entry.cs,
            inst_ip: entry.ip,
        };
        cpu.sregs[CS] = entry.cs;
        cpu.sregs[SS] = entry.ss;
        cpu.regs[SP] = entry.sp;
        cpu
    }

    pub fn registers(&self) -> CpuRegisters {
        CpuRegisters {
            ax: self.regs[AX],
            bx: self.regs[BX],
            cx: self.regs[CX],
            dx: self.regs[DX],
            si: self.regs[SI],
            di: self.regs[DI],
            bp: self.regs[BP],
            sp: self.regs[SP],
            ip: self.ip,
            flags: self.flags,
            cs: self.sregs[CS],
            ds: self.sregs[DS],
            es: self.sregs[ES],
            ss: self.sregs[SS],
        }
    }

    pub fn flag(&self, f: u16) -> bool {
        self.flags & f != 0
    }

    fn set_flag(&mut self, f: u16, on: bool) {
        if on {
            self.flags |= f;
        } else {
            self.flags &= !f;
        }
    }

    /// Completes a pending `IN` with the value the device returned.
    pub fn complete_io_in(&mut self, value: u32) {
        match self.pending_in.take() {
            Some(PendingIn::Al) => self.set_reg8(0, value as u8),
            Some(PendingIn::Ax) => self.regs[AX] = value as u16,
            None => {}
        }
    }

    // ---- registers -------------------------------------------------------

    /// 8-bit registers: 0-3 are AL CL DL BL, 4-7 are AH CH DH BH.
    fn reg8(&self, r: usize) -> u8 {
        let w = self.regs[r & 3];
        if r < 4 {
            w as u8
        } else {
            (w >> 8) as u8
        }
    }

    fn set_reg8(&mut self, r: usize, v: u8) {
        let w = &mut self.regs[r & 3];
        if r < 4 {
            *w = (*w & 0xFF00) | u16::from(v);
        } else {
            *w = (*w & 0x00FF) | (u16::from(v) << 8);
        }
    }

    // ---- memory ----------------------------------------------------------

    fn linear(&self, seg: usize, off: u16) -> u64 {
        u64::from(((u32::from(self.sregs[seg]) << 4) + u32::from(off)) & ADDRESS_MASK)
    }

    fn read8(&self, mem: &GuestMemory, seg: usize, off: u16) -> Result<u8> {
        mem.read_u8(self.linear(seg, off))
    }

    fn read16(&self, mem: &GuestMemory, seg: usize, off: u16) -> Result<u16> {
        // Two byte reads so a word at offset 0xFFFF wraps inside the segment.
        let lo = self.read8(mem, seg, off)?;
        let hi = self.read8(mem, seg, off.wrapping_add(1))?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    fn write8(&self, mem: &GuestMemory, seg: usize, off: u16, v: u8) -> Result<()> {
        mem.write_u8(self.linear(seg, off), v)
    }

    fn write16(&self, mem: &GuestMemory, seg: usize, off: u16, v: u16) -> Result<()> {
        let [lo, hi] = v.to_le_bytes();
        self.write8(mem, seg, off, lo)?;
        self.write8(mem, seg, off.wrapping_add(1), hi)
    }

    fn fetch8(&mut self, mem: &GuestMemory) -> Result<u8> {
        let v = self.read8(mem, CS, self.ip)?;
        self.ip = self.ip.wrapping_add(1);
        Ok(v)
    }

    fn fetch16(&mut self, mem: &GuestMemory) -> Result<u16> {
        let v = self.read16(mem, CS, self.ip)?;
        self.ip = self.ip.wrapping_add(2);
        Ok(v)
    }

    fn push(&mut self, mem: &GuestMemory, v: u16) -> Result<()> {
        self.regs[SP] = self.regs[SP].wrapping_sub(2);
        self.write16(mem, SS, self.regs[SP], v)
    }

    fn pop(&mut self, mem: &GuestMemory) -> Result<u16> {
        let v = self.read16(mem, SS, self.regs[SP])?;
        self.regs[SP] = self.regs[SP].wrapping_add(2);
        Ok(v)
    }

    fn data_seg(&self, default: usize) -> usize {
        self.seg_override.unwrap_or(default)
    }

    // ---- ModRM -----------------------------------------------------------

    /// Decodes a ModRM byte; returns the `reg` field and the r/m operand.
    fn modrm(&mut self, mem: &GuestMemory) -> Result<(usize, Operand)> {
        let b = self.fetch8(mem)?;
        let md = b >> 6;
        let reg = usize::from((b >> 3) & 7);
        let rm = usize::from(b & 7);
        if md == 3 {
            return Ok((reg, Operand::Reg(rm)));
        }
        let r = &self.regs;
        let (base, default_seg) = match rm {
            0 => (r[BX].wrapping_add(r[SI]), DS),
            1 => (r[BX].wrapping_add(r[DI]), DS),
            2 => (r[BP].wrapping_add(r[SI]), SS),
            3 => (r[BP].wrapping_add(r[DI]), SS),
            4 => (r[SI], DS),
            5 => (r[DI], DS),
            6 if md == 0 => (0, DS), // direct address, disp16 follows
            6 => (r[BP], SS),
            _ => (r[BX], DS),
        };
        let disp = match md {
            0 if rm == 6 => self.fetch16(mem)?,
            0 => 0,
            1 => self.fetch8(mem)? as i8 as u16,
            _ => self.fetch16(mem)?,
        };
        let seg = self.data_seg(default_seg);
        Ok((
            reg,
            Operand::Mem {
                seg,
                off: base.wrapping_add(disp),
            },
        ))
    }

    fn get8(&self, mem: &GuestMemory, op: Operand) -> Result<u8> {
        match op {
            Operand::Reg(r) => Ok(self.reg8(r)),
            Operand::Mem { seg, off } => self.read8(mem, seg, off),
        }
    }

    fn set8(&mut self, mem: &GuestMemory, op: Operand, v: u8) -> Result<()> {
        match op {
            Operand::Reg(r) => {
                self.set_reg8(r, v);
                Ok(())
            }
            Operand::Mem { seg, off } => self.write8(mem, seg, off, v),
        }
    }

    fn get16(&self, mem: &GuestMemory, op: Operand) -> Result<u16> {
        match op {
            Operand::Reg(r) => Ok(self.regs[r]),
            Operand::Mem { seg, off } => self.read16(mem, seg, off),
        }
    }

    fn set16(&mut self, mem: &GuestMemory, op: Operand, v: u16) -> Result<()> {
        match op {
            Operand::Reg(r) => {
                self.regs[r] = v;
                Ok(())
            }
            Operand::Mem { seg, off } => self.write16(mem, seg, off, v),
        }
    }

    fn get(&self, mem: &GuestMemory, op: Operand, word: bool) -> Result<u16> {
        if word {
            self.get16(mem, op)
        } else {
            self.get8(mem, op).map(u16::from)
        }
    }

    fn set(&mut self, mem: &GuestMemory, op: Operand, word: bool, v: u16) -> Result<()> {
        if word {
            self.set16(mem, op, v)
        } else {
            self.set8(mem, op, v as u8)
        }
    }

    // ---- flags and arithmetic ---------------------------------------------

    fn set_szp(&mut self, r: u32, word: bool) {
        let (mask, sign) = if word { (0xFFFF, 0x8000) } else { (0xFF, 0x80) };
        self.set_flag(FLAG_ZF, r & mask == 0);
        self.set_flag(FLAG_SF, r & sign != 0);
        self.set_flag(FLAG_PF, (r as u8).count_ones() % 2 == 0);
    }

    fn alu(&mut self, op: Alu, a: u16, b: u16, word: bool) -> u16 {
        let (mask, sign): (u32, u32) = if word { (0xFFFF, 0x8000) } else { (0xFF, 0x80) };
        let (a, b) = (u32::from(a) & mask, u32::from(b) & mask);
        let carry = u32::from(self.flag(FLAG_CF));
        let r = match op {
            Alu::Add | Alu::Adc => {
                let c = if matches!(op, Alu::Adc) { carry } else { 0 };
                let r = a + b + c;
                self.set_flag(FLAG_CF, r > mask);
                self.set_flag(FLAG_OF, (a ^ r) & (b ^ r) & sign != 0);
                self.set_flag(FLAG_AF, (a ^ b ^ r) & 0x10 != 0);
                r
            }
            Alu::Sub | Alu::Sbb | Alu::Cmp => {
                let c = if matches!(op, Alu::Sbb) { carry } else { 0 };
                let r = a.wrapping_sub(b).wrapping_sub(c);
                self.set_flag(FLAG_CF, a < b + c);
                self.set_flag(FLAG_OF, (a ^ b) & (a ^ r) & sign != 0);
                self.set_flag(FLAG_AF, (a ^ b ^ r) & 0x10 != 0);
                r
            }
            Alu::And | Alu::Or | Alu::Xor => {
                let r = match op {
                    Alu::And => a & b,
                    Alu::Or => a | b,
                    _ => a ^ b,
                };
                self.set_flag(FLAG_CF, false);
                self.set_flag(FLAG_OF, false);
                self.set_flag(FLAG_AF, false);
                r
            }
        };
        self.set_szp(r, word);
        (r & mask) as u16
    }

    /// INC and DEC: like ADD/SUB 1 but CF is preserved.
    fn inc_dec(&mut self, v: u16, word: bool, dec: bool) -> u16 {
        let cf = self.flag(FLAG_CF);
        let r = self.alu(if dec { Alu::Sub } else { Alu::Add }, v, 1, word);
        self.set_flag(FLAG_CF, cf);
        r
    }

    fn shift(&mut self, kind: usize, v: u16, count: u8, word: bool) -> Result<u16> {
        let count = count & 0x1F;
        if count == 0 {
            return Ok(v);
        }
        let bits: u32 = if word { 16 } else { 8 };
        let mask: u32 = if word { 0xFFFF } else { 0xFF };
        let sign: u32 = 1 << (bits - 1);
        let mut x = u32::from(v) & mask;
        let mut cf = self.flag(FLAG_CF);
        for _ in 0..count {
            match kind {
                0 => {
                    // ROL
                    cf = x & sign != 0;
                    x = ((x << 1) | u32::from(cf)) & mask;
                }
                1 => {
                    // ROR
                    cf = x & 1 != 0;
                    x = (x >> 1) | if cf { sign } else { 0 };
                }
                2 => {
                    // RCL
                    let out = x & sign != 0;
                    x = ((x << 1) | u32::from(cf)) & mask;
                    cf = out;
                }
                3 => {
                    // RCR
                    let out = x & 1 != 0;
                    x = (x >> 1) | if cf { sign } else { 0 };
                    cf = out;
                }
                4 | 6 => {
                    // SHL / SAL
                    cf = x & sign != 0;
                    x = (x << 1) & mask;
                }
                5 => {
                    // SHR
                    cf = x & 1 != 0;
                    x >>= 1;
                }
                _ => {
                    // SAR
                    cf = x & 1 != 0;
                    x = (x >> 1) | (x & sign);
                }
            }
        }
        self.set_flag(FLAG_CF, cf);
        let msb = x & sign != 0;
        let of = match kind {
            0 | 2 | 4 | 6 => msb != cf,
            1 | 3 => msb != (x & (sign >> 1) != 0),
            5 => u32::from(v) & sign != 0,
            _ => false,
        };
        self.set_flag(FLAG_OF, of);
        if kind >= 4 {
            self.set_szp(x, word);
        }
        Ok(x as u16)
    }

    fn condition(&self, cc: u8) -> bool {
        let (cf, zf, sf, of, pf) = (
            self.flag(FLAG_CF),
            self.flag(FLAG_ZF),
            self.flag(FLAG_SF),
            self.flag(FLAG_OF),
            self.flag(FLAG_PF),
        );
        let base = match cc >> 1 {
            0 => of,
            1 => cf,
            2 => zf,
            3 => cf || zf,
            4 => sf,
            5 => pf,
            6 => sf != of,
            _ => zf || sf != of,
        };
        base != (cc & 1 != 0)
    }

    fn jump_rel(&mut self, rel: u16) {
        self.ip = self.ip.wrapping_add(rel);
    }

    /// Real-mode software interrupt through the vector table at 0:0.
    fn interrupt(&mut self, mem: &GuestMemory, vector: u8) -> Result<()> {
        let new_ip = mem.read_u16(u64::from(vector) * 4)?;
        let new_cs = mem.read_u16(u64::from(vector) * 4 + 2)?;
        self.push(mem, self.flags)?;
        self.push(mem, self.sregs[CS])?;
        self.push(mem, self.ip)?;
        self.set_flag(FLAG_IF, false);
        self.sregs[CS] = new_cs;
        self.ip = new_ip;
        Ok(())
    }

    fn unsupported(&self, opcode: u8) -> Error {
        Error::UnsupportedInstruction {
            cs: self.inst_cs,
            ip: self.inst_ip,
            opcode,
        }
    }

    // ---- string instructions ----------------------------------------------

    fn string_step(&self) -> u16 {
        if self.flag(FLAG_DF) {
            0u16.wrapping_sub(1)
        } else {
            1
        }
    }

    fn string_op(&mut self, mem: &GuestMemory, opcode: u8, rep: bool) -> Result<()> {
        let word = opcode & 1 == 1;
        let delta = self.string_step().wrapping_mul(if word { 2 } else { 1 });
        loop {
            if rep && self.regs[CX] == 0 {
                break;
            }
            let src_seg = self.data_seg(DS);
            match opcode & 0xFE {
                0xA4 => {
                    // MOVS
                    let v = self.get(
                        mem,
                        Operand::Mem {
                            seg: src_seg,
                            off: self.regs[SI],
                        },
                        word,
                    )?;
                    self.set(
                        mem,
                        Operand::Mem {
                            seg: ES,
                            off: self.regs[DI],
                        },
                        word,
                        v,
                    )?;
                    self.regs[SI] = self.regs[SI].wrapping_add(delta);
                    self.regs[DI] = self.regs[DI].wrapping_add(delta);
                }
                0xAA => {
                    // STOS
                    let v = self.regs[AX];
                    self.set(
                        mem,
                        Operand::Mem {
                            seg: ES,
                            off: self.regs[DI],
                        },
                        word,
                        v,
                    )?;
                    self.regs[DI] = self.regs[DI].wrapping_add(delta);
                }
                _ => {
                    // LODS
                    let v = self.get(
                        mem,
                        Operand::Mem {
                            seg: src_seg,
                            off: self.regs[SI],
                        },
                        word,
                    )?;
                    if word {
                        self.regs[AX] = v;
                    } else {
                        self.set_reg8(0, v as u8);
                    }
                    self.regs[SI] = self.regs[SI].wrapping_add(delta);
                }
            }
            if !rep {
                break;
            }
            self.regs[CX] = self.regs[CX].wrapping_sub(1);
        }
        Ok(())
    }

    // ---- execution ----------------------------------------------------------

    /// Executes one instruction.
    pub fn step(&mut self, mem: &GuestMemory) -> Result<Step> {
        self.inst_cs = self.sregs[CS];
        self.inst_ip = self.ip;
        self.seg_override = None;
        let mut rep = false;

        let mut op = self.fetch8(mem)?;
        // Prefixes.
        loop {
            match op {
                0x26 => self.seg_override = Some(ES),
                0x2E => self.seg_override = Some(CS),
                0x36 => self.seg_override = Some(SS),
                0x3E => self.seg_override = Some(DS),
                0xF3 | 0xF2 => rep = true,
                _ => break,
            }
            op = self.fetch8(mem)?;
        }

        match op {
            // ALU r/m,reg / reg,r/m / acc,imm
            0x00..=0x3F if op & 7 < 6 => {
                let kind = Alu::from_index(op >> 3);
                let word = op & 1 == 1;
                match op & 7 {
                    0 | 1 => {
                        let (reg, rm) = self.modrm(mem)?;
                        let a = self.get(mem, rm, word)?;
                        let b = self.get(mem, Operand::Reg(reg), word)?;
                        let r = self.alu(kind, a, b, word);
                        if !matches!(kind, Alu::Cmp) {
                            self.set(mem, rm, word, r)?;
                        }
                    }
                    2 | 3 => {
                        let (reg, rm) = self.modrm(mem)?;
                        let a = self.get(mem, Operand::Reg(reg), word)?;
                        let b = self.get(mem, rm, word)?;
                        let r = self.alu(kind, a, b, word);
                        if !matches!(kind, Alu::Cmp) {
                            self.set(mem, Operand::Reg(reg), word, r)?;
                        }
                    }
                    _ => {
                        let b = if word {
                            self.fetch16(mem)?
                        } else {
                            u16::from(self.fetch8(mem)?)
                        };
                        let a = self.get(mem, Operand::Reg(AX), word)?;
                        let r = self.alu(kind, a, b, word);
                        if !matches!(kind, Alu::Cmp) {
                            self.set(mem, Operand::Reg(AX), word, r)?;
                        }
                    }
                }
            }
            // PUSH/POP segment registers
            0x06 | 0x0E | 0x16 | 0x1E => self.push(mem, self.sregs[usize::from(op >> 3)])?,
            0x07 | 0x17 | 0x1F => {
                let v = self.pop(mem)?;
                self.sregs[usize::from(op >> 3)] = v;
            }
            0x40..=0x47 => {
                let r = usize::from(op & 7);
                self.regs[r] = self.inc_dec(self.regs[r], true, false);
            }
            0x48..=0x4F => {
                let r = usize::from(op & 7);
                self.regs[r] = self.inc_dec(self.regs[r], true, true);
            }
            0x50..=0x57 => {
                // PUSH SP pushes the value before the decrement on 8086.
                self.push(mem, self.regs[usize::from(op & 7)])?;
            }
            0x58..=0x5F => {
                let v = self.pop(mem)?;
                self.regs[usize::from(op & 7)] = v;
            }
            0x70..=0x7F => {
                let rel = self.fetch8(mem)? as i8 as u16;
                if self.condition(op & 0x0F) {
                    self.jump_rel(rel);
                }
            }
            0x80 | 0x81 | 0x83 => {
                let word = op != 0x80;
                let (reg, rm) = self.modrm(mem)?;
                let b = match op {
                    0x81 => self.fetch16(mem)?,
                    0x83 => self.fetch8(mem)? as i8 as u16,
                    _ => u16::from(self.fetch8(mem)?),
                };
                let kind = Alu::from_index(reg as u8);
                let a = self.get(mem, rm, word)?;
                let r = self.alu(kind, a, b, word);
                if !matches!(kind, Alu::Cmp) {
                    self.set(mem, rm, word, r)?;
                }
            }
            0x84 | 0x85 => {
                let word = op == 0x85;
                let (reg, rm) = self.modrm(mem)?;
                let a = self.get(mem, rm, word)?;
                let b = self.get(mem, Operand::Reg(reg), word)?;
                self.alu(Alu::And, a, b, word);
            }
            0x86 | 0x87 => {
                let word = op == 0x87;
                let (reg, rm) = self.modrm(mem)?;
                let a = self.get(mem, rm, word)?;
                let b = self.get(mem, Operand::Reg(reg), word)?;
                self.set(mem, rm, word, b)?;
                self.set(mem, Operand::Reg(reg), word, a)?;
            }
            0x88..=0x8B => {
                let word = op & 1 == 1;
                let (reg, rm) = self.modrm(mem)?;
                if op & 2 == 0 {
                    let v = self.get(mem, Operand::Reg(reg), word)?;
                    self.set(mem, rm, word, v)?;
                } else {
                    let v = self.get(mem, rm, word)?;
                    self.set(mem, Operand::Reg(reg), word, v)?;
                }
            }
            0x8C => {
                let (reg, rm) = self.modrm(mem)?;
                self.set16(mem, rm, self.sregs[reg & 3])?;
            }
            0x8D => {
                let (reg, rm) = self.modrm(mem)?;
                match rm {
                    Operand::Mem { off, .. } => self.regs[reg] = off,
                    Operand::Reg(_) => return Err(self.unsupported(op)),
                }
            }
            0x8E => {
                let (reg, rm) = self.modrm(mem)?;
                let v = self.get16(mem, rm)?;
                if reg & 3 == CS {
                    return Err(self.unsupported(op));
                }
                self.sregs[reg & 3] = v;
            }
            0x90 => {}
            0x91..=0x97 => self.regs.swap(AX, usize::from(op & 7)),
            0x98 => self.regs[AX] = self.reg8(0) as i8 as i16 as u16,
            0x99 => {
                self.regs[DX] = if self.regs[AX] & 0x8000 != 0 {
                    0xFFFF
                } else {
                    0
                }
            }
            0x9C => self.push(mem, self.flags)?,
            0x9D => {
                let v = self.pop(mem)?;
                self.flags = (v & 0x0FD5) | FLAGS_FIXED;
            }
            0xA0..=0xA3 => {
                let word = op & 1 == 1;
                let off = self.fetch16(mem)?;
                let m = Operand::Mem {
                    seg: self.data_seg(DS),
                    off,
                };
                if op < 0xA2 {
                    let v = self.get(mem, m, word)?;
                    self.set(mem, Operand::Reg(AX), word, v)?;
                } else {
                    let v = self.get(mem, Operand::Reg(AX), word)?;
                    self.set(mem, m, word, v)?;
                }
            }
            0xA4 | 0xA5 | 0xAA..=0xAD => self.string_op(mem, op, rep)?,
            0xA8 => {
                let b = u16::from(self.fetch8(mem)?);
                self.alu(Alu::And, u16::from(self.reg8(0)), b, false);
            }
            0xA9 => {
                let b = self.fetch16(mem)?;
                self.alu(Alu::And, self.regs[AX], b, true);
            }
            0xB0..=0xB7 => {
                let v = self.fetch8(mem)?;
                self.set_reg8(usize::from(op & 7), v);
            }
            0xB8..=0xBF => {
                let v = self.fetch16(mem)?;
                self.regs[usize::from(op & 7)] = v;
            }
            0xC0 | 0xC1 | 0xD0..=0xD3 => {
                let word = op & 1 == 1;
                let (reg, rm) = self.modrm(mem)?;
                let count = match op {
                    0xC0 | 0xC1 => self.fetch8(mem)?,
                    0xD0 | 0xD1 => 1,
                    _ => self.reg8(1), // CL
                };
                let v = self.get(mem, rm, word)?;
                let r = self.shift(reg, v, count, word)?;
                self.set(mem, rm, word, r)?;
            }
            0xC2 => {
                let n = self.fetch16(mem)?;
                self.ip = self.pop(mem)?;
                self.regs[SP] = self.regs[SP].wrapping_add(n);
            }
            0xC3 => self.ip = self.pop(mem)?,
            0xC6 | 0xC7 => {
                let word = op == 0xC7;
                let (_, rm) = self.modrm(mem)?;
                let v = if word {
                    self.fetch16(mem)?
                } else {
                    u16::from(self.fetch8(mem)?)
                };
                self.set(mem, rm, word, v)?;
            }
            0xCC => self.interrupt(mem, 3)?,
            0xCD => {
                let v = self.fetch8(mem)?;
                self.interrupt(mem, v)?;
            }
            0xCF => {
                self.ip = self.pop(mem)?;
                self.sregs[CS] = self.pop(mem)?;
                let f = self.pop(mem)?;
                self.flags = (f & 0x0FD5) | FLAGS_FIXED;
            }
            0xE0..=0xE2 => {
                let rel = self.fetch8(mem)? as i8 as u16;
                self.regs[CX] = self.regs[CX].wrapping_sub(1);
                let zf = self.flag(FLAG_ZF);
                let take = self.regs[CX] != 0
                    && match op {
                        0xE0 => !zf,
                        0xE1 => zf,
                        _ => true,
                    };
                if take {
                    self.jump_rel(rel);
                }
            }
            0xE3 => {
                let rel = self.fetch8(mem)? as i8 as u16;
                if self.regs[CX] == 0 {
                    self.jump_rel(rel);
                }
            }
            // IN / OUT: the instruction completes, then the VMM handles the access.
            0xE4 | 0xE5 | 0xEC | 0xED => {
                let port = if op < 0xEC {
                    u16::from(self.fetch8(mem)?)
                } else {
                    self.regs[DX]
                };
                let word = op & 1 == 1;
                self.pending_in = Some(if word { PendingIn::Ax } else { PendingIn::Al });
                return Ok(Step::Exit(VcpuExit::IoIn {
                    port,
                    size: if word { 2 } else { 1 },
                }));
            }
            0xE6 | 0xE7 | 0xEE | 0xEF => {
                let port = if op < 0xEE {
                    u16::from(self.fetch8(mem)?)
                } else {
                    self.regs[DX]
                };
                let word = op & 1 == 1;
                let value = if word {
                    self.regs[AX]
                } else {
                    u16::from(self.reg8(0))
                };
                return Ok(Step::Exit(VcpuExit::IoOut {
                    port,
                    size: if word { 2 } else { 1 },
                    value: u32::from(value),
                }));
            }
            0xE8 => {
                let rel = self.fetch16(mem)?;
                self.push(mem, self.ip)?;
                self.jump_rel(rel);
            }
            0xE9 => {
                let rel = self.fetch16(mem)?;
                self.jump_rel(rel);
            }
            0xEA => {
                let ip = self.fetch16(mem)?;
                let cs = self.fetch16(mem)?;
                self.ip = ip;
                self.sregs[CS] = cs;
            }
            0xEB => {
                let rel = self.fetch8(mem)? as i8 as u16;
                self.jump_rel(rel);
            }
            0xF4 => return Ok(Step::Exit(VcpuExit::Halt)),
            0xF5 => self.flags ^= FLAG_CF,
            0xF6 | 0xF7 => self.group3(mem, op == 0xF7)?,
            0xF8 => self.set_flag(FLAG_CF, false),
            0xF9 => self.set_flag(FLAG_CF, true),
            0xFA => self.set_flag(FLAG_IF, false),
            0xFB => self.set_flag(FLAG_IF, true),
            0xFC => self.set_flag(FLAG_DF, false),
            0xFD => self.set_flag(FLAG_DF, true),
            0xFE | 0xFF => {
                let word = op == 0xFF;
                let (reg, rm) = self.modrm(mem)?;
                match reg {
                    0 | 1 => {
                        let v = self.get(mem, rm, word)?;
                        let r = self.inc_dec(v, word, reg == 1);
                        self.set(mem, rm, word, r)?;
                    }
                    2 if word => {
                        let target = self.get16(mem, rm)?;
                        self.push(mem, self.ip)?;
                        self.ip = target;
                    }
                    4 if word => self.ip = self.get16(mem, rm)?,
                    6 if word => {
                        let v = self.get16(mem, rm)?;
                        self.push(mem, v)?;
                    }
                    _ => return Err(self.unsupported(op)),
                }
            }
            _ => return Err(self.unsupported(op)),
        }
        Ok(Step::Continue)
    }

    fn group3(&mut self, mem: &GuestMemory, word: bool) -> Result<()> {
        let (reg, rm) = self.modrm(mem)?;
        match reg {
            0 | 1 => {
                let b = if word {
                    self.fetch16(mem)?
                } else {
                    u16::from(self.fetch8(mem)?)
                };
                let a = self.get(mem, rm, word)?;
                self.alu(Alu::And, a, b, word);
            }
            2 => {
                let v = self.get(mem, rm, word)?;
                self.set(mem, rm, word, !v)?;
            }
            3 => {
                let v = self.get(mem, rm, word)?;
                let r = self.alu(Alu::Sub, 0, v, word);
                self.set_flag(FLAG_CF, v != 0);
                self.set(mem, rm, word, r)?;
            }
            4 => {
                // MUL
                let v = u32::from(self.get(mem, rm, word)?);
                let high = if word {
                    let r = u32::from(self.regs[AX]) * v;
                    self.regs[AX] = r as u16;
                    self.regs[DX] = (r >> 16) as u16;
                    self.regs[DX] != 0
                } else {
                    let r = u32::from(self.reg8(0)) * v;
                    self.regs[AX] = r as u16;
                    self.regs[AX] & 0xFF00 != 0
                };
                self.set_flag(FLAG_CF, high);
                self.set_flag(FLAG_OF, high);
            }
            6 => {
                // DIV
                let divisor = u32::from(self.get(mem, rm, word)?);
                if divisor == 0 {
                    return Err(Error::GuestFault(format!(
                        "divide by zero at {:04x}:{:04x}",
                        self.inst_cs, self.inst_ip
                    )));
                }
                if word {
                    let n = (u32::from(self.regs[DX]) << 16) | u32::from(self.regs[AX]);
                    let q = n / divisor;
                    if q > 0xFFFF {
                        return Err(Error::GuestFault("divide overflow".into()));
                    }
                    self.regs[AX] = q as u16;
                    self.regs[DX] = (n % divisor) as u16;
                } else {
                    let n = u32::from(self.regs[AX]);
                    let q = n / divisor;
                    if q > 0xFF {
                        return Err(Error::GuestFault("divide overflow".into()));
                    }
                    self.regs[AX] = ((n % divisor) << 8) as u16 | q as u16;
                }
            }
            _ => return Err(self.unsupported(if word { 0xF7 } else { 0xF6 })),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORG: u16 = 0x1000;

    /// Loads `code` at 0:ORG and runs until the first exit.
    fn run(code: &[u8]) -> (Cpu, GuestMemory, VcpuExit) {
        let mem = GuestMemory::new(64 * 1024).unwrap();
        mem.write(u64::from(ORG), code).unwrap();
        let mut cpu = Cpu::new(&RealModeEntry::flat(ORG));
        for _ in 0..10_000 {
            if let Step::Exit(e) = cpu.step(&mem).unwrap() {
                return (cpu, mem, e);
            }
        }
        panic!("guest did not exit");
    }

    #[test]
    fn mov_add_and_flags() {
        // mov ax,0xFFFF ; add ax,1 ; hlt
        let (cpu, _, e) = run(&[0xB8, 0xFF, 0xFF, 0x05, 0x01, 0x00, 0xF4]);
        assert_eq!(e, VcpuExit::Halt);
        assert_eq!(cpu.registers().ax, 0);
        assert!(cpu.flag(FLAG_ZF) && cpu.flag(FLAG_CF) && !cpu.flag(FLAG_OF));
    }

    #[test]
    fn signed_overflow() {
        // mov al,0x7F ; add al,1 ; hlt
        let (cpu, _, _) = run(&[0xB0, 0x7F, 0x04, 0x01, 0xF4]);
        assert_eq!(cpu.registers().ax & 0xFF, 0x80);
        assert!(cpu.flag(FLAG_OF) && cpu.flag(FLAG_SF) && !cpu.flag(FLAG_CF));
    }

    #[test]
    fn loop_sums_one_to_ten() {
        // xor ax,ax ; mov cx,10 ; l: add ax,cx ; loop l ; hlt
        let (cpu, _, _) = run(&[0x31, 0xC0, 0xB9, 0x0A, 0x00, 0x01, 0xC8, 0xE2, 0xFC, 0xF4]);
        assert_eq!(cpu.registers().ax, 55);
        assert_eq!(cpu.registers().cx, 0);
    }

    #[test]
    fn call_ret_and_stack() {
        // call f ; hlt ; f: mov bx,0x1234 ; push bx ; pop dx ; ret
        let (cpu, _, e) = run(&[0xE8, 0x01, 0x00, 0xF4, 0xBB, 0x34, 0x12, 0x53, 0x5A, 0xC3]);
        assert_eq!(e, VcpuExit::Halt);
        let r = cpu.registers();
        assert_eq!((r.bx, r.dx, r.sp), (0x1234, 0x1234, ORG));
    }

    #[test]
    fn memory_operands_and_segments() {
        // mov ax,0x0200 ; mov ds,ax ; mov word [0x10],0xBEEF ; mov bx,0x10 ; mov cx,[bx] ; hlt
        let (cpu, mem, _) = run(&[
            0xB8, 0x00, 0x02, 0x8E, 0xD8, 0xC7, 0x06, 0x10, 0x00, 0xEF, 0xBE, 0xBB, 0x10, 0x00,
            0x8B, 0x0F, 0xF4,
        ]);
        assert_eq!(cpu.registers().cx, 0xBEEF);
        assert_eq!(mem.read_u16(0x2010).unwrap(), 0xBEEF);
    }

    #[test]
    fn out_and_in_exit_to_vmm() {
        // mov dx,0x3F8 ; mov al,'A' ; out dx,al ; in al,dx ; hlt
        let mem = GuestMemory::new(64 * 1024).unwrap();
        mem.write(
            u64::from(ORG),
            &[0xBA, 0xF8, 0x03, 0xB0, 0x41, 0xEE, 0xEC, 0xF4],
        )
        .unwrap();
        let mut cpu = Cpu::new(&RealModeEntry::flat(ORG));
        let mut exits = vec![];
        loop {
            if let Step::Exit(e) = cpu.step(&mem).unwrap() {
                if matches!(e, VcpuExit::IoIn { .. }) {
                    cpu.complete_io_in(0x5A);
                }
                let halt = e == VcpuExit::Halt;
                exits.push(e);
                if halt {
                    break;
                }
            }
        }
        assert_eq!(
            exits,
            vec![
                VcpuExit::IoOut {
                    port: 0x3F8,
                    size: 1,
                    value: 0x41
                },
                VcpuExit::IoIn {
                    port: 0x3F8,
                    size: 1
                },
                VcpuExit::Halt,
            ]
        );
        assert_eq!(cpu.registers().ax & 0xFF, 0x5A);
    }

    #[test]
    fn rep_movsb_copies() {
        // mov si,0x2000 ; mov di,0x3000 ; mov cx,4 ; cld ; rep movsb ; hlt
        let mem_code = [
            0xBE, 0x00, 0x20, 0xBF, 0x00, 0x30, 0xB9, 0x04, 0x00, 0xFC, 0xF3, 0xA4, 0xF4,
        ];
        let mem = GuestMemory::new(64 * 1024).unwrap();
        mem.write(u64::from(ORG), &mem_code).unwrap();
        mem.write(0x2000, b"ABCD").unwrap();
        let mut cpu = Cpu::new(&RealModeEntry::flat(ORG));
        while cpu.step(&mem).unwrap() == Step::Continue {}
        let mut out = [0u8; 4];
        mem.read(0x3000, &mut out).unwrap();
        assert_eq!(&out, b"ABCD");
        assert_eq!(cpu.registers().cx, 0);
    }

    #[test]
    fn div_and_mul() {
        // mov ax,1000 ; mov bl,7 ; div bl ; mov cx,ax ; mov ax,300 ; mov dx,0 ; mov bx,300 ; mul bx ; hlt
        let (cpu, _, _) = run(&[
            0xB8, 0xE8, 0x03, 0xB3, 0x07, 0xF6, 0xF3, 0x89, 0xC1, 0xB8, 0x2C, 0x01, 0xBA, 0x00,
            0x00, 0xBB, 0x2C, 0x01, 0xF7, 0xE3, 0xF4,
        ]);
        let r = cpu.registers();
        assert_eq!(r.cx, (6 << 8) | 142); // 1000 / 7 = 142 r 6
        assert_eq!((u32::from(r.dx) << 16) | u32::from(r.ax), 90_000);
    }

    #[test]
    fn shifts_and_conditional_jumps() {
        // mov ax,1 ; shl ax,4 ; cmp ax,16 ; jne bad ; mov bx,1 ; hlt ; bad: mov bx,2 ; hlt
        let (cpu, _, _) = run(&[
            0xB8, 0x01, 0x00, 0xC1, 0xE0, 0x04, 0x3D, 0x10, 0x00, 0x75, 0x04, 0xBB, 0x01, 0x00,
            0xF4, 0xBB, 0x02, 0x00, 0xF4,
        ]);
        assert_eq!(cpu.registers().bx, 1);
    }

    #[test]
    fn divide_by_zero_is_a_fault() {
        let mem = GuestMemory::new(64 * 1024).unwrap();
        // xor bl,bl ; div bl
        mem.write(u64::from(ORG), &[0x30, 0xDB, 0xF6, 0xF3])
            .unwrap();
        let mut cpu = Cpu::new(&RealModeEntry::flat(ORG));
        cpu.step(&mem).unwrap();
        assert!(matches!(cpu.step(&mem), Err(Error::GuestFault(_))));
    }

    #[test]
    fn unknown_opcode_is_reported_with_address() {
        let mem = GuestMemory::new(64 * 1024).unwrap();
        mem.write(u64::from(ORG), &[0x0F, 0x0B]).unwrap(); // UD2 (two-byte opcode, not yet supported)
        let mut cpu = Cpu::new(&RealModeEntry::flat(ORG));
        match cpu.step(&mem) {
            Err(Error::UnsupportedInstruction {
                cs: 0,
                ip,
                opcode: 0x0F,
            }) => assert_eq!(ip, ORG),
            other => panic!("unexpected {other:?}"),
        }
    }
}
