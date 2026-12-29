// SPDX-License-Identifier: GPL-2.0-or-later
//! The GICv3 ITS (interrupt translation service): turns a device's MSI (a
//! write of an event number to GITS_TRANSLATER, tagged with the device's
//! PCI requester ID) into an LPI on the CPU the guest chose. The guest
//! sets the translations up with commands in a queue in its memory.
//!
//! Device, interrupt-translation and collection tables live here rather
//! than in the memory the guest gives the GITS_BASER registers (the
//! layout is implementation defined, and the guest never reads it). LPI
//! enables and priorities do come from the guest's configuration table
//! (GICR_PROPBASER), read when deciding what to deliver.

use std::collections::HashMap;

use super::*;
use innkeep_core::memory::GuestMemory;

/// The first LPI's interrupt ID.
pub const FIRST_LPI: u32 = 8192;
/// Control frame and translation frame.
pub const ITS_SIZE: u64 = 0x2_0000;
pub const TRANSLATER: u64 = 0x1_0040;

#[derive(Default)]
pub(super) struct Its {
    memory: Option<Arc<GuestMemory>>,
    ctlr: u32,
    cbaser: u64,
    cwriter: u64,
    creadr: u64,
    baser: [u64; 8],
    /// Device ID -> event ID -> (LPI, collection).
    devices: HashMap<u32, HashMap<u32, (u32, u16)>>,
    /// Collection -> target CPU.
    collections: HashMap<u16, usize>,
}

// GITS_BASER0 holds the device table, BASER1 the collections; entries of
// 8 bytes, 4 KiB pages.
const BASER_DEVICES: u64 = 1 << 56 | 7 << 48;
const BASER_COLLECTIONS: u64 = 4 << 56 | 7 << 48;
const BASER_RO: u64 = 7 << 56 | 0x1F << 48;

impl Gic {
    /// Turns the ITS on (GICv3 only), with guest memory for its command
    /// queue and the LPI configuration tables.
    pub fn add_its(&self, memory: Arc<GuestMemory>) {
        self.lock().memory = Some(Arc::clone(&memory));
        let mut its = Its {
            memory: Some(memory),
            ..Default::default()
        };
        its.baser[0] = BASER_DEVICES;
        its.baser[1] = BASER_COLLECTIONS;
        *self.its.lock().expect("its lock") = Some(its);
    }

    pub fn has_its(&self) -> bool {
        self.its.lock().expect("its lock").is_some()
    }

    /// Forgets the ITS's translations (machine reset).
    pub(super) fn reset_its(&self) {
        let mut g = self.its.lock().expect("its lock");
        if let Some(its) = g.as_mut() {
            let memory = its.memory.take();
            *its = Its {
                memory,
                ..Default::default()
            };
            its.baser[0] = BASER_DEVICES;
            its.baser[1] = BASER_COLLECTIONS;
        }
    }

    /// An MSI from requester `device` with event `event`.
    pub fn its_translate(&self, device: u32, event: u32) {
        if let Some(f) = self.forwarded() {
            f.its_msi(device, event);
            return;
        }
        let target = {
            let g = self.its.lock().expect("its lock");
            let Some(its) = g.as_ref() else { return };
            if its.ctlr & 1 == 0 {
                return;
            }
            its.devices
                .get(&device)
                .and_then(|itt| itt.get(&event))
                .and_then(|&(lpi, icid)| its.collections.get(&icid).map(|&cpu| (lpi, cpu)))
        };
        if let Some((lpi, cpu)) = target {
            self.raise_lpi(cpu, lpi);
        }
    }

    fn raise_lpi(&self, cpu: usize, lpi: u32) {
        let mut s = self.lock();
        if let Some(c) = s.cpus.get_mut(cpu) {
            c.lpis.insert(lpi);
        }
        self.update(&s);
    }

