// SPDX-License-Identifier: GPL-2.0-or-later
//! Stage 1 address translation (VMSAv8-64, 4 KiB granule), with a small
//! TLB. EL1&0 regime: TTBR0 for the low half, TTBR1 for the high half,
//! top-byte-ignore, ASIDs, the access flag and the AP/XN permissions.

use crate::cpu::Cpu;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Fetch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind {
    AddressSize,
    Translation,
    AccessFlag,
    Permission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault {
    pub kind: FaultKind,
    pub level: u32,
}

impl Fault {
    /// The fault status code for ESR (DFSC/IFSC).
    pub fn status(&self) -> u32 {
        let base = match self.kind {
            FaultKind::AddressSize => 0x00,
            FaultKind::Translation => 0x04,
            FaultKind::AccessFlag => 0x08,
            FaultKind::Permission => 0x0C,
        };
        base | (self.level & 3)
    }

    fn new(kind: FaultKind, level: u32) -> Self {
        Self { kind, level }
    }
}

const R1: u8 = 1;
const W1: u8 = 2;
const X1: u8 = 4;
const R0: u8 = 8;
const W0: u8 = 16;
const X0: u8 = 32;

#[derive(Clone, Copy, Default)]
struct Entry {
    valid: bool,
    /// Virtual page number (tag stripped, both halves distinct).
    vpn: u64,
    pa_page: u64,
    asid: u16,
    global: bool,
    perms: u8,
    level: u8,
}

const TLB_SIZE: usize = 2048;

pub struct Tlb {
    entries: Box<[Entry]>,
}

impl Default for Tlb {
    fn default() -> Self {
        Self::new()
    }
}

impl Tlb {
    pub fn new() -> Self {
        Self {
            entries: vec![Entry::default(); TLB_SIZE].into_boxed_slice(),
        }
    }

    pub fn flush(&mut self) {
        for e in self.entries.iter_mut() {
            e.valid = false;
        }
    }

    fn index(vpn: u64) -> usize {
        ((vpn ^ (vpn >> 11) ^ (vpn >> 29)) as usize) & (TLB_SIZE - 1)
    }
}

fn allowed(perms: u8, access: Access, el0: bool) -> bool {
    let need = match (access, el0) {
        (Access::Read, false) => R1,
        (Access::Write, false) => W1,
        (Access::Fetch, false) => X1,
        (Access::Read, true) => R0,
        (Access::Write, true) => W0,
        (Access::Fetch, true) => X0,
    };
    perms & need != 0
}

/// Physical address bits we offer (ID_AA64MMFR0.PARange = 36 bits).
const PA_BITS: u32 = 36;

/// Translates `va` for `access` at EL0 (`el0`) or EL1.
pub fn translate(cpu: &mut Cpu, va: u64, access: Access, el0: bool) -> Result<u64, Fault> {
    if cpu.sctlr & 1 == 0 {
        // MMU off: flat.
        if va >> PA_BITS != 0 {
            return Err(Fault::new(FaultKind::AddressSize, 0));
        }
        return Ok(va);
    }
    let tcr = cpu.tcr;
    let upper = (va >> 55) & 1 == 1;
    let tbi = if upper {
        (tcr >> 38) & 1
    } else {
        (tcr >> 37) & 1
    } == 1;
    // With top-byte-ignore the tag is replaced by copies of bit 55.
    let va = if tbi {
        if upper {
            va | (0xFF << 56)
        } else {
            va & !(0xFF << 56)
        }
    } else {
        va
    };
    let vpn = va >> 12;
    let asid_bits16 = (tcr >> 36) & 1 == 1;
    let asid_src = if (tcr >> 22) & 1 == 1 {
        cpu.ttbr1
    } else {
        cpu.ttbr0
    };
    let asid = ((asid_src >> 48) & if asid_bits16 { 0xFFFF } else { 0xFF }) as u16;

    let idx = Tlb::index(vpn);
    let e = cpu.tlb.entries[idx];
    if e.valid && e.vpn == vpn && (e.global || e.asid == asid) {
        if allowed(e.perms, access, el0) {
            return Ok(e.pa_page | (va & 0xFFF));
        }
        return Err(Fault::new(FaultKind::Permission, u32::from(e.level)));
    }

    let (tsz, epd, tg, ttbr) = if upper {
        (
            (tcr >> 16) & 0x3F,
            (tcr >> 23) & 1,
            (tcr >> 30) & 3,
            cpu.ttbr1,
        )
    } else {
        (tcr & 0x3F, (tcr >> 7) & 1, (tcr >> 14) & 3, cpu.ttbr0)
    };
    // 4 KiB granule only: TG0 = 00, TG1 = 10.
    let granule_ok = if upper { tg == 2 } else { tg == 0 };
    let tsz = tsz.clamp(16, 39) as u32;
    let inputsize = 64 - tsz;
    let top = va >> inputsize;
    let in_range = if upper {
        top == u64::MAX >> inputsize
    } else {
        top == 0
    };
    if epd == 1 || !granule_ok || !in_range {
        return Err(Fault::new(FaultKind::Translation, 0));
    }
    let mut level = 4 - (inputsize - 12).div_ceil(9);
    // The first table holds only as many entries as the input size needs
    // (a 47-bit space starts with a 256-entry, 2 KiB level-0 table), and
    // TTBR's base only has to be aligned to that table's size.
    let first_bits = (inputsize - (12 + 9 * (3 - level))).min(9);
    let mut table = ttbr & 0x0000_FFFF_FFFF_FFFE & !((8u64 << first_bits) - 1).max(0x3F);
    let (mut ap_table, mut uxn_table, mut pxn_table) = (0u64, false, false);
    loop {
        let shift = 12 + 9 * (3 - level);
        let index_bits = (inputsize - shift).min(9);
        let index = (va >> shift) & ((1 << index_bits) - 1);
        let desc = cpu.bus.read(table + index * 8, 8);
        if desc & 1 == 0 {
            return Err(Fault::new(FaultKind::Translation, level));
        }
        let is_table = desc & 2 != 0;
        if level < 3 && is_table {
            ap_table |= (desc >> 61) & 3;
            uxn_table |= (desc >> 60) & 1 == 1;
            pxn_table |= (desc >> 59) & 1 == 1;
            table = desc & 0x0000_FFFF_FFFF_F000;
            level += 1;
            continue;
        }
        if (level == 3 && !is_table) || level == 0 {
            return Err(Fault::new(FaultKind::Translation, level));
        }
        let out = desc & 0x0000_FFFF_FFFF_F000 & !((1u64 << shift) - 1);
        let pa = out | (va & ((1u64 << shift) - 1));
        if pa >> PA_BITS != 0 {
            return Err(Fault::new(FaultKind::AddressSize, level));
        }
        if desc & (1 << 10) == 0 {
            return Err(Fault::new(FaultKind::AccessFlag, level));
        }
        let mut ap2 = (desc >> 7) & 1 == 1;
        let mut ap1 = (desc >> 6) & 1 == 1;
        if ap_table & 1 != 0 {
            ap1 = false;
        }
        if ap_table & 2 != 0 {
            ap2 = true;
        }
        let pxn = (desc >> 53) & 1 == 1 || pxn_table;
        let uxn = (desc >> 54) & 1 == 1 || uxn_table;
        let w0 = ap1 && !ap2;
        let mut perms = R1;
        if !ap2 {
            perms |= W1;
        }
        if ap1 {
            perms |= R0;
        }
        if w0 {
            perms |= W0;
        }
        if !uxn {
            perms |= X0;
        }
        // EL1 never executes memory EL0 can write.
        if !pxn && !w0 {
            perms |= X1;
        }
        cpu.tlb.entries[idx] = Entry {
            valid: true,
            vpn,
            pa_page: pa & !0xFFF,
            asid,
            global: (desc >> 11) & 1 == 0,
            perms,
            level: level as u8,
        };
        if !allowed(perms, access, el0) {
            return Err(Fault::new(FaultKind::Permission, level));
        }
        return Ok(pa);
    }
}
