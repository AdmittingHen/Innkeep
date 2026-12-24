// SPDX-License-Identifier: GPL-2.0-or-later
//! An NVMe controller (NVM Express 1.4) with one namespace backed by a disk
//! image. Firmware, Linux and Windows (including Windows on ARM, which
//! has no virtio drivers built in) all drive it with their own drivers.
//!
//! BAR 0 (16 KiB):
//!
//! | Offset   | Contents                                       |
//! |----------|------------------------------------------------|
//! | `0x0000` | controller registers (CAP, VS, CC, CSTS, AQA…) |
//! | `0x1000` | doorbells (submission tail, completion head)   |
//! | `0x2000` | MSI-X table                                    |
//! | `0x3000` | MSI-X pending-bit array                        |
//!
//! Commands run when the guest rings a submission doorbell, on the vCPU
//! that rang it; completions go to the queue's completion queue with an
//! MSI-X vector (or INTx, until the driver turns MSI-X on).

use std::sync::Arc;

use crate::backend::IrqLine;
use crate::bus::DeviceAction;
use crate::disk::DiskImage;
use crate::memory::GuestMemory;
use crate::pci::msix::Msix;
use crate::pci::{BarKind, ConfigSpace, PciDevice};

pub const BAR_SIZE: u64 = 0x4000;
const DOORBELLS: u64 = 0x1000;
const MSIX_TABLE: u64 = 0x2000;
const MSIX_PBA: u64 = 0x3000;
const PAGE: u64 = 4096;
const LBA: u64 = 512;
/// I/O queue pairs offered (besides the admin queues).
const IO_QUEUES: usize = 16;
const QUEUES: usize = IO_QUEUES + 1;
const MAX_ENTRIES: u32 = 1024;
/// Largest transfer: 2^MDTS pages.
const MDTS: u8 = 7;

// Status codes (generic command status).
const SC_SUCCESS: u16 = 0;
const SC_INVALID_OPCODE: u16 = 0x01;
const SC_INVALID_FIELD: u16 = 0x02;
const SC_DATA_TRANSFER_ERROR: u16 = 0x04;
const SC_INVALID_NAMESPACE: u16 = 0x0B;
const SC_LBA_OUT_OF_RANGE: u16 = 0x80;
// Command-specific status (type 1).
const SC_INVALID_QUEUE_ID: u16 = 0x101;
const SC_INVALID_QUEUE_SIZE: u16 = 0x102;
const SC_COMPLETION_QUEUE_INVALID: u16 = 0x100;
const SC_INVALID_LOG_PAGE: u16 = 0x109;
const SC_FEATURE_NOT_SAVEABLE: u16 = 0x10D;
// Media errors (type 2).
const SC_WRITE_FAULT: u16 = 0x280;
const SC_READ_ERROR: u16 = 0x281;
const SC_WRITE_PROTECTED: u16 = 0x20; // generic: namespace is write protected

#[derive(Clone, Copy, Default)]
struct Sq {
    base: u64,
    size: u32,
    head: u32,
    tail: u32,
    cq: usize,
}

#[derive(Clone, Copy, Default)]
struct Cq {
    base: u64,
    size: u32,
    /// Where we post next, and the phase tag of that pass.
    tail: u32,
    phase: bool,
    /// What the driver has consumed up to.
    head: u32,
    vector: usize,
    interrupts: bool,
}

pub struct Nvme {
    config: ConfigSpace,
    mem: Arc<GuestMemory>,
    irq: Arc<dyn IrqLine>,
    intx: Option<u32>,
    intx_raised: bool,
    msix: Msix,
    disk: Box<dyn DiskImage>,
    serial: String,
    cc: u32,
    csts: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    intms: u32,
    sqs: Vec<Option<Sq>>,
    cqs: Vec<Option<Cq>>,
    /// Asynchronous event requests the driver left with us (never
    /// completed: nothing ever happens).
    aers: u32,
}

/// One submission queue entry, decoded.
struct Command {
    opcode: u8,
    cid: u16,
    nsid: u32,
    prp1: u64,
    prp2: u64,
    cdw: [u32; 6], // CDW10-CDW15
}