    /// Runs the commands between CREADR and CWRITER.
    fn its_commands(&self) {
        let mut g = self.its.lock().expect("its lock");
        let Some(its) = g.as_mut() else { return };
        let Some(mem) = its.memory.clone() else {
            return;
        };
        if its.cbaser >> 63 == 0 {
            return;
        }
        let base = its.cbaser & 0x000F_FFFF_FFFF_F000;
        let size = ((its.cbaser & 0xFF) + 1) * 4096;
        let mut moves: Vec<(usize, Option<usize>, u32)> = Vec::new(); // (from, to, lpi)
        let mut raise: Vec<(usize, u32)> = Vec::new();
        let mut sync = false;
        while its.creadr != its.cwriter {
            let mut c = [0u8; 32];
            if mem.read(base + its.creadr, &mut c).is_err() {
                break;
            }
            its.creadr = (its.creadr + 32) % size;
            let dw = |i: usize| u64::from_le_bytes(c[i * 8..i * 8 + 8].try_into().expect("8"));
            let (d0, d1, d2, d3) = (dw(0), dw(1), dw(2), dw(3));
            let device = (d0 >> 32) as u32;
            let event = d1 as u32;
            let icid = d2 as u16;
            let target = ((d2 >> 16) & 0xFFFF_FFFF) as usize; // RDbase: processor number
            match d0 & 0xFF {
                0x08 => {
                    // MAPD: a device and its interrupt translation table.
                    if d2 >> 63 != 0 {
                        its.devices.entry(device).or_default();
                    } else if let Some(itt) = its.devices.remove(&device) {
                        for (_, (lpi, icid)) in itt {
                            if let Some(&cpu) = its.collections.get(&icid) {
                                moves.push((cpu, None, lpi));
                            }
                        }
                    }
                }
                0x09 => {
                    // MAPC: a collection and its CPU.
                    if d2 >> 63 != 0 {
                        its.collections.insert(icid, target);
                    } else {
                        its.collections.remove(&icid);
                    }
                }
                0x0A | 0x0B => {
                    // MAPTI / MAPI (the event number is the LPI's).
                    let lpi = if d0 & 0xFF == 0x0A {
                        (d1 >> 32) as u32
                    } else {
                        event
                    };
                    if let Some(itt) = its.devices.get_mut(&device) {
                        if lpi >= FIRST_LPI {
                            itt.insert(event, (lpi, icid));
                        }
                    }
                }
                0x01 => {
                    // MOVI: the event to another collection.
                    if let Some(e) = its.devices.get_mut(&device).and_then(|t| t.get_mut(&event)) {
                        let from = its.collections.get(&e.1).copied();
                        e.1 = icid;
                        let to = its.collections.get(&icid).copied();
                        if let Some(from) = from {
                            moves.push((from, to, e.0));
                        }
                    }
                }
                0x0F | 0x03 | 0x04 => {
                    // DISCARD, INT, CLEAR.
                    let found = its
                        .devices
                        .get(&device)
                        .and_then(|t| t.get(&event))
                        .copied();
                    if let Some((lpi, icid)) = found {
                        let cpu = its.collections.get(&icid).copied();
                        match d0 & 0xFF {
                            0x03 => {
                                if let Some(cpu) = cpu {
                                    raise.push((cpu, lpi));
                                }
                            }
                            op => {
                                if let Some(cpu) = cpu {
                                    moves.push((cpu, None, lpi));
                                }
                                if op == 0x0F {
                                    if let Some(t) = its.devices.get_mut(&device) {
                                        t.remove(&event);
                                    }
                                }
                            }
                        }
                    }
                }
                0x0E => {
                    // MOVALL: every LPI pending on one CPU to another.
                    let to = ((d3 >> 16) & 0xFFFF_FFFF) as usize;
                    let mut s = self.lock();
                    if target < s.cpus.len() && to < s.cpus.len() && target != to {
                        let pending = std::mem::take(&mut s.cpus[target].lpis);
                        s.cpus[to].lpis.extend(pending);
                    }
                    sync = true;
                }
                // SYNC, INV, INVALL, VSYNC: we keep nothing to flush, but
                // the configuration may have changed.
                _ => sync = true,
            }
        }
        drop(g);
        let mut s = self.lock();
        for (from, to, lpi) in moves {
            if s.cpus.get_mut(from).is_some_and(|c| c.lpis.remove(&lpi)) {
                if let Some(c) = to.and_then(|t| s.cpus.get_mut(t)) {
                    c.lpis.insert(lpi);
                }
            }
        }
        for (cpu, lpi) in raise {
            if let Some(c) = s.cpus.get_mut(cpu) {
                c.lpis.insert(lpi);
            }
        }
        let _ = sync;
        self.update(&s);
    }

