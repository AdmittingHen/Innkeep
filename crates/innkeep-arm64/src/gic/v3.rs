// SPDX-License-Identifier: GPL-2.0-or-later
//! The GICv3 faces of the interrupt controller, as on QEMU's `virt`
//! board with `gic-version=3` and one security state (GICD_CTLR.DS set):
//!
//! - the distributor (64 KiB): SPIs only, routed by affinity (IROUTER),
//!   plus message-based SPIs (GICD_SETSPI_NSR) for MSIs;
//! - a redistributor per CPU (two 64 KiB frames each): the SGIs and PPIs
//!   of that CPU, and its wake-up control;
//! - the CPU interface as ICC_* system registers.
//!
//! There's no ITS (LPIs) yet.

use super::*;
use crate::cpu::sysreg;

/// Bytes of redistributor space per CPU (RD_base and SGI_base frames).
pub const REDIST_STRIDE: u64 = 0x2_0000;
const SGI_FRAME: u64 = 0x1_0000;
/// GICD_SETSPI_NSR: writing an SPI's ID there makes it pending (MSIs).
pub const SETSPI: u64 = 0x040;
const CLRSPI: u64 = 0x048;
const IIDR: u32 = 0x0300_043B;
const PIDR2_V3: u32 = 0x3B;

// The CPU interface's system registers.
const ICC_PMR_EL1: u32 = sysreg(3, 0, 4, 6, 0);
const ICC_IAR0_EL1: u32 = sysreg(3, 0, 12, 8, 0);
const ICC_EOIR0_EL1: u32 = sysreg(3, 0, 12, 8, 1);
const ICC_HPPIR0_EL1: u32 = sysreg(3, 0, 12, 8, 2);
const ICC_BPR0_EL1: u32 = sysreg(3, 0, 12, 8, 3);
const ICC_DIR_EL1: u32 = sysreg(3, 0, 12, 11, 1);
const ICC_RPR_EL1: u32 = sysreg(3, 0, 12, 11, 3);
const ICC_SGI1R_EL1: u32 = sysreg(3, 0, 12, 11, 5);
const ICC_ASGI1R_EL1: u32 = sysreg(3, 0, 12, 11, 6);
const ICC_SGI0R_EL1: u32 = sysreg(3, 0, 12, 11, 7);
const ICC_IAR1_EL1: u32 = sysreg(3, 0, 12, 12, 0);
const ICC_EOIR1_EL1: u32 = sysreg(3, 0, 12, 12, 1);
const ICC_HPPIR1_EL1: u32 = sysreg(3, 0, 12, 12, 2);
const ICC_BPR1_EL1: u32 = sysreg(3, 0, 12, 12, 3);
const ICC_CTLR_EL1: u32 = sysreg(3, 0, 12, 12, 4);
const ICC_SRE_EL1: u32 = sysreg(3, 0, 12, 12, 5);
const ICC_IGRPEN0_EL1: u32 = sysreg(3, 0, 12, 12, 6);
const ICC_IGRPEN1_EL1: u32 = sysreg(3, 0, 12, 12, 7);

/// Whether `reg` is one of the active-priority registers (ICC_AP0Rn and
/// ICC_AP1Rn), which read as zero here.
fn is_apr(reg: u32) -> bool {
    (sysreg(3, 0, 12, 8, 4)..=sysreg(3, 0, 12, 8, 7)).contains(&reg)
        || (sysreg(3, 0, 12, 9, 0)..=sysreg(3, 0, 12, 9, 3)).contains(&reg)
}

/// For per-interrupt registers in the GICv2 distributor layout: the first
/// interrupt ID that register `offset` covers, if it's one of them.
fn first_id(offset: u64) -> Option<usize> {
    match offset {
        0x080..=0x3FC => Some(((offset & 0x7F) * 8) as usize),
        0x400..=0x7FC => Some((offset - 0x400) as usize),
        0xC00..=0xCFC => Some(((offset - 0xC00) * 4) as usize),
        _ => None,
    }
}

impl Gic {
    // ---- distributor ----

