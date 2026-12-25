// SPDX-License-Identifier: GPL-2.0-or-later
//! A minimal PMUv3 (performance monitors) for each CPU: the control,
//! enable, overflow and filter registers, and a cycle counter that runs on
//! host time at 1 GHz while enabled. There are no event counters (PMCR.N is
//! 0, which the architecture allows). Every ARM64 chip has a PMUv3, and
//! Windows' boot manager times its waits with the cycle counter, so a
//! counter stuck at zero hangs it.

use std::time::Instant;

use crate::cpu::sysreg;

pub const PMCR_EL0: u32 = sysreg(3, 3, 9, 12, 0);
pub const PMCNTENSET_EL0: u32 = sysreg(3, 3, 9, 12, 1);
pub const PMCNTENCLR_EL0: u32 = sysreg(3, 3, 9, 12, 2);
pub const PMOVSCLR_EL0: u32 = sysreg(3, 3, 9, 12, 3);
pub const PMSWINC_EL0: u32 = sysreg(3, 3, 9, 12, 4);
pub const PMSELR_EL0: u32 = sysreg(3, 3, 9, 12, 5);
pub const PMCEID0_EL0: u32 = sysreg(3, 3, 9, 12, 6);
pub const PMCEID1_EL0: u32 = sysreg(3, 3, 9, 12, 7);
pub const PMCCNTR_EL0: u32 = sysreg(3, 3, 9, 13, 0);
pub const PMXEVTYPER_EL0: u32 = sysreg(3, 3, 9, 13, 1);
pub const PMXEVCNTR_EL0: u32 = sysreg(3, 3, 9, 13, 2);
pub const PMUSERENR_EL0: u32 = sysreg(3, 3, 9, 14, 0);
pub const PMOVSSET_EL0: u32 = sysreg(3, 3, 9, 14, 3);
pub const PMINTENSET_EL1: u32 = sysreg(3, 0, 9, 14, 1);
pub const PMINTENCLR_EL1: u32 = sysreg(3, 0, 9, 14, 2);
pub const PMMIR_EL1: u32 = sysreg(3, 0, 9, 14, 6);
pub const PMCCFILTR_EL0: u32 = sysreg(3, 3, 14, 15, 7);

/// The cycle counter's bit in the enable, overflow and interrupt
/// registers.
const C: u32 = 1 << 31;
/// PMCR bits a guest can set: E, D, X, DP, LC, LP.
const PMCR_RW: u32 = 0b1111_1001;

#[derive(Default)]
pub struct Pmu {
    pub(crate) pmcr: u32,
    pub(crate) cnten: u32,
    ovs: u32,
    inten: u32,
    ccfiltr: u64,
    userenr: u32,
    selr: u32,
    /// The cycle counter: its value at `since`, counting while running.
    ccnt: u64,
    since: Option<Instant>,
}

impl Pmu {
    /// Whether EL0 may access `reg`, per PMUSERENR_EL0: EN opens
    /// everything, CR lets it read the cycle counter, ER read the event
    /// counters, SW write the software increment.
    pub fn el0_allowed(&self, reg: u32, write: bool) -> bool {
        let en = self.userenr & 1 != 0;
        match reg {
            PMUSERENR_EL0 => !write || en,
            PMCCNTR_EL0 => en || (!write && self.userenr & 4 != 0),
            PMXEVCNTR_EL0 | PMSELR_EL0 => en || (!write && self.userenr & 8 != 0),
            PMSWINC_EL0 => en || (write && self.userenr & 2 != 0),
            PMCR_EL0 | PMCNTENSET_EL0 | PMCNTENCLR_EL0 | PMOVSCLR_EL0 | PMOVSSET_EL0
            | PMCEID0_EL0 | PMCEID1_EL0 | PMXEVTYPER_EL0 | PMCCFILTR_EL0 => en,
            _ => false,
        }
    }

    fn running(&self) -> bool {
        self.pmcr & 1 != 0 && self.cnten & C != 0
    }

    fn ccnt_now(&self) -> u64 {
        match self.since {
            Some(t) => {
                let ns = t.elapsed().as_nanos() as u64;
                // PMCR.D: count every 64th cycle.
                let ticks = if self.pmcr & 8 != 0 { ns / 64 } else { ns };
                self.ccnt.wrapping_add(ticks)
            }
            None => self.ccnt,
        }
    }

    /// Call around anything that may start or stop the counter.
    fn settle<F: FnOnce(&mut Self)>(&mut self, f: F) {
        self.ccnt = self.ccnt_now();
        f(self);
        self.since = self.running().then(Instant::now);
    }

