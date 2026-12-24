// SPDX-License-Identifier: GPL-2.0-or-later
//! USB mass storage: a disk image behind the Bulk-Only Transport, speaking
//! SCSI block commands, or an ISO image as a USB CD/DVD drive (speaking the
//! multimedia commands, through [`CdRom`]). Every OS has drivers for both
//! built in, so this is the easy way to hand a guest a disk, a boot stick
//! or installation media.

use std::path::Path;

use super::{Descriptors, Setup, Speed, Transfer, UsbDevice};
use crate::storage::ata::AtaDisk;
use crate::storage::atapi::CdRom;

const SECTOR: usize = 512;
const CBW_SIGNATURE: u32 = 0x4342_5355;
const CSW_SIGNATURE: u32 = 0x5342_5355;
/// Largest single transfer we buffer.
const MAX_TRANSFER: usize = 32 << 20;
const BULK_IN: u8 = 1;
const BULK_OUT: u8 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sense {
    key: u8,
    asc: u8,
}

const NO_SENSE: Sense = Sense { key: 0, asc: 0 };
const INVALID_OPCODE: Sense = Sense { key: 5, asc: 0x20 };
const INVALID_FIELD: Sense = Sense { key: 5, asc: 0x24 };
const OUT_OF_RANGE: Sense = Sense { key: 5, asc: 0x21 };
const WRITE_PROTECTED: Sense = Sense { key: 7, asc: 0x27 };
const MEDIUM_ERROR: Sense = Sense { key: 3, asc: 0x11 };

enum Phase {
    /// Waiting for a command block.
    Command,
    /// Sending `data[sent..]` to the host.
    DataIn { data: Vec<u8>, sent: usize },
    /// Taking `expected` bytes for a write at `lba`.
    DataOut { lba: u64, data: Vec<u8> },
    /// Sending the status block.
    Status,
}

pub struct MassStorage {
    desc: Descriptors,
    disk: AtaDisk,
    /// A CD/DVD drive instead of a disk: commands go to it.
    cd: Option<CdRom>,
    phase: Phase,
    tag: u32,
    expected: usize,
    /// Bytes moved in the data phase (for the residue).
    moved: usize,
    failed: bool,
    sense: Sense,
}

impl MassStorage {
    pub fn open(path: &Path, read_only: bool) -> std::io::Result<Self> {
        let disk = AtaDisk::open(path, read_only, "INNKEEP0001")?;
        let config = Descriptors::config_descriptor(
            &[
                Descriptors::interface(0, 2, 8, 6, 0x50), // mass storage, SCSI, bulk-only
                Descriptors::endpoint(0x80 | BULK_IN, 0x02, 512, 0),
                Descriptors::endpoint(BULK_OUT, 0x02, 512, 0),
            ],
            1,
            0x80,
            50,
        );
        Ok(Self {
            desc: Descriptors {
                device: Descriptors::device_descriptor(0x46F4, 0x0001, 0, 64),
                config,
                strings: vec![
                    "Innkeep".into(),
                    "Innkeep USB Disk".into(),
                    "INNKEEP0001".into(),
                ],
                configuration: 0,
            },
            disk,
            cd: None,
            phase: Phase::Command,
            tag: 0,
            expected: 0,
            moved: 0,
            failed: false,
            sense: NO_SENSE,
        })
    }

    /// A USB CD/DVD drive with the ISO image at `path` inserted.
    pub fn open_cdrom(path: &Path) -> std::io::Result<Self> {
        let mut dev = Self::open(path, true)?;
        dev.cd = Some(CdRom::open(path)?);
        dev.desc.strings[1] = "Innkeep USB CD-ROM".into();
        Ok(dev)
    }

    fn sectors(&self) -> u64 {
        self.disk.sectors()
    }