    pub(super) fn dist3_read(&self, offset: u64) -> u32 {
        let banked = first_id(offset).is_some_and(|id| id < 32);
        match offset {
            // EnableGrp0/1 as written; ARE and DS always set.
            0x0000 => self.lock().ctlr | (1 << 4) | (1 << 6),
            // ITLinesNumber, MBIS, and 10-bit interrupt IDs; with an ITS,
            // LPIs and 16-bit IDs.
            0x0004 => {
                let lpis = self.has_its();
                ((IRQS as u32 / 32) - 1)
                    | (1 << 16)
                    | (u32::from(lpis) << 17)
                    | (if lpis { 15 } else { 9 } << 19)
            }
            0x0008 => IIDR,
            0x000C | 0x0010 => 0,
            _ if banked => 0, // the redistributors have them
            // Every interrupt is group 1 (with one security state the
            // group only picks which enable bit applies).
            0x0080..=0x00FC => u32::MAX,
            0x0800..=0x0BFC | 0x0D00..=0x0DFC => 0, // ITARGETSR (ARE), IGRPMODR
            0x6100..=0x7FDC => {
                // IROUTER: the target CPU's affinity (low word).
                if offset & 4 != 0 {
                    return 0;
                }
                let spi = ((offset - 0x6000) / 8) as usize;
                let s = self.lock();
                match spi.checked_sub(32).and_then(|i| s.targets.get(i)) {
                    Some(&t) => t.trailing_zeros().min(7),
                    None => 0,
                }
            }
            0xFFE8 => PIDR2_V3,
            o if o < 0x1000 => self.dist_read_for(0, o),
            _ => 0,
        }
    }

    pub(super) fn dist3_write(&self, offset: u64, v: u32) {
        let banked = first_id(offset).is_some_and(|id| id < 32);
        match offset {
            0x0000 => {
                let mut s = self.lock();
                s.ctlr = v & 3;
                self.update(&s);
            }
            SETSPI => self.msi_any(v & 0x3FF),
            CLRSPI => {
                let id = (v & 0x3FF) as usize;
                if id >= 32 {
                    let mut s = self.lock();
                    if let Some(l) = s.spis.get_mut(id - 32) {
                        l.pending = false;
                    }
                    self.update(&s);
                }
            }
            _ if banked => {}
            0x0080..=0x00FC | 0x0800..=0x0BFC | 0x0D00..=0x0DFC | 0x0F00 => {}
            0x6100..=0x7FDC => {
                if offset & 4 != 0 {
                    return;
                }
                let spi = ((offset - 0x6000) / 8) as usize;
                let mut s = self.lock();
                let n = s.cpus.len();
                // Interrupt routing mode "any CPU" goes to CPU 0.
                let cpu = if v & (1 << 31) != 0 {
                    0
                } else {
                    ((v & 0xFF) as usize).min(n - 1)
                };
                if let Some(t) = spi.checked_sub(32).and_then(|i| s.targets.get_mut(i)) {
                    *t = 1 << cpu;
                }
                self.update(&s);
            }
            o if o < 0x1000 => self.dist_write_for(0, o, v),
            _ => {}
        }
    }

    /// A message-based SPI (GICD_SETSPI_NSR): any SPI may be raised.
    fn msi_any(&self, intid: u32) {
        let id = intid as usize;
        if (32..IRQS).contains(&id) {
            let mut s = self.lock();
            s.spis[id - 32].pending = true;
            self.update(&s);
        }
    }

    // ---- redistributors ----

    fn redist_read(&self, cpu: usize, offset: u64) -> u32 {
        let ncpu = self.lock().cpus.len();
        if offset >= SGI_FRAME {
            let o = offset - SGI_FRAME;
            return match o {
                0x0080 => u32::MAX, // group 1
                0x0100..=0x0104
                | 0x0180..=0x0184
                | 0x0200..=0x0204
                | 0x0280..=0x0284
                | 0x0300..=0x0304
                | 0x0380..=0x0384
                | 0x0400..=0x041C
                | 0x0C00..=0x0C04
                    if first_id(o).is_some_and(|id| id < 32) =>
                {
                    self.dist_read_for(cpu, o)
                }
                _ => 0,
            };
        }
        if self.has_its() {
            if let Some(v) = self.redist_lpi_read(cpu, offset) {
                return v;
            }
        }
        match offset {
            0x0004 => IIDR,
            // Processor number, Last for the final redistributor, and
            // physical LPIs with an ITS.
            0x0008 => {
                ((cpu as u32) << 8) | (u32::from(cpu + 1 == ncpu) << 4) | u32::from(self.has_its())
            }
            0x000C => cpu as u32, // affinity: Aff0
            0x0014 => {
                let asleep = u32::from(self.lock().cpus[cpu].asleep);
                (asleep << 1) | (asleep << 2)
            }
            0xFFE8 => PIDR2_V3,
            _ => 0,
        }
    }

    fn redist_write(&self, cpu: usize, offset: u64, v: u32) {
        if offset >= SGI_FRAME {
            let o = offset - SGI_FRAME;
            match o {
                0x0100..=0x0104
                | 0x0180..=0x0184
                | 0x0200..=0x0204
                | 0x0280..=0x0284
                | 0x0300..=0x0304
                | 0x0380..=0x0384
                | 0x0400..=0x041C
                | 0x0C00..=0x0C04
                    if first_id(o).is_some_and(|id| id < 32) =>
                {
                    self.dist_write_for(cpu, o, v)
                }
                _ => {}
            }
            return;
        }
        if self.has_its() && self.redist_lpi_write(cpu, offset, v) {
            return;
        }
        if offset == 0x0014 {
            self.lock().cpus[cpu].asleep = v & 2 != 0;
        }
    }

