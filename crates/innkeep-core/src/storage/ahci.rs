// SPDX-License-Identifier: GPL-2.0-or-later
//! An AHCI SATA controller (Intel ICH9, PCI 8086:2922) with up to six ports,
//! each holding a hard disk or a CD/DVD drive. Firmware, Linux (`ahci`) and
//! Windows (`storahci`) all drive it without extra drivers, so installer
//! ISOs boot from it and Windows can install onto its disks.
//!
//! Commands run to completion when the guest issues them (writing PxCI), on
//! the vCPU that wrote. No native command queuing, port multipliers or
//! power management. Interrupts are INTx.

use std::sync::Arc;

use super::ata::{self, AtaDisk, SECTOR};
use super::atapi::CdRom;
use crate::backend::IrqLine;
use crate::bus::DeviceAction;
use crate::memory::GuestMemory;
use crate::pci::{BarKind, ConfigSpace, PciDevice};

pub const MAX_PORTS: usize = 6;
const ABAR_SIZE: u64 = 0x1000;
const ABAR_INDEX: usize = 5;

// Generic host control registers.
const CAP: u64 = 0x00;
const GHC: u64 = 0x04;
const IS: u64 = 0x08;
const PI: u64 = 0x0C;
const VS: u64 = 0x10;
const CAP2: u64 = 0x24;
const BOHC: u64 = 0x28;
const PORT_BASE: u64 = 0x100;
const PORT_SIZE: u64 = 0x80;

const GHC_HR: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;

// Port registers.
const PX_CLB: u64 = 0x00;
const PX_CLBU: u64 = 0x04;
const PX_FB: u64 = 0x08;
const PX_FBU: u64 = 0x0C;
const PX_IS: u64 = 0x10;
const PX_IE: u64 = 0x14;
const PX_CMD: u64 = 0x18;
const PX_TFD: u64 = 0x20;
const PX_SIG: u64 = 0x24;
const PX_SSTS: u64 = 0x28;
const PX_SCTL: u64 = 0x2C;
const PX_SERR: u64 = 0x30;
const PX_SACT: u64 = 0x34;
const PX_CI: u64 = 0x38;

const CMD_ST: u32 = 1 << 0;
const CMD_CLO: u32 = 1 << 3;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
/// Bits software writes (the rest are status).
const CMD_WRITABLE: u32 = 0xFC3F_00FF & !CMD_CLO;

const IS_DHRS: u32 = 1 << 0;
const IS_PSS: u32 = 1 << 1;
const IS_TFES: u32 = 1 << 30;

/// Device present, link up at gen 3, interface active.
const SSTS_UP: u32 = 0x133;
const SIG_DISK: u32 = 0x0000_0101;
const SIG_ATAPI: u32 = 0xEB14_0101;

// ATA status and error bits.
const ST_DRDY: u8 = 0x40;
const ST_DSC: u8 = 0x10;
const ST_ERR: u8 = 0x01;
const ST_OK: u8 = ST_DRDY | ST_DSC;
const ERR_ABRT: u8 = 0x04;
const ERR_IDNF: u8 = 0x10;
const ERR_UNC: u8 = 0x40;

const FIS_H2D: u8 = 0x27;
const FIS_D2H: u8 = 0x34;
const FIS_PIO_SETUP: u8 = 0x5F;

/// Largest transfer accepted in one command.
const MAX_TRANSFER: usize = 32 << 20;

pub enum Drive {
    Disk(AtaDisk),
    Cdrom(CdRom),
}

impl Drive {
    fn signature(&self) -> u32 {
        match self {
            Drive::Disk(_) => SIG_DISK,
            Drive::Cdrom(_) => SIG_ATAPI,
        }
    }
}

#[derive(Default)]
struct Port {
    drive: Option<Drive>,
    clb: u64,
    fb: u64,
    is: u32,
    ie: u32,
    cmd: u32,
    tfd: u32,
    sctl: u32,
    serr: u32,
    ci: u32,
}