    /// Runs a command; `Ok(data)` for IN data (possibly empty), and for
    /// writes the phase is set directly.
    fn command(&mut self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        if let Some(cd) = &mut self.cd {
            let mut packet = [0u8; 12];
            packet.copy_from_slice(&cdb[..12]);
            return cd.command(&packet).map_err(|s| Sense {
                key: s.key,
                asc: s.asc,
            });
        }
        let be32 = |i: usize| u32::from_be_bytes([cdb[i], cdb[i + 1], cdb[i + 2], cdb[i + 3]]);
        let be16 = |i: usize| u16::from_be_bytes([cdb[i], cdb[i + 1]]);
        let be64 = |i: usize| u64::from_be_bytes(cdb[i..i + 8].try_into().expect("8 bytes"));
        match cdb[0] {
            0x00 | 0x1B | 0x1E | 0x35 | 0x91 | 0x2F => Ok(Vec::new()), // TUR, start/stop, lock, sync cache, verify
            0x03 => {
                let mut d = vec![0u8; 18];
                d[0] = 0x70;
                d[2] = self.sense.key;
                d[7] = 10;
                d[12] = self.sense.asc;
                self.sense = NO_SENSE;
                Ok(d)
            }
            0x12 => {
                if cdb[1] & 1 != 0 {
                    // Vital product data: just the list of pages (none but this).
                    return if cdb[2] == 0 {
                        Ok(vec![0, 0, 0, 1, 0])
                    } else {
                        Err(INVALID_FIELD)
                    };
                }
                let mut d = vec![0u8; 36];
                d[1] = 0x80; // removable
                d[2] = 0x05; // SPC-3
                d[3] = 0x02;
                d[4] = 31;
                d[8..16].copy_from_slice(b"Innkeep ");
                d[16..32].copy_from_slice(b"USB Disk        ");
                d[32..36].copy_from_slice(b"1.0 ");
                Ok(d)
            }
            0x1A | 0x5A => {
                // MODE SENSE: no pages, just the header with write protect.
                let wp = if self.disk.read_only() { 0x80 } else { 0 };
                Ok(if cdb[0] == 0x1A {
                    vec![3, 0, wp, 0]
                } else {
                    vec![0, 6, 0, wp, 0, 0, 0, 0]
                })
            }
            0x23 => {
                // READ FORMAT CAPACITIES (Windows asks).
                let mut d = vec![0, 0, 0, 8];
                d.extend_from_slice(
                    &(self.sectors().min(u64::from(u32::MAX)) as u32).to_be_bytes(),
                );
                d.extend_from_slice(&[0x02, 0, 0x02, 0x00]); // formatted, 512-byte blocks
                Ok(d)
            }
            0x25 => {
                let last = self.sectors().saturating_sub(1).min(u64::from(u32::MAX)) as u32;
                let mut d = last.to_be_bytes().to_vec();
                d.extend_from_slice(&(SECTOR as u32).to_be_bytes());
                Ok(d)
            }
            0x9E if cdb[1] & 0x1F == 0x10 => {
                let mut d = vec![0u8; 32];
                d[..8].copy_from_slice(&self.sectors().saturating_sub(1).to_be_bytes());
                d[8..12].copy_from_slice(&(SECTOR as u32).to_be_bytes());
                Ok(d)
            }
            0xA0 => Ok(vec![0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), // REPORT LUNS: LUN 0
            0x28 | 0x88 | 0xA8 => {
                let (lba, count) = match cdb[0] {
                    0x28 => (u64::from(be32(2)), u64::from(be16(7))),
                    0xA8 => (u64::from(be32(2)), u64::from(be32(6))),
                    _ => (be64(2), u64::from(be32(10))),
                };
                if lba + count > self.sectors() {
                    return Err(OUT_OF_RANGE);
                }
                if count as usize * SECTOR > MAX_TRANSFER {
                    return Err(INVALID_FIELD);
                }
                self.disk.read(lba, count).map_err(|_| MEDIUM_ERROR)
            }
            0x2A | 0x8A | 0xAA => {
                let (lba, count) = match cdb[0] {
                    0x2A => (u64::from(be32(2)), u64::from(be16(7))),
                    0xAA => (u64::from(be32(2)), u64::from(be32(6))),
                    _ => (be64(2), u64::from(be32(10))),
                };
                if self.disk.read_only() {
                    return Err(WRITE_PROTECTED);
                }
                if lba + count > self.sectors() {
                    return Err(OUT_OF_RANGE);
                }
                let bytes = count as usize * SECTOR;
                if bytes > MAX_TRANSFER || bytes != self.expected {
                    return Err(INVALID_FIELD);
                }
                if bytes > 0 {
                    self.phase = Phase::DataOut {
                        lba,
                        data: Vec::with_capacity(bytes),
                    };
                }
                Ok(Vec::new())
            }
            _ => Err(INVALID_OPCODE),
        }
    }

    fn fail(&mut self, sense: Sense) {
        self.sense = sense;
        self.failed = true;
    }

    fn take_command(&mut self, cbw: &[u8]) -> Transfer {
        if cbw.len() != 31 || u32::from_le_bytes(cbw[0..4].try_into().expect("4")) != CBW_SIGNATURE
        {
            return Transfer::Stall;
        }
        self.tag = u32::from_le_bytes(cbw[4..8].try_into().expect("4"));
        self.expected = u32::from_le_bytes(cbw[8..12].try_into().expect("4")) as usize;
        self.moved = 0;
        self.failed = false;
        let len = usize::from(cbw[14] & 0x1F).clamp(1, 16);
        let mut cdb = [0u8; 16];
        cdb[..len].copy_from_slice(&cbw[15..15 + len]);
        self.phase = Phase::Status;
        match self.command(&cdb) {
            Ok(data) if matches!(self.phase, Phase::DataOut { .. }) => drop(data),
            Ok(mut data) => {
                data.truncate(self.expected);
                if self.expected > 0 && cbw[12] & 0x80 != 0 {
                    self.phase = Phase::DataIn { data, sent: 0 };
                }
            }
            Err(sense) => {
                self.fail(sense);
                // The host still runs its data phase; answer it with nothing.
                if self.expected > 0 && cbw[12] & 0x80 != 0 {
                    self.phase = Phase::DataIn {
                        data: Vec::new(),
                        sent: 0,
                    };
                } else if self.expected > 0 {
                    self.phase = Phase::DataOut {
                        lba: u64::MAX,
                        data: Vec::new(),
                    };
                }
            }
        }
        Transfer::Done(cbw.len())
    }

    fn status(&mut self) -> [u8; 13] {
        let mut csw = [0u8; 13];
        csw[0..4].copy_from_slice(&CSW_SIGNATURE.to_le_bytes());
        csw[4..8].copy_from_slice(&self.tag.to_le_bytes());
        csw[8..12]
            .copy_from_slice(&(self.expected.saturating_sub(self.moved) as u32).to_le_bytes());
        csw[12] = u8::from(self.failed);
        self.phase = Phase::Command;
        csw
    }
}

impl UsbDevice for MassStorage {
    fn speed(&self) -> Speed {
        Speed::High
    }