impl Nvme {
    /// `bar_addr` is where BAR 0 starts; `intx` the INTA# line, if any.
    pub fn new(
        mem: Arc<GuestMemory>,
        irq: Arc<dyn IrqLine>,
        bar_addr: u64,
        intx: Option<u32>,
        disk: Box<dyn DiskImage>,
        serial: &str,
    ) -> Self {
        // Red Hat's (QEMU's) NVMe IDs: every OS binds its generic driver by
        // class code anyway.
        let mut config = ConfigSpace::new(0x1B36, 0x0010, 0x01_08_02, 0x02);
        config.set_subsystem(0x1AF4, 0x1100);
        if let Some(pin) = intx {
            config.set_interrupt(pin as u8);
        }
        config.add_bar(0, BarKind::Memory32, BAR_SIZE, bar_addr);
        let msix = Msix::new(&mut config, QUEUES, 0, MSIX_TABLE, MSIX_PBA);
        Self {
            config,
            mem,
            irq,
            intx,
            intx_raised: false,
            msix,
            disk,
            serial: serial.to_string(),
            cc: 0,
            csts: 0,
            aqa: 0,
            asq: 0,
            acq: 0,
            intms: 0,
            sqs: vec![None; QUEUES],
            cqs: vec![None; QUEUES],
            aers: 0,
        }
    }

    fn sectors(&self) -> u64 {
        self.disk.size() / LBA
    }

    fn cap(&self) -> u64 {
        u64::from(MAX_ENTRIES - 1) // MQES
            | 1 << 16 // contiguous queues required
            | 20 << 24 // timeout: 10 s, in 500 ms units
            | 1 << 37 // NVM command set
    }

    /// Controller reset (CC.EN cleared): queues gone, not ready.
    fn reset_controller(&mut self) {
        self.sqs.fill(None);
        self.cqs.fill(None);
        self.csts = 0;
        self.aers = 0;
        self.update_intx();
    }

    /// Full reset (machine reset).
    pub fn reset(&mut self) {
        self.reset_controller();
        self.cc = 0;
        self.aqa = 0;
        self.asq = 0;
        self.acq = 0;
        self.intms = 0;
        self.msix.reset();
    }

    fn enable(&mut self) {
        let sq_size = (self.aqa & 0xFFF) + 1;
        let cq_size = ((self.aqa >> 16) & 0xFFF) + 1;
        if self.asq == 0 || self.acq == 0 || sq_size < 2 || cq_size < 2 {
            self.csts |= 2; // controller fatal status
            return;
        }
        self.sqs[0] = Some(Sq {
            base: self.asq,
            size: sq_size,
            head: 0,
            tail: 0,
            cq: 0,
        });
        self.cqs[0] = Some(Cq {
            base: self.acq,
            size: cq_size,
            tail: 0,
            phase: true,
            head: 0,
            vector: 0,
            interrupts: true,
        });
        self.csts = 1; // ready
    }

    // ---- interrupts ----

    fn cq_pending(&self) -> bool {
        self.cqs
            .iter()
            .flatten()
            .any(|cq| cq.interrupts && cq.head != cq.tail)
    }

    fn update_intx(&mut self) {
        let Some(pin) = self.intx else { return };
        let want = !self.msix.enabled(&self.config)
            && !self.config.intx_disabled()
            && self.intms & 1 == 0
            && self.cq_pending();
        if want != self.intx_raised {
            self.irq.set_level(pin, want);
            self.intx_raised = want;
        }
    }

    fn interrupt(&mut self, cq: usize) {
        let Some(q) = self.cqs[cq] else { return };
        if !q.interrupts {
            return;
        }
        if self.msix.enabled(&self.config) {
            self.msix.signal(&self.config, &*self.irq, q.vector);
        } else {
            self.update_intx();
        }
    }

    // ---- queues ----

    /// Posts a completion for `cid` from submission queue `sqid`.
    fn complete(&mut self, sqid: usize, cid: u16, status: u16, result: u32) {
        let Some(sq) = self.sqs[sqid] else { return };
        let Some(cq) = self.cqs[sq.cq].as_mut() else {
            return;
        };
        let mut e = [0u8; 16];
        e[0..4].copy_from_slice(&result.to_le_bytes());
        e[8..10].copy_from_slice(&(sq.head as u16).to_le_bytes());
        e[10..12].copy_from_slice(&(sqid as u16).to_le_bytes());
        e[12..14].copy_from_slice(&cid.to_le_bytes());
        let sf = (status << 1) | u16::from(cq.phase);
        e[14..16].copy_from_slice(&sf.to_le_bytes());
        let _ = self.mem.write(cq.base + u64::from(cq.tail) * 16, &e);
        cq.tail += 1;
        if cq.tail == cq.size {
            cq.tail = 0;
            cq.phase = !cq.phase;
        }
        let cqid = sq.cq;
        self.interrupt(cqid);
    }