    // ---- CPU interface (system registers) ----

    /// SGIs from ICC_SGI1R_EL1 (and SGI0R, ASGI1R): affinity routing with
    /// CPUs at Aff0 = their number.
    fn send_sgi3(&self, from: usize, v: u64) {
        let id = ((v >> 24) & 0xF) as usize;
        let mut s = self.lock();
        let n = s.cpus.len();
        let upper = (v >> 16) & 0xFF | (v >> 32) & 0xFF | (v >> 48) & 0xFF;
        let targets: u64 = if v & (1 << 40) != 0 {
            ((1u64 << n) - 1) & !(1 << from)
        } else if upper == 0 {
            v & 0xFFFF
        } else {
            0
        };
        for (cpu, c) in s.cpus.iter_mut().enumerate() {
            if targets & (1 << cpu) != 0 {
                c.sgi_sources[id] |= 1 << from;
                c.banked[id].pending = true;
            }
        }
        self.update(&s);
    }

    /// Reads an ICC_* register, if `reg` is one.
    pub(super) fn icc_read(&self, cpu: usize, reg: u32) -> Option<u64> {
        Some(match reg {
            ICC_PMR_EL1 => u64::from(self.lock().cpus[cpu].pmr),
            ICC_IAR0_EL1 | ICC_IAR1_EL1 => u64::from(self.ack(cpu)),
            ICC_HPPIR0_EL1 | ICC_HPPIR1_EL1 => {
                let s = self.lock();
                u64::from(Self::best(&s, cpu).map_or(SPURIOUS, |b| b.0))
            }
            ICC_BPR0_EL1 | ICC_BPR1_EL1 => u64::from(self.lock().cpus[cpu].bpr),
            ICC_RPR_EL1 => {
                let s = self.lock();
                s.cpus[cpu].running.last().map_or(0xFF, |r| u64::from(r.1))
            }
            // EOImode, 5 priority bits, 16-bit IDs.
            ICC_CTLR_EL1 => (u64::from(self.lock().cpus[cpu].eoi_mode) << 1) | (4 << 8),
            ICC_SRE_EL1 => 0x7, // system registers on, IRQ/FIQ bypass off
            ICC_IGRPEN1_EL1 => u64::from(self.lock().cpus[cpu].ctlr & 1),
            ICC_IGRPEN0_EL1 => u64::from((self.lock().cpus[cpu].ctlr >> 1) & 1),
            r if is_apr(r) => 0,
            _ => return None,
        })
    }

    /// Writes an ICC_* register; false if `reg` isn't one.
    pub(super) fn icc_write(&self, cpu: usize, reg: u32, v: u64) -> bool {
        match reg {
            ICC_PMR_EL1 => {
                let mut s = self.lock();
                s.cpus[cpu].pmr = (v as u8) & 0xF8;
                self.update(&s);
            }
            ICC_EOIR0_EL1 | ICC_EOIR1_EL1 => {
                let split = self.lock().cpus[cpu].eoi_mode;
                self.eoi_parts(cpu, v as u32, true, !split);
            }
            ICC_DIR_EL1 => self.eoi_parts(cpu, v as u32, false, true),
            ICC_BPR0_EL1 | ICC_BPR1_EL1 => self.lock().cpus[cpu].bpr = (v & 7) as u32,
            ICC_CTLR_EL1 => self.lock().cpus[cpu].eoi_mode = v & 2 != 0,
            ICC_SRE_EL1 => {}
            ICC_IGRPEN1_EL1 | ICC_IGRPEN0_EL1 => {
                let bit = if reg == ICC_IGRPEN1_EL1 { 1 } else { 2 };
                let mut s = self.lock();
                if v & 1 != 0 {
                    s.cpus[cpu].ctlr |= bit;
                } else {
                    s.cpus[cpu].ctlr &= !bit;
                }
                self.update(&s);
            }
            ICC_SGI1R_EL1 | ICC_ASGI1R_EL1 | ICC_SGI0R_EL1 => self.send_sgi3(cpu, v),
            r if is_apr(r) => {}
            _ => return false,
        }
        true
    }
}

/// All the redistributors on the bus, one after another.
pub struct Redistributors(pub Arc<Gic>);