    fn its_read(&self, offset: u64) -> u64 {
        let g = self.its.lock().expect("its lock");
        let Some(its) = g.as_ref() else { return 0 };
        let n = self.lock().cpus.len() as u64;
        match offset {
            0x0000 => u64::from(its.ctlr) | 1 << 31, // always quiescent
            0x0004 => 0x0300_043B,
            // Physical LPIs; 8-byte ITT entries; 16-bit event and device
            // IDs; targets are processor numbers; all collections held
            // here (HCC).
            0x0008 => 1 | 7 << 4 | 15 << 8 | 15 << 13 | (n.min(255)) << 24,
            0x0080 => its.cbaser,
            0x0088 => its.cwriter,
            0x0090 => its.creadr,
            0x0100..=0x0138 => its.baser[((offset - 0x100) / 8) as usize],
            0xFFE8 => 0x3B,
            _ => 0,
        }
    }

    fn its_write(&self, offset: u64, v: u64) {
        let mut run = false;
        {
            let mut g = self.its.lock().expect("its lock");
            let Some(its) = g.as_mut() else { return };
            match offset {
                0x0000 => {
                    its.ctlr = (v & 1) as u32;
                }
                0x0080 => {
                    its.cbaser = v & !(0x7 << 8); // no shareability games
                    its.creadr = 0;
                }
                0x0088 => {
                    its.cwriter = v & 0xF_FFE0;
                    run = true;
                }
                0x0100..=0x0138 => {
                    let i = ((offset - 0x100) / 8) as usize;
                    let ro = its.baser[i] & BASER_RO;
                    // No indirect tables; type and entry size fixed.
                    its.baser[i] = if ro == 0 {
                        0
                    } else {
                        (v & !BASER_RO & !(1 << 62)) | ro
                    };
                }
                _ => {}
            }
        }
        if run {
            self.its_commands();
        }
    }

    // ---- redistributor LPI registers ----

    pub(super) fn redist_lpi_read(&self, cpu: usize, offset: u64) -> Option<u32> {
        let s = self.lock();
        let c = &s.cpus[cpu];
        Some(match offset {
            0x0000 => u32::from(c.lpis_enabled),
            0x0070 => c.propbaser as u32,
            0x0074 => (c.propbaser >> 32) as u32,
            0x0078 => c.pendbaser as u32,
            0x007C => (c.pendbaser >> 32) as u32,
            _ => return None,
        })
    }

    pub(super) fn redist_lpi_write(&self, cpu: usize, offset: u64, v: u32) -> bool {
        let mut s = self.lock();
        let c = &mut s.cpus[cpu];
        let lo = |r: &mut u64| *r = (*r & !0xFFFF_FFFF) | u64::from(v);
        let hi = |r: &mut u64| *r = (*r & 0xFFFF_FFFF) | u64::from(v) << 32;
        match offset {
            0x0000 => c.lpis_enabled = v & 1 != 0,
            0x0070 => lo(&mut c.propbaser),
            0x0074 => hi(&mut c.propbaser),
            0x0078 => lo(&mut c.pendbaser),
            0x007C => hi(&mut c.pendbaser),
            _ => return false,
        }
        self.update(&s);
        true
    }
}

/// The ITS on the bus.
pub struct ItsDevice(pub Arc<Gic>);