    /// Runs what's in submission queue `sqid`, up to its tail.
    fn process(&mut self, sqid: usize) {
        loop {
            let Some(sq) = self.sqs[sqid] else { return };
            if sq.head == sq.tail || self.csts & 1 == 0 {
                return;
            }
            let mut raw = [0u8; 64];
            if self
                .mem
                .read(sq.base + u64::from(sq.head) * 64, &mut raw)
                .is_err()
            {
                self.csts |= 2;
                return;
            }
            if let Some(q) = self.sqs[sqid].as_mut() {
                q.head = (q.head + 1) % q.size;
            }
            let dw = |i: usize| u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().expect("4"));
            let cmd = Command {
                opcode: raw[0],
                cid: u16::from_le_bytes([raw[2], raw[3]]),
                nsid: dw(1),
                prp1: u64::from(dw(6)) | u64::from(dw(7)) << 32,
                prp2: u64::from(dw(8)) | u64::from(dw(9)) << 32,
                cdw: [dw(10), dw(11), dw(12), dw(13), dw(14), dw(15)],
            };
            let outcome = if sqid == 0 {
                self.admin(&cmd)
            } else {
                Some(self.io(&cmd))
            };
            if let Some((status, result)) = outcome {
                self.complete(sqid, cmd.cid, status, result);
            }
        }
    }

    // ---- data transfer (PRPs) ----

    /// The guest pages a transfer of `len` bytes covers, as (address,
    /// length) pieces.
    fn prp_segments(&self, prp1: u64, prp2: u64, len: u64) -> Option<Vec<(u64, u64)>> {
        let mut out = Vec::new();
        let first = (PAGE - (prp1 % PAGE)).min(len);
        out.push((prp1, first));
        let mut left = len - first;
        if left == 0 {
            return Some(out);
        }
        if left <= PAGE {
            out.push((prp2, left));
            return Some(out);
        }
        // PRP2 points at a list of page addresses, chained through the
        // last entry of each list page.
        let mut list = prp2;
        loop {
            let entries = (PAGE - (list % PAGE)) / 8;
            for i in 0..entries {
                let mut b = [0u8; 8];
                self.mem.read(list + i * 8, &mut b).ok()?;
                let page = u64::from_le_bytes(b);
                if i == entries - 1 && left > PAGE {
                    list = page;
                    break;
                }
                let n = left.min(PAGE);
                out.push((page, n));
                left -= n;
                if left == 0 {
                    return Some(out);
                }
            }
        }
    }

    /// Copies `data` to the guest buffer described by the command's PRPs.
    fn write_guest(&self, cmd: &Command, data: &[u8]) -> bool {
        let Some(segs) = self.prp_segments(cmd.prp1, cmd.prp2, data.len() as u64) else {
            return false;
        };
        let mut at = 0usize;
        for (addr, n) in segs {
            let n = n as usize;
            if self.mem.write(addr, &data[at..at + n]).is_err() {
                return false;
            }
            at += n;
        }
        true
    }

    fn read_guest(&self, cmd: &Command, len: u64) -> Option<Vec<u8>> {
        let segs = self.prp_segments(cmd.prp1, cmd.prp2, len)?;
        let mut out = vec![0u8; len as usize];
        let mut at = 0usize;
        for (addr, n) in segs {
            let n = n as usize;
            self.mem.read(addr, &mut out[at..at + n]).ok()?;
            at += n;
        }
        Some(out)
    }

    /// Answers a command that returns `data` (cut to `len`).
    fn reply(&self, cmd: &Command, mut data: Vec<u8>, len: usize) -> (u16, u32) {
        data.resize(len, 0);
        if self.write_guest(cmd, &data) {
            (SC_SUCCESS, 0)
        } else {
            (SC_DATA_TRANSFER_ERROR, 0)
        }
    }

    // ---- admin commands ----

    /// Runs an admin command; `None` holds the completion back (AER).
    fn admin(&mut self, cmd: &Command) -> Option<(u16, u32)> {
        let qid = (cmd.cdw[0] & 0xFFFF) as usize;
        let qsize = (cmd.cdw[0] >> 16) + 1;
        Some(match cmd.opcode {
            0x06 => self.identify(cmd),
            0x05 => {
                // Create I/O completion queue.
                if qid == 0 || qid >= QUEUES || self.cqs[qid].is_some() {
                    (SC_INVALID_QUEUE_ID, 0)
                } else if !(2..=MAX_ENTRIES).contains(&qsize) {
                    (SC_INVALID_QUEUE_SIZE, 0)
                } else if cmd.cdw[1] & 1 == 0 {
                    (SC_INVALID_FIELD, 0) // physically contiguous only
                } else {
                    self.cqs[qid] = Some(Cq {
                        base: cmd.prp1,
                        size: qsize,
                        tail: 0,
                        phase: true,
                        head: 0,
                        vector: ((cmd.cdw[1] >> 16) as usize).min(QUEUES - 1),
                        interrupts: cmd.cdw[1] & 2 != 0,
                    });
                    (SC_SUCCESS, 0)
                }
            }
            0x01 => {
                // Create I/O submission queue.
                let cqid = (cmd.cdw[1] >> 16) as usize;
                if qid == 0 || qid >= QUEUES || self.sqs[qid].is_some() {
                    (SC_INVALID_QUEUE_ID, 0)
                } else if !(2..=MAX_ENTRIES).contains(&qsize) {
                    (SC_INVALID_QUEUE_SIZE, 0)
                } else if cqid == 0 || cqid >= QUEUES || self.cqs[cqid].is_none() {
                    (SC_COMPLETION_QUEUE_INVALID, 0)
                } else if cmd.cdw[1] & 1 == 0 {
                    (SC_INVALID_FIELD, 0)
                } else {
                    self.sqs[qid] = Some(Sq {
                        base: cmd.prp1,
                        size: qsize,
                        head: 0,
                        tail: 0,
                        cq: cqid,
                    });
                    (SC_SUCCESS, 0)
                }
            }
            0x00 => {
                // Delete I/O submission queue.
                if qid == 0 || qid >= QUEUES || self.sqs[qid].is_none() {
                    (SC_INVALID_QUEUE_ID, 0)
                } else {
                    self.sqs[qid] = None;
                    (SC_SUCCESS, 0)
                }
            }
            0x04 => {
                // Delete I/O completion queue (its submission queues first).
                if qid == 0 || qid >= QUEUES || self.cqs[qid].is_none() {
                    (SC_INVALID_QUEUE_ID, 0)
                } else if self.sqs.iter().flatten().any(|s| s.cq == qid) {
                    (0x10C, 0) // invalid queue deletion
                } else {
                    self.cqs[qid] = None;
                    self.update_intx();
                    (SC_SUCCESS, 0)
                }
            }
            0x09 => self.set_features(cmd),
            0x0A => self.get_features(cmd),
            0x02 => {
                // Get log page: error log, SMART/health, firmware slots; all
                // quiet. NUMDL in CDW10 bits 31:16 (dwords, 0-based).
                let lid = cmd.cdw[0] & 0xFF;
                let dwords = ((cmd.cdw[0] >> 16) | ((cmd.cdw[1] & 0xFFFF) << 16)) as usize + 1;
                match lid {
                    0x01..=0x03 => {
                        let mut d = vec![0u8; 512];
                        if lid == 0x02 {
                            // Temperature 300 K, 100% spare, threshold 10%.
                            d[1..3].copy_from_slice(&300u16.to_le_bytes());
                            d[3] = 100;
                            d[4] = 10;
                        }
                        if lid == 0x03 {
                            d[0] = 1; // active slot 1
                            d[8..16].copy_from_slice(b"1.0     ");
                        }
                        self.reply(cmd, d, dwords * 4)
                    }
                    _ => (SC_INVALID_LOG_PAGE, 0),
                }
            }
            0x0C => {
                // Asynchronous event request: keep it (nothing happens).
                if self.aers >= 4 {
                    (0x105, 0) // limit exceeded
                } else {
                    self.aers += 1;
                    return None;
                }
            }
            0x08 => (SC_SUCCESS, 1), // abort: command not aborted
            0x18 => (SC_SUCCESS, 0), // keep alive
            _ => (SC_INVALID_OPCODE, 0),
        })
    }

    fn identify(&self, cmd: &Command) -> (u16, u32) {
        let cns = cmd.cdw[0] & 0xFF;
        let mut d = vec![0u8; 4096];
        match cns {
            0x00 => {
                // Namespace.
                if cmd.nsid != 1 {
                    return (SC_INVALID_NAMESPACE, 0);
                }
                let n = self.sectors();
                d[0..8].copy_from_slice(&n.to_le_bytes()); // size
                d[8..16].copy_from_slice(&n.to_le_bytes()); // capacity
                d[16..24].copy_from_slice(&n.to_le_bytes()); // utilisation
                d[24] = 1 << 2; // NSFEAT: deallocated blocks read as zero
                d[25] = 0; // one LBA format
                d[26] = 0; // using format 0
                d[33] = 0; // no end-to-end protection
                d[104..120].copy_from_slice(&self.nguid());
                d[120..128].copy_from_slice(&self.nguid()[..8]);
                // LBA format 0: 512-byte blocks, best performance.
                d[128..132].copy_from_slice(&(9u32 << 16).to_le_bytes());
            }
            0x01 => {
                // Controller.
                d[0..2].copy_from_slice(&0x1B36u16.to_le_bytes());
                d[2..4].copy_from_slice(&0x1AF4u16.to_le_bytes());
                put_str(&mut d[4..24], &self.serial);
                put_str(&mut d[24..64], "Innkeep NVMe Disk");
                put_str(&mut d[64..72], "1.0");
                d[72] = 6; // recommended arbitration burst
                d[73..76].copy_from_slice(&[0x00, 0x54, 0x52]);
                d[77] = MDTS;
                d[78..80].copy_from_slice(&1u16.to_le_bytes()); // controller ID
                d[80..84].copy_from_slice(&0x0001_0400u32.to_le_bytes()); // 1.4
                d[111] = 1; // I/O controller
                d[258] = 3; // abort command limit (0-based)
                d[259] = 3; // asynchronous event request limit (0-based)
                d[260] = 0x02; // one firmware slot, slot 1 read-only... (FRMW)
                d[261] = 0x02; // LPA: command effects log not supported, ext data
                d[262] = 0; // one error log entry (0-based)
                d[263] = 0; // one power state (0-based)
                d[264] = 0; // no admin vendor-specific
                d[266..268].copy_from_slice(&343u16.to_le_bytes()); // WCTEMP (K)
                d[268..270].copy_from_slice(&373u16.to_le_bytes()); // CCTEMP
                d[512] = 0x66; // SQ entries: 64 bytes
                d[513] = 0x44; // CQ entries: 16 bytes
                d[514..516].copy_from_slice(&(MAX_ENTRIES as u16).to_le_bytes());
                d[516..520].copy_from_slice(&1u32.to_le_bytes()); // one namespace
                                                                  // ONCS: dataset management, write zeroes.
                d[520..522].copy_from_slice(&0x000Cu16.to_le_bytes());
                d[525] = 1; // volatile write cache present
                d[526..528].copy_from_slice(&0u16.to_le_bytes()); // AWUN
                                                                  // The subsystem NQN is NUL-padded, unlike the other strings.
                let nqn = format!("nqn.2026-12.org.innkeep:nvme:{}", self.serial);
                let n = nqn.len().min(255);
                d[768..768 + n].copy_from_slice(&nqn.as_bytes()[..n]);
                // Power state 0: 9 W, operational.
                d[2048..2050].copy_from_slice(&900u16.to_le_bytes());
            }
            0x02 => {
                // Active namespaces after NSID.
                if cmd.nsid < 1 {
                    d[0..4].copy_from_slice(&1u32.to_le_bytes());
                }
            }
            0x03 => {
                // Namespace identification descriptors: an NGUID.
                if cmd.nsid != 1 {
                    return (SC_INVALID_NAMESPACE, 0);
                }
                d[0] = 2;
                d[1] = 16;
                d[4..20].copy_from_slice(&self.nguid());
            }
            _ => return (SC_INVALID_FIELD, 0),
        }
        self.reply(cmd, d, 4096)
    }

    fn nguid(&self) -> [u8; 16] {
        let mut g = [0u8; 16];
        g[..4].copy_from_slice(b"INKP");
        for (i, b) in self.serial.bytes().enumerate().take(12) {
            g[4 + i] = b;
        }
        g
    }

    fn set_features(&mut self, cmd: &Command) -> (u16, u32) {
        if cmd.cdw[0] & (1 << 31) != 0 {
            return (SC_FEATURE_NOT_SAVEABLE, 0);
        }
        match cmd.cdw[0] & 0xFF {
            // Number of queues: we give what we have.
            0x07 => (
                SC_SUCCESS,
                (IO_QUEUES as u32 - 1) | ((IO_QUEUES as u32 - 1) << 16),
            ),
            // Arbitration, power management, temperature, error recovery,
            // volatile write cache, interrupt coalescing and vector config,
            // write atomicity, async events, timestamp: accepted.
            0x01 | 0x02 | 0x04 | 0x05 | 0x06 | 0x08 | 0x09 | 0x0A | 0x0B | 0x0E => (SC_SUCCESS, 0),
            _ => (SC_INVALID_FIELD, 0),
        }
    }

    fn get_features(&self, cmd: &Command) -> (u16, u32) {
        match cmd.cdw[0] & 0xFF {
            0x07 => (
                SC_SUCCESS,
                (IO_QUEUES as u32 - 1) | ((IO_QUEUES as u32 - 1) << 16),
            ),
            0x04 => (SC_SUCCESS, 343), // temperature threshold
            0x06 => (SC_SUCCESS, 1),   // volatile write cache on
            0x01 | 0x02 | 0x05 | 0x08 | 0x0A | 0x0B => (SC_SUCCESS, 0),
            0x09 => (SC_SUCCESS, cmd.cdw[1] & 0xFFFF), // vector config
            _ => (SC_INVALID_FIELD, 0),
        }
    }

    // ---- I/O commands ----

    fn io(&mut self, cmd: &Command) -> (u16, u32) {
        if cmd.opcode != 0x00 && cmd.nsid != 1 {
            return (SC_INVALID_NAMESPACE, 0);
        }
        let slba = u64::from(cmd.cdw[0]) | u64::from(cmd.cdw[1]) << 32;
        let nlb = u64::from(cmd.cdw[2] & 0xFFFF) + 1;
        let in_range = slba.checked_add(nlb).is_some_and(|e| e <= self.sectors());
        match cmd.opcode {
            0x00 => match self.disk.flush() {
                Ok(()) => (SC_SUCCESS, 0),
                Err(_) => (SC_WRITE_FAULT, 0),
            },
            0x02 => {
                if !in_range {
                    return (SC_LBA_OUT_OF_RANGE, 0);
                }
                if nlb * LBA > PAGE << MDTS {
                    return (SC_INVALID_FIELD, 0);
                }
                let mut buf = vec![0u8; (nlb * LBA) as usize];
                if self.disk.read_at(&mut buf, slba * LBA).is_err() {
                    return (SC_READ_ERROR, 0);
                }
                if self.write_guest(cmd, &buf) {
                    (SC_SUCCESS, 0)
                } else {
                    (SC_DATA_TRANSFER_ERROR, 0)
                }
            }
            0x01 => {
                if !in_range {
                    return (SC_LBA_OUT_OF_RANGE, 0);
                }
                if self.disk.read_only() {
                    return (SC_WRITE_PROTECTED, 0);
                }
                if nlb * LBA > PAGE << MDTS {
                    return (SC_INVALID_FIELD, 0);
                }
                let Some(buf) = self.read_guest(cmd, nlb * LBA) else {
                    return (SC_DATA_TRANSFER_ERROR, 0);
                };
                match self.disk.write_at(&buf, slba * LBA) {
                    Ok(()) => (SC_SUCCESS, 0),
                    Err(_) => (SC_WRITE_FAULT, 0),
                }
            }
            0x08 => {
                // Write zeroes.
                if !in_range {
                    return (SC_LBA_OUT_OF_RANGE, 0);
                }
                if self.disk.read_only() {
                    return (SC_WRITE_PROTECTED, 0);
                }
                let zero = vec![0u8; (64 * LBA) as usize];
                let mut lba = slba;
                while lba < slba + nlb {
                    let n = (slba + nlb - lba).min(64);
                    if self
                        .disk
                        .write_at(&zero[..(n * LBA) as usize], lba * LBA)
                        .is_err()
                    {
                        return (SC_WRITE_FAULT, 0);
                    }
                    lba += n;
                }
                (SC_SUCCESS, 0)
            }
            0x09 => (SC_SUCCESS, 0), // dataset management (TRIM): a hint
            _ => (SC_INVALID_OPCODE, 0),
        }
    }

    // ---- registers ----

    fn reg_read(&self, offset: u64) -> u64 {
        match offset {
            0x00 => self.cap(),
            0x04 => self.cap() >> 32,
            0x08 => 0x0001_0400,
            0x0C | 0x10 => u64::from(self.intms),
            0x14 => u64::from(self.cc),
            0x1C => u64::from(self.csts),
            0x24 => u64::from(self.aqa),
            0x28 => self.asq,
            0x2C => self.asq >> 32,
            0x30 => self.acq,
            0x34 => self.acq >> 32,
            _ => 0,
        }
    }

    fn reg_write(&mut self, offset: u64, v: u64, wide: bool) {
        let set_lo = |r: &mut u64, v: u64| {
            *r = if wide {
                v
            } else {
                (*r & !0xFFFF_FFFF) | (v & 0xFFFF_FFFF)
            }
        };
        match offset {
            0x0C => {
                self.intms |= v as u32;
                self.update_intx();
            }
            0x10 => {
                self.intms &= !(v as u32);
                self.update_intx();
            }
            0x14 => {
                let old = self.cc;
                self.cc = v as u32;
                let en = self.cc & 1 != 0;
                if en && old & 1 == 0 {
                    self.enable();
                } else if !en && old & 1 != 0 {
                    self.reset_controller();
                }
                // Shutdown notification: flush and report it complete.
                if (self.cc >> 14) & 3 != 0 {
                    let _ = self.disk.flush();
                    self.csts = (self.csts & !0xC) | (2 << 2);
                } else {
                    self.csts &= !0xC;
                }
            }
            0x24 => self.aqa = v as u32,
            0x28 => set_lo(&mut self.asq, v),
            0x2C => self.asq = (self.asq & 0xFFFF_FFFF) | ((v & 0xFFFF_FFFF) << 32),
            0x30 => set_lo(&mut self.acq, v),
            0x34 => self.acq = (self.acq & 0xFFFF_FFFF) | ((v & 0xFFFF_FFFF) << 32),
            _ => {}
        }
    }

    fn doorbell(&mut self, offset: u64, v: u32) {
        let index = (offset / 4) as usize;
        let qid = index / 2;
        if qid >= QUEUES {
            return;
        }
        if index % 2 == 0 {
            if let Some(sq) = self.sqs[qid].as_mut() {
                if v < sq.size {
                    sq.tail = v;
                }
            }
            self.process(qid);
        } else {
            if let Some(cq) = self.cqs[qid].as_mut() {
                if v < cq.size {
                    cq.head = v;
                }
            }
            self.update_intx();
        }
    }
}