impl Port {
    fn reset(&mut self) {
        let drive = self.drive.take();
        *self = Port {
            drive,
            ..Port::default()
        };
        self.tfd = u32::from(ST_OK);
    }

    fn ssts(&self) -> u32 {
        if self.drive.is_some() && self.sctl & 0xF != 1 {
            SSTS_UP
        } else {
            0
        }
    }

    fn sig(&self) -> u32 {
        self.drive.as_ref().map_or(0xFFFF_FFFF, Drive::signature)
    }
}

/// The command FIS fields a command needs.
struct Fis {
    command: u8,
    features: u16,
    lba: u64,
    device: u8,
    count: u16,
}

impl Fis {
    fn parse(b: &[u8]) -> Self {
        Self {
            command: b[2],
            features: u16::from(b[3]) | u16::from(b[11]) << 8,
            lba: u64::from(b[4])
                | u64::from(b[5]) << 8
                | u64::from(b[6]) << 16
                | u64::from(b[8]) << 24
                | u64::from(b[9]) << 32
                | u64::from(b[10]) << 40,
            device: b[7],
            count: u16::from(b[12]) | u16::from(b[13]) << 8,
        }
    }

    fn lba28(&self) -> u64 {
        (self.lba & 0xFF_FFFF) | u64::from(self.device & 0x0F) << 24
    }

    fn count28(&self) -> u64 {
        match self.count & 0xFF {
            0 => 256,
            n => u64::from(n),
        }
    }

    fn count48(&self) -> u64 {
        match self.count {
            0 => 65536,
            n => u64::from(n),
        }
    }
}

/// How a command ended.
struct Outcome {
    status: u8,
    error: u8,
    /// Data for the guest (device to host).
    data: Vec<u8>,
    /// PIO data command (report a PIO Setup FIS too).
    pio: bool,
    /// Register values to report (the signature after a reset).
    lba: u64,
    count: u16,
}

impl Outcome {
    fn ok(data: Vec<u8>) -> Self {
        Self {
            status: ST_OK,
            error: 0,
            data,
            pio: false,
            lba: 0,
            count: 0,
        }
    }
    fn abort() -> Self {
        Self {
            status: ST_OK | ST_ERR,
            error: ERR_ABRT,
            ..Self::ok(Vec::new())
        }
    }
    fn error(error: u8) -> Self {
        Self {
            status: ST_OK | ST_ERR,
            error,
            ..Self::ok(Vec::new())
        }
    }
    fn signature(sig: u32) -> Self {
        Self {
            lba: u64::from(sig >> 8),
            count: (sig & 0xFF) as u16,
            ..Self::ok(Vec::new())
        }
    }
}

pub struct Ahci {
    config: ConfigSpace,
    mem: Arc<GuestMemory>,
    irq: Arc<dyn IrqLine>,
    intx: u32,
    intx_raised: bool,
    ghc: u32,
    is: u32,
    ports: Vec<Port>,
}

impl Ahci {
    /// `abar_addr` is where the registers start until the guest moves them;
    /// `intx` is the interrupt line for INTA#.
    pub fn new(mem: Arc<GuestMemory>, irq: Arc<dyn IrqLine>, abar_addr: u64, intx: u32) -> Self {
        let mut config = ConfigSpace::new(0x8086, 0x2922, 0x01_06_01, 0x02);
        config.set_subsystem(0x1AF4, 0x1100);
        config.set_interrupt(intx as u8);
        config.add_bar(ABAR_INDEX, BarKind::Memory32, ABAR_SIZE, abar_addr);
        let mut ahci = Self {
            config,
            mem,
            irq,
            intx,
            intx_raised: false,
            ghc: GHC_AE,
            is: 0,
            ports: (0..MAX_PORTS).map(|_| Port::default()).collect(),
        };
        for p in &mut ahci.ports {
            p.reset();
        }
        ahci
    }