impl MmioDevice for Redistributors {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let cpu = (offset / REDIST_STRIDE) as usize;
        let off = offset % REDIST_STRIDE;
        if cpu >= self.0.lock().cpus.len() {
            data.fill(0);
            return;
        }
        let mut v = u64::from(self.0.redist_read(cpu, off & !3));
        if data.len() == 8 {
            v |= u64::from(self.0.redist_read(cpu, (off & !3) + 4)) << 32;
        }
        let b = v.to_le_bytes();
        let start = (off & 3) as usize;
        for (k, d) in data.iter_mut().enumerate() {
            *d = b.get(start + k).copied().unwrap_or(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        let cpu = (offset / REDIST_STRIDE) as usize;
        let off = offset % REDIST_STRIDE;
        if cpu >= self.0.lock().cpus.len() {
            return DeviceAction::Continue;
        }
        if data.len() < 4 {
            // Byte (priority) writes: read, merge, write.
            let base = off & !3;
            let shift = 8 * (off & 3);
            let mask = if data.len() == 1 { 0xFF } else { 0xFFFF };
            let mut b = [0u8; 4];
            b[..data.len()].copy_from_slice(data);
            let cur = self.0.redist_read(cpu, base);
            let v = (cur & !(mask << shift)) | (u32::from_le_bytes(b) << shift);
            self.0.redist_write(cpu, base, v);
        } else {
            for (k, chunk) in data.chunks(4).enumerate() {
                let mut b = [0u8; 4];
                b[..chunk.len()].copy_from_slice(chunk);
                self.0
                    .redist_write(cpu, (off & !3) + 4 * k as u64, u32::from_le_bytes(b));
            }
        }
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuIrq;

    #[test]
    fn gicv3_spi_ppi_and_sgi() {
        let g = Gic::with_version(2, 3);
        let mut rd = Redistributors(Arc::clone(&g));
        // Distributor on (Grp1), CPU 0 awake, its group 1 enabled.
        g.dist_write(0x0000, 0x12);
        rd.write(0x0014, &0u32.to_le_bytes());
        let mut w = [0u8; 4];
        rd.read(0x0014, &mut w);
        assert_eq!(u32::from_le_bytes(w), 0);
        assert!(g.icc_write(0, ICC_PMR_EL1, 0xF0));
        assert!(g.icc_write(0, ICC_IGRPEN1_EL1, 1));
        // SPI 40 routed to CPU 1, then to CPU 0; enabled.
        g.dist_write(0x6000 + 8 * 40, 1);
        assert_eq!(g.dist_read(0x6000 + 8 * 40), 1);
        g.dist_write(0x6000 + 8 * 40, 0);
        g.dist_write(0x104, 1 << (40 - 32));
        g.set_spi(40 - 32, true);
        assert!(g.irq_pending(0));
        assert_eq!(g.icc_read(0, ICC_IAR1_EL1), Some(40));
        g.set_spi(40 - 32, false);
        assert!(g.icc_write(0, ICC_EOIR1_EL1, 40));
        assert!(!g.irq_pending(0));
        // The virtual timer PPI, enabled through CPU 0's redistributor.
        rd.write(SGI_FRAME + 0x100, &(1u32 << PPI_VTIMER).to_le_bytes());
        g.timer(0, true, true);
        assert_eq!(g.icc_read(0, ICC_IAR1_EL1), Some(PPI_VTIMER as u64));
        g.timer(0, true, false);
        // Split EOI: drop the priority, then deactivate.
        assert!(g.icc_write(0, ICC_CTLR_EL1, 2));
        assert!(g.icc_write(0, ICC_EOIR1_EL1, PPI_VTIMER as u64));
        assert_eq!(g.icc_read(0, ICC_RPR_EL1), Some(0xFF));
        assert!(g.icc_write(0, ICC_DIR_EL1, PPI_VTIMER as u64));
        // An SGI from CPU 1 to CPU 0 (target list bit 0).
        rd.write(SGI_FRAME + 0x100, &(1u32 << 3).to_le_bytes());
        assert!(g.icc_write(1, ICC_SGI1R_EL1, (3 << 24) | 1));
        assert_eq!(g.icc_read(0, ICC_IAR1_EL1), Some(3));
        // A message-based SPI.
        g.dist_write(0x104, 1 << 18); // ID 50
        g.dist_write(SETSPI, 50);
        // Same priority as the running SGI: it waits for the EOI.
        assert_eq!(g.icc_read(0, ICC_HPPIR1_EL1), Some(u64::from(SPURIOUS)));
        assert!(g.icc_write(0, ICC_EOIR1_EL1, 3));
        assert_eq!(g.icc_read(0, ICC_IAR1_EL1), Some(50));
        // Redistributor 1 is the last.
        let mut t = [0u8; 8];
        rd.read(REDIST_STRIDE + 0x0008, &mut t);
        let typer = u64::from_le_bytes(t);
        assert_eq!(
            (typer >> 32, (typer >> 8) & 0xFFFF, (typer >> 4) & 1),
            (1, 1, 1)
        );
    }
}