    /// Reads a PMU register, if `reg` is one.
    pub fn read(&self, reg: u32) -> Option<u64> {
        Some(match reg {
            // IMP 0x41 (Arm), N = 0 event counters.
            PMCR_EL0 => u64::from(self.pmcr & PMCR_RW) | 0x41 << 24,
            PMCNTENSET_EL0 | PMCNTENCLR_EL0 => u64::from(self.cnten),
            PMOVSSET_EL0 | PMOVSCLR_EL0 => u64::from(self.ovs),
            PMINTENSET_EL1 | PMINTENCLR_EL1 => u64::from(self.inten),
            PMSELR_EL0 => u64::from(self.selr),
            // Common events implemented: CPU_CYCLES (0x11) only.
            PMCEID0_EL0 => 1 << 0x11,
            PMCEID1_EL0 | PMMIR_EL1 => 0,
            PMCCNTR_EL0 => {
                let v = self.ccnt_now();
                if self.pmcr & 0x40 != 0 {
                    v
                } else {
                    v & 0xFFFF_FFFF
                }
            }
            // With PMSELR at 31 these reach the cycle counter's filter.
            PMXEVTYPER_EL0 if self.selr & 0x1F == 31 => self.ccfiltr,
            PMXEVTYPER_EL0 | PMXEVCNTR_EL0 => 0,
            PMUSERENR_EL0 => u64::from(self.userenr),
            PMCCFILTR_EL0 => self.ccfiltr,
            // Event counters and their types (there are none).
            r if is_evcntr(r) => 0,
            _ => return None,
        })
    }

    /// Writes a PMU register; false if `reg` isn't one.
    pub fn write(&mut self, reg: u32, v: u64) -> bool {
        let v32 = v as u32;
        match reg {
            PMCR_EL0 => self.settle(|p| {
                p.pmcr = v32 & PMCR_RW;
                if v32 & 4 != 0 {
                    p.ccnt = 0; // C: reset the cycle counter
                }
            }),
            PMCNTENSET_EL0 => self.settle(|p| p.cnten |= v32 & C),
            PMCNTENCLR_EL0 => self.settle(|p| p.cnten &= !v32),
            PMOVSSET_EL0 => self.ovs |= v32 & C,
            PMOVSCLR_EL0 => self.ovs &= !v32,
            PMINTENSET_EL1 => self.inten |= v32 & C,
            PMINTENCLR_EL1 => self.inten &= !v32,
            PMSELR_EL0 => self.selr = v32 & 0x1F,
            PMCCNTR_EL0 => self.settle(|p| p.ccnt = v),
            PMXEVTYPER_EL0 if self.selr & 0x1F == 31 => self.ccfiltr = v & 0xFC00_0000,
            PMXEVTYPER_EL0 | PMXEVCNTR_EL0 | PMSWINC_EL0 => {}
            PMUSERENR_EL0 => self.userenr = v32 & 0xF,
            PMCCFILTR_EL0 => self.ccfiltr = v & 0xFC00_0000,
            r if is_evcntr(r) => {}
            _ => return false,
        }
        true
    }
}

/// PMEVCNTRn_EL0 and PMEVTYPERn_EL0 (op0 3, op1 3, CRn 14, CRm 8-15),
/// except PMCCFILTR_EL0.
fn is_evcntr(reg: u32) -> bool {
    (sysreg(3, 3, 14, 8, 0)..=sysreg(3, 3, 14, 15, 6)).contains(&reg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el0_access_follows_pmuserenr() {
        let mut p = Pmu::default();
        assert!(!p.el0_allowed(PMCCNTR_EL0, false));
        assert!(p.el0_allowed(PMUSERENR_EL0, false));
        p.write(PMUSERENR_EL0, 4); // CR: read the cycle counter
        assert!(p.el0_allowed(PMCCNTR_EL0, false));
        assert!(!p.el0_allowed(PMCCNTR_EL0, true));
        assert!(!p.el0_allowed(PMCR_EL0, false));
        p.write(PMUSERENR_EL0, 1); // EN: everything
        assert!(p.el0_allowed(PMCR_EL0, true));
        assert!(!p.el0_allowed(PMINTENSET_EL1, false));
    }

    #[test]
    fn cycle_counter_runs_only_when_enabled() {
        let mut p = Pmu::default();
        assert_eq!(p.read(PMCCNTR_EL0), Some(0));
        p.write(PMCNTENSET_EL0, u64::from(C));
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_eq!(p.read(PMCCNTR_EL0), Some(0)); // PMCR.E still off
        p.write(PMCR_EL0, 1 | 4 | 0x40); // E, reset, 64-bit
        std::thread::sleep(std::time::Duration::from_millis(2));
        let a = p.read(PMCCNTR_EL0).unwrap();
        assert!(a >= 1_000_000, "{a}");
        p.write(PMCNTENCLR_EL0, u64::from(C));
        let b = p.read(PMCCNTR_EL0).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_eq!(p.read(PMCCNTR_EL0), Some(b));
        p.write(PMCCNTR_EL0, 5);
        assert_eq!(p.read(PMCCNTR_EL0), Some(5));
        assert_eq!(p.read(PMCR_EL0).unwrap() >> 11 & 0x1F, 0); // N = 0
        assert_eq!(p.read(sysreg(3, 3, 14, 8, 0)), Some(0));
    }
}