    fn name(&self) -> String {
        if self.cd.is_some() {
            "USB CD-ROM".into()
        } else {
            "USB disk".into()
        }
    }

    fn reset(&mut self) {
        self.phase = Phase::Command;
    }

    fn control(&mut self, setup: &Setup, data: &mut Vec<u8>) -> Result<(), ()> {
        if let Some(r) = self.desc.standard(setup, data) {
            return r;
        }
        match (setup.kind(), setup.request) {
            (1, 0xFE) => {
                data.clear();
                data.push(0); // one LUN
                Ok(())
            }
            (1, 0xFF) => {
                self.phase = Phase::Command; // Bulk-Only Mass Storage Reset
                Ok(())
            }
            _ => Err(()),
        }
    }

    fn data_in(&mut self, ep: u8, buf: &mut [u8]) -> Transfer {
        if ep != BULK_IN {
            return Transfer::Stall;
        }
        match &mut self.phase {
            Phase::DataIn { data, sent } => {
                let n = (data.len() - *sent).min(buf.len());
                buf[..n].copy_from_slice(&data[*sent..*sent + n]);
                *sent += n;
                self.moved += n;
                // A short packet, or everything the host asked for, ends
                // the data phase.
                if *sent == data.len() || self.moved >= self.expected {
                    self.phase = Phase::Status;
                }
                Transfer::Done(n)
            }
            Phase::Status => {
                let csw = self.status();
                let n = csw.len().min(buf.len());
                buf[..n].copy_from_slice(&csw[..n]);
                Transfer::Done(n)
            }
            _ => Transfer::Stall,
        }
    }