impl MmioDevice for ItsDevice {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let v = self.0.its_read(offset & !7);
        let b = v.to_le_bytes();
        let start = (offset & 7) as usize;
        for (k, d) in data.iter_mut().enumerate() {
            *d = b.get(start + k).copied().unwrap_or(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        let mut b = [0u8; 8];
        let n = data.len().min(8);
        b[..n].copy_from_slice(&data[..n]);
        let v = u64::from_le_bytes(b);
        if offset == TRANSLATER {
            // Reached only by a CPU writing it directly: no device ID.
            return DeviceAction::Continue;
        }
        let base = offset & !7;
        if n == 4 && offset & 4 != 0 {
            // The upper half of a 64-bit register.
            let cur = self.0.its_read(base);
            self.0.its_write(base, (cur & 0xFFFF_FFFF) | (v << 32));
        } else if n == 4 {
            let cur = self.0.its_read(base);
            self.0
                .its_write(base, (cur & !0xFFFF_FFFF) | (v & 0xFFFF_FFFF));
        } else {
            self.0.its_write(base, v);
        }
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuIrq;

    #[test]
    fn its_maps_and_delivers_an_lpi() {
        let mem = Arc::new(GuestMemory::new_at(0x4000_0000, 1 << 20).unwrap());
        let g = Gic::with_version(2, 3);
        g.add_its(Arc::clone(&mem));
        let mut its = ItsDevice(Arc::clone(&g));
        // LPIs on CPU 1: configuration table at 0x4001_0000, LPI 8200
        // enabled at priority 0xA0.
        assert!(g.redist_lpi_write(1, 0x0070, 0x4001_0000 | 13));
        mem.write_u8(0x4001_0000 + 8, 0xA1).unwrap();
        assert!(g.redist_lpi_write(1, 0x0000, 1));
        g.dist_write(0x0000, 2);
        g.lock().cpus[1].ctlr = 1;
        g.lock().cpus[1].pmr = 0xF0;
        // Command queue at 0x4002_0000, one page; ITS on.
        its.write(0x0080, &(1u64 << 63 | 0x4002_0000).to_le_bytes());
        its.write(0x0000, &1u32.to_le_bytes());
        let cmd = |i: u64, d: [u64; 4]| {
            let mut b = Vec::new();
            for x in d {
                b.extend_from_slice(&x.to_le_bytes());
            }
            mem.write(0x4002_0000 + i * 32, &b).unwrap();
        };
        let dev = 0x18u64; // 00:03.0
        cmd(0, [0x08 | dev << 32, 4, 1 << 63 | 0x4003_0000, 0]); // MAPD
        cmd(1, [0x09, 0, 1 << 63 | 1 << 16 | 5, 0]); // MAPC 5 -> CPU 1
        cmd(2, [0x0A | dev << 32, 2 | 8200 << 32, 5, 0]); // MAPTI event 2 -> LPI 8200
        cmd(3, [0x05, 0, 1 << 16, 0]); // SYNC
        its.write(0x0088, &(4u64 * 32).to_le_bytes());
        let mut r = [0u8; 8];
        its.read(0x0090, &mut r);
        assert_eq!(u64::from_le_bytes(r), 4 * 32);
        assert!(!g.irq_pending(1));
        g.its_translate(0x18, 2);
        assert!(g.irq_pending(1));
        assert!(!g.irq_pending(0));
        assert_eq!(
            g.sysreg_read(1, crate::cpu::sysreg(3, 0, 12, 12, 0)),
            Some(8200)
        );
        assert!(!g.irq_pending(1));
        // Disabled in the configuration table: not delivered.
        mem.write_u8(0x4001_0000 + 8, 0xA0).unwrap();
        g.its_translate(0x18, 2);
        assert!(!g.irq_pending(1));
        // Unknown events do nothing.
        g.its_translate(0x18, 3);
        g.its_translate(0x20, 2);
    }
}