fn put_str(dst: &mut [u8], s: &str) {
    dst.fill(b' ');
    let b = s.as_bytes();
    let n = b.len().min(dst.len());
    dst[..n].copy_from_slice(&b[..n]);
}

impl PciDevice for Nvme {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }

    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn config_written(&mut self, _offset: usize) {
        self.update_intx();
        self.msix.flush(&self.config, &*self.irq);
    }

    fn bar_read(&mut self, _bar: usize, offset: u64, data: &mut [u8]) {
        data.fill(0);
        match offset {
            o if o < DOORBELLS => {
                let v = self.reg_read(o & !3);
                let v = if data.len() == 8 {
                    v | self.reg_read((o & !3) + 4) << 32
                } else {
                    v
                };
                let bytes = v.to_le_bytes();
                let start = (o & 3) as usize;
                for (i, d) in data.iter_mut().enumerate() {
                    *d = bytes.get(start + i).copied().unwrap_or(0);
                }
            }
            o if (MSIX_TABLE..MSIX_PBA).contains(&o) => self.msix.read_table(o - MSIX_TABLE, data),
            o if (MSIX_PBA..BAR_SIZE).contains(&o) => self.msix.read_pba(o - MSIX_PBA, data),
            _ => {}
        }
    }

    fn bar_write(&mut self, _bar: usize, offset: u64, data: &[u8]) -> DeviceAction {
        let mut b = [0u8; 8];
        let n = data.len().min(8);
        b[..n].copy_from_slice(&data[..n]);
        let v = u64::from_le_bytes(b);
        match offset {
            o if o < DOORBELLS => self.reg_write(o, v, data.len() == 8),
            o if (DOORBELLS..MSIX_TABLE).contains(&o) => self.doorbell(o - DOORBELLS, v as u32),
            o if (MSIX_TABLE..MSIX_PBA).contains(&o) => {
                self.msix.write_table(o - MSIX_TABLE, data);
                self.msix.flush(&self.config, &*self.irq);
            }
            _ => {}
        }
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Lines(Mutex<Vec<(u32, bool)>>);
    impl IrqLine for Lines {
        fn set_level(&self, irq: u32, high: bool) {
            self.0.lock().unwrap().push((irq, high));
        }
    }

    struct MemDisk(Mutex<Vec<u8>>);
    impl DiskImage for MemDisk {
        fn size(&self) -> u64 {
            self.0.lock().unwrap().len() as u64
        }
        fn read_only(&self) -> bool {
            false
        }
        fn read_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
            let d = self.0.lock().unwrap();
            buf.copy_from_slice(&d[off as usize..off as usize + buf.len()]);
            Ok(())
        }
        fn write_at(&self, buf: &[u8], off: u64) -> std::io::Result<()> {
            let mut d = self.0.lock().unwrap();
            d[off as usize..off as usize + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> std::io::Result<()> {
            Ok(())
        }
        fn format(&self) -> crate::disk::Format {
            crate::disk::Format::Raw
        }
    }

    const ASQ: u64 = 0x10000;
    const ACQ: u64 = 0x11000;
    const IOSQ: u64 = 0x12000;
    const IOCQ: u64 = 0x13000;
    const BUF: u64 = 0x20000;
    const LIST: u64 = 0x30000;

    fn write32(n: &mut Nvme, off: u64, v: u32) {
        n.bar_write(0, off, &v.to_le_bytes());
    }

    fn read32(n: &mut Nvme, off: u64) -> u32 {
        let mut b = [0u8; 4];
        n.bar_read(0, off, &mut b);
        u32::from_le_bytes(b)
    }

    fn submit(
        n: &mut Nvme,
        mem: &GuestMemory,
        sq: u64,
        slot: u32,
        sqid: u64,
        words: &[(usize, u32)],
    ) {
        let mut e = [0u8; 64];
        for &(i, v) in words {
            e[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        mem.write(sq + u64::from(slot) * 64, &e).unwrap();
        write32(n, DOORBELLS + sqid * 8, slot + 1);
    }

    /// (status field, result) of completion `slot` of the queue at `cq`.
    fn completion(mem: &GuestMemory, cq: u64, slot: u32) -> (u16, u32) {
        let mut e = [0u8; 16];
        mem.read(cq + u64::from(slot) * 16, &mut e).unwrap();
        (
            u16::from_le_bytes([e[14], e[15]]),
            u32::from_le_bytes(e[0..4].try_into().unwrap()),
        )
    }

    #[test]
    fn identify_create_queues_write_read() {
        let mem = Arc::new(GuestMemory::new(1 << 20).unwrap());
        let lines = Arc::new(Lines::default());
        let disk = Box::new(MemDisk(Mutex::new(vec![0u8; 1 << 20])));
        let mut n = Nvme::new(Arc::clone(&mem), lines.clone(), 0, Some(5), disk, "TEST1");
        // Enable with 8-entry admin queues.
        write32(&mut n, 0x24, 0x0007_0007);
        write32(&mut n, 0x28, ASQ as u32);
        write32(&mut n, 0x30, ACQ as u32);
        write32(&mut n, 0x14, 0x0046_0001);
        assert_eq!(read32(&mut n, 0x1C) & 1, 1);
        // Identify controller into BUF.
        submit(
            &mut n,
            &mem,
            ASQ,
            0,
            0,
            &[(0, 0x06), (6, BUF as u32), (10, 1)],
        );
        assert_eq!(completion(&mem, ACQ, 0), (1, 0)); // phase 1, success
        let mut mn = [0u8; 17];
        mem.read(BUF + 24, &mut mn).unwrap();
        assert_eq!(&mn, b"Innkeep NVMe Disk");
        assert_eq!(*lines.0.lock().unwrap().last().unwrap(), (5, true));
        write32(&mut n, DOORBELLS + 4, 1); // consume: INTx drops
        assert_eq!(*lines.0.lock().unwrap().last().unwrap(), (5, false));
        // Identify namespace 1: 2048 blocks.
        submit(
            &mut n,
            &mem,
            ASQ,
            1,
            0,
            &[(0, 0x06), (1, 1), (6, BUF as u32), (10, 0)],
        );
        assert_eq!(completion(&mem, ACQ, 1).0, 1);
        let mut nsze = [0u8; 8];
        mem.read(BUF, &mut nsze).unwrap();
        assert_eq!(u64::from_le_bytes(nsze), 2048);
        // I/O queues 1 (CQ with interrupts, vector 0) and 1 (SQ on CQ 1).
        submit(
            &mut n,
            &mem,
            ASQ,
            2,
            0,
            &[(0, 0x05), (6, IOCQ as u32), (10, 0x000F_0001), (11, 3)],
        );
        assert_eq!(completion(&mem, ACQ, 2).0, 1);
        submit(
            &mut n,
            &mem,
            ASQ,
            3,
            0,
            &[
                (0, 0x01),
                (6, IOSQ as u32),
                (10, 0x000F_0001),
                (11, 0x0001_0001),
            ],
        );
        assert_eq!(completion(&mem, ACQ, 3).0, 1);
        // Write 12 KiB (24 blocks) at LBA 8 through a PRP list.
        for p in 0..3u64 {
            mem.write(BUF + p * PAGE, &vec![p as u8 + 1; PAGE as usize])
                .unwrap();
            if p > 0 {
                mem.write(LIST + (p - 1) * 8, &(BUF + p * PAGE).to_le_bytes())
                    .unwrap();
            }
        }
        submit(
            &mut n,
            &mem,
            IOSQ,
            0,
            1,
            &[
                (0, 0x01),
                (1, 1),
                (6, BUF as u32),
                (8, LIST as u32),
                (10, 8),
                (12, 23),
            ],
        );
        assert_eq!(completion(&mem, IOCQ, 0).0, 1);
        // Read 1 KiB at LBA 16 (the second page) into a page offset.
        submit(
            &mut n,
            &mem,
            IOSQ,
            1,
            1,
            &[
                (0, 0x02),
                (1, 1),
                (6, (BUF + 0x8000 + 0x200) as u32),
                (10, 16),
                (12, 1),
            ],
        );
        assert_eq!(completion(&mem, IOCQ, 1).0, 1);
        let mut out = [0u8; 1024];
        mem.read(BUF + 0x8200, &mut out).unwrap();
        assert!(out.iter().all(|&b| b == 2));
        // Out of range.
        submit(
            &mut n,
            &mem,
            IOSQ,
            2,
            1,
            &[(0, 0x02), (1, 1), (6, BUF as u32), (10, 2048), (12, 0)],
        );
        assert_eq!(completion(&mem, IOCQ, 2).0 >> 1, SC_LBA_OUT_OF_RANGE);
        // Disable: not ready.
        write32(&mut n, 0x14, 0);
        assert_eq!(read32(&mut n, 0x1C) & 1, 0);
    }
}