    /// Puts `drive` in the first free port. Returns the port number.
    pub fn attach(&mut self, drive: Drive) -> Option<usize> {
        let i = self.ports.iter().position(|p| p.drive.is_none())?;
        self.ports[i].drive = Some(drive);
        Some(i)
    }

    fn implemented(&self) -> u32 {
        (1 << MAX_PORTS) - 1
    }

    fn cap(&self) -> u32 {
        (MAX_PORTS as u32 - 1)   // number of ports - 1
            | 31 << 8             // 32 command slots
            | 3 << 20             // gen 3 speed
            | 1 << 18             // AHCI only
            | 1 << 31 // 64-bit addressing
    }

    fn reset_hba(&mut self) {
        for p in &mut self.ports {
            p.reset();
        }
        self.ghc = GHC_AE;
        self.is = 0;
        self.update_irq();
    }

    fn update_irq(&mut self) {
        for (i, p) in self.ports.iter().enumerate() {
            if p.is & p.ie != 0 {
                self.is |= 1 << i;
            }
        }
        let want = self.ghc & GHC_IE != 0 && self.is != 0 && !self.config.intx_disabled();
        if want != self.intx_raised {
            self.irq.set_level(self.intx, want);
            self.intx_raised = want;
        }
    }

    fn read_reg(&self, off: u64) -> u32 {
        match off {
            CAP => self.cap(),
            GHC => self.ghc,
            IS => self.is,
            PI => self.implemented(),
            VS => 0x0001_0300, // AHCI 1.3
            CAP2 | BOHC => 0,
            o if o >= PORT_BASE && o < PORT_BASE + PORT_SIZE * MAX_PORTS as u64 => {
                let p = &self.ports[((o - PORT_BASE) / PORT_SIZE) as usize];
                match (o - PORT_BASE) % PORT_SIZE {
                    PX_CLB => p.clb as u32,
                    PX_CLBU => (p.clb >> 32) as u32,
                    PX_FB => p.fb as u32,
                    PX_FBU => (p.fb >> 32) as u32,
                    PX_IS => p.is,
                    PX_IE => p.ie,
                    PX_CMD => {
                        let mut c = p.cmd;
                        if c & CMD_ST != 0 {
                            c |= CMD_CR;
                        }
                        if c & CMD_FRE != 0 {
                            c |= CMD_FR;
                        }
                        c
                    }
                    PX_TFD => p.tfd,
                    PX_SIG => p.sig(),
                    PX_SSTS => p.ssts(),
                    PX_SCTL => p.sctl,
                    PX_SERR => p.serr,
                    PX_SACT => 0,
                    PX_CI => p.ci,
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    fn write_reg(&mut self, off: u64, v: u32) {
        match off {
            GHC => {
                if v & GHC_HR != 0 {
                    self.reset_hba();
                    return;
                }
                self.ghc = (v & GHC_IE) | GHC_AE;
            }
            IS => self.is &= !v,
            o if o >= PORT_BASE && o < PORT_BASE + PORT_SIZE * MAX_PORTS as u64 => {
                let n = ((o - PORT_BASE) / PORT_SIZE) as usize;
                let reg = (o - PORT_BASE) % PORT_SIZE;
                let p = &mut self.ports[n];
                match reg {
                    PX_CLB => p.clb = (p.clb & !0xFFFF_FFFF) | u64::from(v & !0x3FF),
                    PX_CLBU => p.clb = (p.clb & 0xFFFF_FFFF) | u64::from(v) << 32,
                    PX_FB => p.fb = (p.fb & !0xFFFF_FFFF) | u64::from(v & !0xFF),
                    PX_FBU => p.fb = (p.fb & 0xFFFF_FFFF) | u64::from(v) << 32,
                    PX_IS => p.is &= !v,
                    PX_IE => p.ie = v,
                    PX_CMD => {
                        if v & CMD_CLO != 0 {
                            // Command list override: drop BSY and DRQ.
                            p.tfd &= !0x88;
                        }
                        p.cmd = v & CMD_WRITABLE;
                    }
                    PX_SCTL => {
                        let was_reset = p.sctl & 0xF == 1;
                        p.sctl = v;
                        if was_reset && v & 0xF != 1 {
                            self.port_came_up(n);
                        }
                    }
                    PX_SERR => p.serr &= !v,
                    PX_CI => p.ci |= v,
                    _ => {}
                }
                self.run_port(n);
            }
            _ => {}
        }
        self.update_irq();
    }

    /// After a COMRESET the drive sends its signature in a D2H FIS.
    fn port_came_up(&mut self, n: usize) {
        let p = &mut self.ports[n];
        p.tfd = u32::from(ST_OK);
        let Some(drive) = &p.drive else { return };
        let out = Outcome::signature(drive.signature());
        if p.cmd & CMD_FRE != 0 {
            let fb = p.fb;
            self.write_d2h(fb, &out);
        }
    }

    fn run_port(&mut self, n: usize) {
        if self.ports[n].cmd & CMD_ST == 0 {
            return;
        }
        while self.ports[n].ci != 0 {
            let slot = self.ports[n].ci.trailing_zeros() as usize;
            self.run_slot(n, slot);
            self.ports[n].ci &= !(1 << slot);
        }
    }

    /// The scatter list of a command: (guest address, length) pairs.
    fn prdt(&self, ctba: u64, entries: u16) -> Vec<(u64, usize)> {
        let mut list = Vec::with_capacity(usize::from(entries));
        for i in 0..u64::from(entries) {
            let mut e = [0u8; 16];
            if self.mem.read(ctba + 0x80 + i * 16, &mut e).is_err() {
                break;
            }
            let addr = u64::from_le_bytes(e[0..8].try_into().expect("8 bytes"));
            let len = (u32::from_le_bytes(e[12..16].try_into().expect("4 bytes")) & 0x3F_FFFF) + 1;
            list.push((addr, len as usize));
        }
        list
    }

    fn run_slot(&mut self, n: usize, slot: usize) {
        let (clb, fb) = (self.ports[n].clb, self.ports[n].fb);
        let header_addr = clb + slot as u64 * 32;
        let mut header = [0u8; 16];
        if self.mem.read(header_addr, &mut header).is_err() {
            return;
        }
        let flags = u32::from_le_bytes(header[0..4].try_into().expect("4 bytes"));
        let write = flags & (1 << 6) != 0;
        let prdtl = (flags >> 16) as u16;
        let ctba = u64::from_le_bytes(header[8..16].try_into().expect("8 bytes"));
        let mut cfis = [0u8; 64];
        let mut acmd = [0u8; 16];
        if self.mem.read(ctba, &mut cfis).is_err() || self.mem.read(ctba + 0x40, &mut acmd).is_err()
        {
            return;
        }
        let prdt = self.prdt(ctba, prdtl);
        let capacity: usize = prdt.iter().map(|e| e.1).sum();

        let out = if cfis[0] != FIS_H2D {
            Outcome::abort()
        } else if cfis[1] & 0x80 == 0 {
            // A control FIS (software reset): report the signature.
            let sig = self.ports[n].sig();
            Outcome::signature(sig)
        } else {
            let fis = Fis::parse(&cfis);
            let host_data = if write {
                Some(self.gather(&prdt))
            } else {
                None
            };
            let cdb: [u8; 12] = acmd[..12].try_into().expect("12 bytes");
            match &mut self.ports[n].drive {
                None => Outcome::abort(),
                Some(Drive::Disk(d)) => disk_command(d, &fis, host_data.as_deref()),
                Some(Drive::Cdrom(cd)) => cdrom_command(cd, &fis, &cdb),
            }
        };

        // Data to the guest. Short answers are padded to the buffer the
        // guest gave (firmware waits for the byte count it asked for).
        let transferred = if !out.data.is_empty() {
            self.scatter(&prdt, &out.data);
            capacity
        } else if write {
            capacity
        } else {
            0
        };
        let _ = self
            .mem
            .write(header_addr + 4, &(transferred as u32).to_le_bytes());

        let p = &mut self.ports[n];
        p.tfd = u32::from(out.error) << 8 | u32::from(out.status);
        let fre = p.cmd & CMD_FRE != 0;
        if fre {
            if out.pio {
                let mut pio = [0u8; 20];
                pio[0] = FIS_PIO_SETUP;
                pio[1] = 0x60; // interrupt, device-to-host
                pio[2] = out.status;
                pio[3] = out.error;
                pio[15] = out.status;
                pio[16..18].copy_from_slice(&(out.data.len().min(0xFFFF) as u16).to_le_bytes());
                let _ = self.mem.write(fb + 0x20, &pio);
            }
            self.write_d2h(fb, &out);
        }
        let p = &mut self.ports[n];
        p.is |= IS_DHRS;
        if out.pio {
            p.is |= IS_PSS;
        }
        if out.status & ST_ERR != 0 {
            p.is |= IS_TFES;
        }
    }

    fn write_d2h(&self, fb: u64, out: &Outcome) {
        let mut d = [0u8; 20];
        d[0] = FIS_D2H;
        d[1] = 0x40; // interrupt
        d[2] = out.status;
        d[3] = out.error;
        d[4] = out.lba as u8;
        d[5] = (out.lba >> 8) as u8;
        d[6] = (out.lba >> 16) as u8;
        d[8] = (out.lba >> 24) as u8;
        d[12] = out.count as u8;
        d[13] = (out.count >> 8) as u8;
        let _ = self.mem.write(fb + 0x40, &d);
    }

    fn gather(&self, prdt: &[(u64, usize)]) -> Vec<u8> {
        let total: usize = prdt.iter().map(|e| e.1).sum::<usize>().min(MAX_TRANSFER);
        let mut buf = vec![0u8; total];
        let mut at = 0;
        for &(addr, len) in prdt {
            let n = len.min(total - at);
            if n == 0 || self.mem.read(addr, &mut buf[at..at + n]).is_err() {
                break;
            }
            at += n;
        }
        buf
    }

    fn scatter(&self, prdt: &[(u64, usize)], data: &[u8]) {
        let mut at = 0;
        for &(addr, len) in prdt {
            if at >= data.len() {
                break;
            }
            let n = len.min(data.len() - at);
            if self.mem.write(addr, &data[at..at + n]).is_err() {
                break;
            }
            at += n;
        }
    }
}

fn disk_command(d: &mut AtaDisk, fis: &Fis, host_data: Option<&[u8]>) -> Outcome {
    let rw = |lba: u64, count: u64, write: bool, pio: bool| -> Outcome {
        if (count * SECTOR) as usize > MAX_TRANSFER {
            return Outcome::abort();
        }
        let mut out = if write {
            let data = host_data.unwrap_or(&[]);
            let len = (count * SECTOR) as usize;
            if data.len() < len {
                return Outcome::abort();
            }
            match d.write(lba, &data[..len]) {
                Ok(()) => Outcome::ok(Vec::new()),
                Err(_) if d.read_only() => Outcome::abort(),
                Err(_) => Outcome::error(ERR_IDNF),
            }
        } else {
            match d.read(lba, count) {
                Ok(data) => Outcome::ok(data),
                Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Outcome::error(ERR_IDNF),
                Err(_) => Outcome::error(ERR_UNC),
            }
        };
        out.pio = pio && !write;
        out
    };
    match fis.command {
        0xEC => Outcome {
            pio: true,
            ..Outcome::ok(d.identify())
        },
        // READ SECTORS / READ MULTIPLE / READ DMA (28-bit)
        0x20 | 0x21 | 0xC4 => rw(fis.lba28(), fis.count28(), false, true),
        0xC8 | 0xC9 => rw(fis.lba28(), fis.count28(), false, false),
        // 48-bit reads
        0x24 | 0x29 => rw(fis.lba, fis.count48(), false, true),
        0x25 => rw(fis.lba, fis.count48(), false, false),
        // Writes
        0x30 | 0x31 | 0xC5 | 0xCA | 0xCB => rw(fis.lba28(), fis.count28(), true, false),
        0x34 | 0x39 | 0x35 => rw(fis.lba, fis.count48(), true, false),
        // FLUSH CACHE (EXT)
        0xE7 | 0xEA => match d.flush() {
            Ok(()) => Outcome::ok(Vec::new()),
            Err(_) => Outcome::error(ERR_ABRT),
        },
        // CHECK POWER MODE: active.
        0xE5 => Outcome {
            count: 0xFF,
            ..Outcome::ok(Vec::new())
        },
        // VERIFY, SET FEATURES, SET MULTIPLE, idle/standby, INITIALIZE
        // DEVICE PARAMETERS, RECALIBRATE, SECURITY FREEZE LOCK, NOP-ish.
        0x40 | 0x42 | 0xEF | 0xC6 | 0xE0..=0xE3 | 0x91 | 0x10 | 0xF5 => Outcome::ok(Vec::new()),
        0x08 => Outcome::signature(SIG_DISK),
        _ => {
            let _ = fis.features;
            Outcome::abort()
        }
    }
}

fn cdrom_command(cd: &mut CdRom, fis: &Fis, cdb: &[u8; 12]) -> Outcome {
    match fis.command {
        // PACKET
        0xA0 => match cd.command(cdb) {
            Ok(data) => Outcome {
                pio: fis.features & 0x01 == 0,
                count: 0x03, // I/O and C/D: command complete
                ..Outcome::ok(data)
            },
            Err(sense) => Outcome {
                count: 0x03,
                ..Outcome::error(sense.key << 4)
            },
        },
        0xA1 => Outcome {
            pio: true,
            ..Outcome::ok(ata::identify_packet("INNKEEP-CD0"))
        },
        // An ATAPI drive refuses IDENTIFY DEVICE and shows its signature.
        0xEC => Outcome {
            lba: u64::from(SIG_ATAPI >> 8),
            count: 1,
            ..Outcome::abort()
        },
        0x08 => Outcome::signature(SIG_ATAPI),
        0xE5 => Outcome {
            count: 0xFF,
            ..Outcome::ok(Vec::new())
        },
        0xEF | 0xE0..=0xE3 | 0x91 => Outcome::ok(Vec::new()),
        _ => Outcome::abort(),
    }
}

impl PciDevice for Ahci {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }

    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if bar != ABAR_INDEX {
            return;
        }
        let v = self.read_reg(offset & !3).to_le_bytes();
        let start = (offset & 3) as usize;
        for (i, b) in data.iter_mut().enumerate() {
            if let Some(&x) = v.get(start + i) {
                *b = x;
            }
        }
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) -> DeviceAction {
        if bar == ABAR_INDEX {
            // Registers are 32-bit; narrower writes merge with the current value.
            let mut v = self.read_reg(offset & !3).to_le_bytes();
            let start = (offset & 3) as usize;
            if data.len() < 4 {
                // Never merge in read-to-clear status for narrow writes.
                let reg = offset & !3;
                if reg == IS
                    || (reg >= PORT_BASE
                        && matches!((reg - PORT_BASE) % PORT_SIZE, PX_IS | PX_SERR | PX_CI))
                {
                    v = [0; 4];
                }
            }
            for (i, &b) in data.iter().enumerate() {
                if start + i < 4 {
                    v[start + i] = b;
                }
            }
            self.write_reg(offset & !3, u32::from_le_bytes(v));
        }
        DeviceAction::Continue
    }

    fn config_written(&mut self, _offset: usize) {
        self.update_irq();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct NoIrq(Mutex<Vec<bool>>);
    impl IrqLine for NoIrq {
        fn set_level(&self, _irq: u32, high: bool) {
            self.0.lock().unwrap().push(high);
        }
    }

    const CLB: u64 = 0x10000;
    const FB: u64 = 0x11000;
    const CT: u64 = 0x12000;
    const BUF: u64 = 0x20000;

    fn setup(drive: Drive) -> (Ahci, Arc<GuestMemory>, Arc<NoIrq>) {
        let mem = Arc::new(GuestMemory::new(1 << 20).unwrap());
        let irq = Arc::new(NoIrq(Mutex::new(vec![])));
        let mut h = Ahci::new(Arc::clone(&mem), irq.clone(), 0xC000_0000, 16);
        h.attach(drive);
        let w = |h: &mut Ahci, off: u64, v: u32| {
            h.bar_write(ABAR_INDEX, off, &v.to_le_bytes());
        };
        w(&mut h, GHC, GHC_AE | GHC_IE);
        w(&mut h, PORT_BASE + PX_CLB, CLB as u32);
        w(&mut h, PORT_BASE + PX_FB, FB as u32);
        w(&mut h, PORT_BASE + PX_IE, 0xFFFF_FFFF);
        w(&mut h, PORT_BASE + PX_CMD, CMD_ST | CMD_FRE);
        (h, mem, irq)
    }

    fn read32(h: &mut Ahci, off: u64) -> u32 {
        let mut b = [0u8; 4];
        h.bar_read(ABAR_INDEX, off, &mut b);
        u32::from_le_bytes(b)
    }

    /// Issues a command in slot 0 with one data buffer of `len` bytes.
    fn issue(
        h: &mut Ahci,
        mem: &GuestMemory,
        cfis: [u8; 20],
        cdb: Option<[u8; 12]>,
        len: u32,
        write: bool,
    ) {
        let flags = 5 | u32::from(cdb.is_some()) << 5 | u32::from(write) << 6 | 1 << 16;
        let mut header = [0u8; 32];
        header[0..4].copy_from_slice(&flags.to_le_bytes());
        header[8..16].copy_from_slice(&CT.to_le_bytes());
        mem.write(CLB, &header).unwrap();
        mem.write(CT, &cfis).unwrap();
        if let Some(c) = cdb {
            mem.write(CT + 0x40, &c).unwrap();
        }
        let mut prd = [0u8; 16];
        prd[0..8].copy_from_slice(&BUF.to_le_bytes());
        prd[12..16].copy_from_slice(&(len - 1).to_le_bytes());
        mem.write(CT + 0x80, &prd).unwrap();
        h.bar_write(ABAR_INDEX, PORT_BASE + PX_CI, &1u32.to_le_bytes());
    }

    fn fis(command: u8, lba: u64, count: u16) -> [u8; 20] {
        let mut f = [0u8; 20];
        f[0] = FIS_H2D;
        f[1] = 0x80;
        f[2] = command;
        f[4] = lba as u8;
        f[5] = (lba >> 8) as u8;
        f[6] = (lba >> 16) as u8;
        f[7] = 0x40;
        f[12] = count as u8;
        f[13] = (count >> 8) as u8;
        f
    }

    #[test]
    fn controller_reports_ports_and_cd_signature() {
        let (mut h, _mem, _irq) = setup(Drive::Cdrom(CdRom::empty()));
        assert_eq!(read32(&mut h, PI), 0x3F);
        assert_eq!(read32(&mut h, CAP) & 0x1F, 5);
        assert_eq!(read32(&mut h, PORT_BASE + PX_SSTS), SSTS_UP);
        assert_eq!(read32(&mut h, PORT_BASE + PX_SIG), SIG_ATAPI);
        assert_eq!(read32(&mut h, PORT_BASE + PORT_SIZE + PX_SSTS), 0);
        assert_ne!(read32(&mut h, PORT_BASE + PX_CMD) & CMD_CR, 0);
    }

    #[test]
    fn disk_read_write_through_dma() {
        let path = std::env::temp_dir().join(format!("innkeep-ahci-{}.img", std::process::id()));
        std::fs::write(&path, vec![0u8; 64 * 512]).unwrap();
        let disk = AtaDisk::open(&path, false, "SN").unwrap();
        let (mut h, mem, irq) = setup(Drive::Disk(disk));
        mem.write(BUF, &[0x5A; 1024]).unwrap();
        issue(&mut h, &mem, fis(0x35, 7, 2), None, 1024, true); // WRITE DMA EXT
        assert_eq!(read32(&mut h, PORT_BASE + PX_CI), 0);
        assert_eq!(read32(&mut h, PORT_BASE + PX_TFD) & 0xFF, u32::from(ST_OK));
        mem.write(BUF, &[0u8; 1024]).unwrap();
        issue(&mut h, &mem, fis(0x25, 7, 2), None, 1024, false); // READ DMA EXT
        let mut back = [0u8; 1024];
        mem.read(BUF, &mut back).unwrap();
        assert_eq!(back, [0x5A; 1024]);
        // Completion raised the interrupt; clearing it lowers the line.
        assert_eq!(irq.0.lock().unwrap().last(), Some(&true));
        h.bar_write(ABAR_INDEX, PORT_BASE + PX_IS, &0xFFFF_FFFFu32.to_le_bytes());
        h.bar_write(ABAR_INDEX, IS, &1u32.to_le_bytes());
        assert_eq!(irq.0.lock().unwrap().last(), Some(&false));
        // Out of range fails with IDNF.
        issue(&mut h, &mem, fis(0x25, 64, 1), None, 512, false);
        let tfd = read32(&mut h, PORT_BASE + PX_TFD);
        assert_eq!((tfd & 0xFF) as u8 & ST_ERR, ST_ERR);
        assert_eq!((tfd >> 8) as u8, ERR_IDNF);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn atapi_packet_commands() {
        let (mut h, mem, _irq) = setup(Drive::Cdrom(CdRom::empty()));
        let mut inquiry = [0u8; 12];
        inquiry[0] = 0x12;
        inquiry[4] = 36;
        issue(&mut h, &mem, fis(0xA0, 0, 0), Some(inquiry), 96, false);
        let mut d = [0u8; 36];
        mem.read(BUF, &mut d).unwrap();
        assert_eq!(d[0], 0x05);
        // Byte count reported is the buffer size.
        let mut prdbc = [0u8; 4];
        mem.read(CLB + 4, &mut prdbc).unwrap();
        assert_eq!(u32::from_le_bytes(prdbc), 96);
        // No disc: TEST UNIT READY fails with sense key NOT READY.
        issue(&mut h, &mem, fis(0xA0, 0, 0), Some([0; 12]), 512, false);
        let tfd = read32(&mut h, PORT_BASE + PX_TFD);
        assert_eq!((tfd >> 12) & 0xF, 2);
        assert_ne!(read32(&mut h, PORT_BASE + PX_IS) & IS_TFES, 0);
        // IDENTIFY DEVICE is refused; IDENTIFY PACKET DEVICE works.
        issue(&mut h, &mem, fis(0xEC, 0, 0), None, 512, false);
        assert_eq!((read32(&mut h, PORT_BASE + PX_TFD) >> 8) as u8, ERR_ABRT);
        issue(&mut h, &mem, fis(0xA1, 0, 0), None, 512, false);
        let mut id = [0u8; 2];
        mem.read(BUF, &mut id).unwrap();
        assert_eq!(u16::from_le_bytes(id), 0x85C0);
    }
}