    fn data_out(&mut self, ep: u8, bytes: &[u8]) -> Transfer {
        if ep != BULK_OUT {
            return Transfer::Stall;
        }
        match &mut self.phase {
            Phase::Command => self.take_command(bytes),
            Phase::DataOut { lba, data } => {
                let n = bytes.len().min(self.expected - self.moved);
                data.extend_from_slice(&bytes[..n]);
                self.moved += n;
                if self.moved >= self.expected {
                    let (lba, data) = (*lba, std::mem::take(data));
                    self.phase = Phase::Status;
                    if lba != u64::MAX {
                        if let Err(_e) = self.disk.write(lba, &data) {
                            self.fail(MEDIUM_ERROR);
                        }
                    }
                }
                Transfer::Done(bytes.len())
            }
            _ => Transfer::Stall,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cbw(tag: u32, len: u32, dir_in: bool, cdb: &[u8]) -> Vec<u8> {
        let mut c = vec![0u8; 31];
        c[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        c[4..8].copy_from_slice(&tag.to_le_bytes());
        c[8..12].copy_from_slice(&len.to_le_bytes());
        c[12] = if dir_in { 0x80 } else { 0 };
        c[14] = cdb.len() as u8;
        c[15..15 + cdb.len()].copy_from_slice(cdb);
        c
    }

    fn csw(dev: &mut MassStorage) -> (u32, u32, u8) {
        let mut b = [0u8; 13];
        assert_eq!(dev.data_in(BULK_IN, &mut b), Transfer::Done(13));
        assert_eq!(&b[0..4], &CSW_SIGNATURE.to_le_bytes());
        (
            u32::from_le_bytes(b[4..8].try_into().unwrap()),
            u32::from_le_bytes(b[8..12].try_into().unwrap()),
            b[12],
        )
    }

    #[test]
    fn reads_writes_and_reports_errors() {
        let dir = std::env::temp_dir().join(format!("innkeep-usbdisk-{}", std::process::id()));
        std::fs::write(&dir, vec![0u8; 64 * SECTOR]).unwrap();
        let mut dev = MassStorage::open(&dir, false).unwrap();

        // READ CAPACITY(10): last LBA 63, 512-byte blocks.
        dev.data_out(
            BULK_OUT,
            &cbw(1, 8, true, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        );
        let mut b = [0u8; 8];
        assert_eq!(dev.data_in(BULK_IN, &mut b), Transfer::Done(8));
        assert_eq!(b, [0, 0, 0, 63, 0, 0, 2, 0]);
        assert_eq!(csw(&mut dev), (1, 0, 0));

        // WRITE(10) two sectors at LBA 5, sent in pieces.
        let data: Vec<u8> = (0..2 * SECTOR).map(|i| i as u8).collect();
        dev.data_out(
            BULK_OUT,
            &cbw(2, 1024, false, &[0x2A, 0, 0, 0, 0, 5, 0, 0, 2, 0]),
        );
        dev.data_out(BULK_OUT, &data[..300]);
        dev.data_out(BULK_OUT, &data[300..]);
        assert_eq!(csw(&mut dev), (2, 0, 0));

        // READ(10) them back, the host reading in two transfers.
        dev.data_out(
            BULK_OUT,
            &cbw(3, 1024, true, &[0x28, 0, 0, 0, 0, 5, 0, 0, 2, 0]),
        );
        let mut back = vec![0u8; 1024];
        assert_eq!(dev.data_in(BULK_IN, &mut back[..512]), Transfer::Done(512));
        assert_eq!(dev.data_in(BULK_IN, &mut back[512..]), Transfer::Done(512));
        assert_eq!(back, data);
        assert_eq!(csw(&mut dev), (3, 0, 0));

        // Past the end: no data, failed status, then the sense says why.
        dev.data_out(
            BULK_OUT,
            &cbw(4, 512, true, &[0x28, 0, 0, 0, 0, 64, 0, 0, 1, 0]),
        );
        assert_eq!(dev.data_in(BULK_IN, &mut back[..512]), Transfer::Done(0));
        assert_eq!(csw(&mut dev), (4, 512, 1));
        dev.data_out(BULK_OUT, &cbw(5, 18, true, &[0x03, 0, 0, 0, 18, 0]));
        let mut s = [0u8; 18];
        assert_eq!(dev.data_in(BULK_IN, &mut s), Transfer::Done(18));
        assert_eq!((s[2], s[12]), (5, 0x21));
        assert_eq!(csw(&mut dev), (5, 0, 0));

        // An INQUIRY shorter than the host's buffer leaves a residue.
        dev.data_out(BULK_OUT, &cbw(6, 96, true, &[0x12, 0, 0, 0, 96, 0]));
        let mut q = [0u8; 96];
        assert_eq!(dev.data_in(BULK_IN, &mut q), Transfer::Done(36));
        assert_eq!(&q[8..15], b"Innkeep");
        assert_eq!(csw(&mut dev), (6, 60, 0));

        drop(dev);
        let on_disk = std::fs::read(&dir).unwrap();
        assert_eq!(&on_disk[5 * SECTOR..7 * SECTOR], &data[..]);
        std::fs::remove_file(&dir).unwrap();
    }
}
