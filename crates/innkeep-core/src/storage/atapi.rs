// SPDX-License-Identifier: GPL-2.0-or-later
//! A read-only CD/DVD drive backed by an ISO image: the SCSI multimedia
//! (MMC) commands that firmware, Linux and Windows send to an ATAPI drive.
//! The transport (AHCI) hands each 12-byte command packet to
//! [`CdRom::command`] and moves the returned data to the guest.

use std::fs::File;
use std::io;
use std::path::Path;

/// CD/DVD block size.
pub const BLOCK: u64 = 2048;
/// Largest transfer in one command.
const MAX_TRANSFER: u64 = 16 << 20;

// Sense keys and codes.
const NOT_READY: u8 = 0x02;
const ILLEGAL_REQUEST: u8 = 0x05;
const UNIT_ATTENTION: u8 = 0x06;
const MEDIUM_ERROR: u8 = 0x03;

/// Why a command failed (SCSI sense data).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sense {
    pub key: u8,
    pub asc: u8,
    pub ascq: u8,
}

const INVALID_OPCODE: Sense = Sense {
    key: ILLEGAL_REQUEST,
    asc: 0x20,
    ascq: 0,
};
const INVALID_FIELD: Sense = Sense {
    key: ILLEGAL_REQUEST,
    asc: 0x24,
    ascq: 0,
};
const LBA_OUT_OF_RANGE: Sense = Sense {
    key: ILLEGAL_REQUEST,
    asc: 0x21,
    ascq: 0,
};
const NO_MEDIUM: Sense = Sense {
    key: NOT_READY,
    asc: 0x3A,
    ascq: 0,
};
const MEDIUM_CHANGED: Sense = Sense {
    key: UNIT_ATTENTION,
    asc: 0x28,
    ascq: 0,
};
const READ_ERROR: Sense = Sense {
    key: MEDIUM_ERROR,
    asc: 0x11,
    ascq: 0,
};

/// MMC profiles.
const PROFILE_CDROM: u16 = 0x0008;
const PROFILE_DVDROM: u16 = 0x0010;

pub struct CdRom {
    file: Option<File>,
    blocks: u64,
    sense: Option<Sense>,
    /// Report "medium may have changed" once before the first access, as a
    /// drive does after a disc is inserted.
    unit_attention: bool,
    /// The guest locked the tray (PREVENT MEDIUM REMOVAL).
    locked: bool,
}

fn be16(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}

fn be32(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

fn alloc_len16(cdb: &[u8], at: usize) -> usize {
    usize::from(u16::from_be_bytes([cdb[at], cdb[at + 1]]))
}

/// Logical block address to minutes/seconds/frames (with the 2-second pregap).
fn msf(lba: u64) -> [u8; 4] {
    let f = lba + 150;
    [0, (f / 4500) as u8, ((f / 75) % 60) as u8, (f % 75) as u8]
}

impl CdRom {
    /// A drive with the ISO image at `path` inserted.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self::with_file(Some(file), len))
    }

    /// An empty drive.
    pub fn empty() -> Self {
        Self::with_file(None, 0)
    }

    fn with_file(file: Option<File>, len: u64) -> Self {
        let present = file.is_some();
        Self {
            file,
            blocks: len.div_ceil(BLOCK),
            sense: None,
            unit_attention: present,
            locked: false,
        }
    }

    pub fn has_medium(&self) -> bool {
        self.file.is_some()
    }

    fn profile(&self) -> u16 {
        // Anything bigger than a CD is reported as a DVD.
        if self.blocks * BLOCK > 900 << 20 {
            PROFILE_DVDROM
        } else {
            PROFILE_CDROM
        }
    }

    /// Runs one command packet. Returns the data for the guest (already
    /// cut to the allocation length) or the failure, which is kept for
    /// REQUEST SENSE.
    pub fn command(&mut self, cdb: &[u8; 12]) -> Result<Vec<u8>, Sense> {
        let result = self.run(cdb);
        match &result {
            Ok(_) => {
                if cdb[0] != 0x03 {
                    self.sense = None;
                }
            }
            Err(s) => self.sense = Some(*s),
        }
        result
    }

    fn need_medium(&mut self) -> Result<(), Sense> {
        if self.file.is_none() {
            return Err(NO_MEDIUM);
        }
        if std::mem::take(&mut self.unit_attention) {
            return Err(MEDIUM_CHANGED);
        }
        Ok(())
    }

    fn run(&mut self, cdb: &[u8; 12]) -> Result<Vec<u8>, Sense> {
        match cdb[0] {
            // TEST UNIT READY
            0x00 => self.need_medium().map(|_| Vec::new()),
            // REQUEST SENSE
            0x03 => {
                let s = self.sense.take().unwrap_or(Sense {
                    key: 0,
                    asc: 0,
                    ascq: 0,
                });
                let mut d = vec![0u8; 18];
                d[0] = 0x70;
                d[2] = s.key;
                d[7] = 10;
                d[12] = s.asc;
                d[13] = s.ascq;
                d.truncate(usize::from(cdb[4]));
                Ok(d)
            }
            // INQUIRY
            0x12 => {
                if cdb[1] & 0x01 != 0 {
                    // Vital product data pages: only the list of pages.
                    if cdb[2] != 0 {
                        return Err(INVALID_FIELD);
                    }
                    let mut d = vec![0x05, 0x00, 0x00, 1, 0x00];
                    d.truncate(alloc_len16(cdb, 3));
                    return Ok(d);
                }
                let mut d = vec![0u8; 36];
                d[0] = 0x05; // CD/DVD device
                d[1] = 0x80; // removable
                d[2] = 0x05; // SPC-3
                d[3] = 0x32; // response format 2, ACA no
                d[4] = 31;
                d[8..16].copy_from_slice(b"Innkeep ");
                d[16..32].copy_from_slice(b"Virtual DVD-ROM ");
                d[32..36].copy_from_slice(b"1.0 ");
                d.truncate(alloc_len16(cdb, 3));
                Ok(d)
            }
            // START STOP UNIT (eject/load), SET CD SPEED, SEEK, VERIFY
            0x1B | 0xBB | 0x2B | 0x2F => Ok(Vec::new()),
            // PREVENT ALLOW MEDIUM REMOVAL
            0x1E => {
                self.locked = cdb[4] & 0x01 != 0;
                Ok(Vec::new())
            }
            // READ CAPACITY(10)
            0x25 => {
                self.need_medium()?;
                let last = self.blocks.saturating_sub(1).min(u64::from(u32::MAX)) as u32;
                let mut d = be32(last).to_vec();
                d.extend(be32(BLOCK as u32));
                Ok(d)
            }
            // READ(10), READ(12)
            0x28 | 0xA8 => {
                self.need_medium()?;
                let lba = u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
                let count = if cdb[0] == 0x28 {
                    u64::from(u16::from_be_bytes([cdb[7], cdb[8]]))
                } else {
                    u64::from(u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]]))
                };
                self.read(lba, count)
            }
            // READ TOC/PMA/ATIP
            0x43 => {
                self.need_medium()?;
                self.read_toc(cdb)
            }
            // GET CONFIGURATION
            0x46 => {
                let profile = if self.has_medium() { self.profile() } else { 0 };
                let mut d = Vec::new();
                d.extend(be32(0)); // length, filled in below
                d.extend([0, 0]);
                d.extend(be16(profile));
                // Feature 0: profile list (DVD-ROM and CD-ROM).
                d.extend(be16(0x0000));
                d.push(0x03); // persistent, current
                d.push(8);
                for p in [PROFILE_DVDROM, PROFILE_CDROM] {
                    d.extend(be16(p));
                    d.push(u8::from(p == profile));
                    d.push(0);
                }
                // Feature 1: core (ATAPI interface).
                d.extend(be16(0x0001));
                d.extend([0x0B, 8]);
                d.extend(be32(2)); // ATAPI
                d.extend([0x01, 0, 0, 0]);
                // Feature 3: removable medium (tray, lockable, ejectable).
                d.extend(be16(0x0003));
                d.extend([0x03, 4]);
                d.extend([0x29 | (u8::from(self.locked) << 1), 0, 0, 0]);
                let len = (d.len() - 4) as u32;
                d[0..4].copy_from_slice(&be32(len));
                d.truncate(alloc_len16(cdb, 7));
                Ok(d)
            }
            // GET EVENT STATUS NOTIFICATION
            0x4A => {
                if cdb[1] & 0x01 == 0 {
                    // Asynchronous mode isn't supported.
                    return Err(INVALID_FIELD);
                }
                let mut d = Vec::new();
                if cdb[4] & 0x10 != 0 {
                    // Media class: no change; is a disc in?
                    d.extend(be16(6));
                    d.push(0x04);
                    d.push(0x10);
                    d.extend([0, if self.has_medium() { 0x02 } else { 0 }, 0, 0]);
                } else {
                    d.extend(be16(2));
                    d.push(0x80); // no event available
                    d.push(0x10);
                }
                d.truncate(alloc_len16(cdb, 7));
                Ok(d)
            }
            // READ DISC INFORMATION
            0x51 => {
                self.need_medium()?;
                let mut d = vec![0u8; 34];
                d[0..2].copy_from_slice(&be16(32));
                d[2] = 0x0E; // complete disc, last session complete
                d[3] = 1; // first track
                d[4] = 1; // sessions
                d[5] = 1; // first track in last session
                d[6] = 1; // last track in last session
                d.truncate(alloc_len16(cdb, 7));
                Ok(d)
            }
            // MODE SENSE(6), MODE SENSE(10)
            0x1A | 0x5A => self.mode_sense(cdb),
            // MECHANISM STATUS
            0xBD => {
                let mut d = vec![0u8; 8];
                d.truncate(alloc_len16(cdb, 8));
                Ok(d)
            }
            _ => Err(INVALID_OPCODE),
        }
    }

    fn read(&mut self, lba: u64, count: u64) -> Result<Vec<u8>, Sense> {
        if lba + count > self.blocks {
            return Err(LBA_OUT_OF_RANGE);
        }
        if count * BLOCK > MAX_TRANSFER {
            return Err(INVALID_FIELD);
        }
        let file = self.file.as_ref().ok_or(NO_MEDIUM)?;
        let mut d = vec![0u8; (count * BLOCK) as usize];
        // The last block of an image whose size isn't a multiple of 2048
        // reads short; the rest stays zero.
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let start = lba * BLOCK;
        let avail = len.saturating_sub(start).min(d.len() as u64) as usize;
        crate::disk::read_at(file, &mut d[..avail], start).map_err(|_| READ_ERROR)?;
        Ok(d)
    }

    fn read_toc(&self, cdb: &[u8; 12]) -> Result<Vec<u8>, Sense> {
        let use_msf = cdb[1] & 0x02 != 0;
        let format = match cdb[2] & 0x0F {
            0 => cdb[9] >> 6, // old drives put the format here
            f => f,
        };
        let addr = |lba: u64| if use_msf { msf(lba) } else { be32(lba as u32) };
        let mut d = vec![0, 0];
        match format {
            0 => {
                d.extend([1, 1]);
                // Track 1 (data), then the lead-out.
                if cdb[6] <= 1 {
                    d.extend([0, 0x14, 1, 0]);
                    d.extend(addr(0));
                }
                d.extend([0, 0x14, 0xAA, 0]);
                d.extend(addr(self.blocks));
            }
            1 => {
                // Session information: one session starting at track 1.
                d.extend([1, 1, 0, 0x14, 1, 0]);
                d.extend(addr(0));
            }
            _ => return Err(INVALID_FIELD),
        }
        let len = (d.len() - 2) as u16;
        d[0..2].copy_from_slice(&be16(len));
        d.truncate(alloc_len16(cdb, 7));
        Ok(d)
    }

    fn mode_sense(&self, cdb: &[u8; 12]) -> Result<Vec<u8>, Sense> {
        let page = cdb[2] & 0x3F;
        let mut pages = Vec::new();
        if page == 0x2A || page == 0x3F {
            // CD/DVD capabilities and mechanical status.
            pages.extend([
                0x2A,
                0x14, // page, length
                0x3B,
                0x00, // reads CD-R, CD-RW, method 2, DVD-ROM; writes nothing
                0x71,
                0x63, // audio, composite, digital ports, multisession, mode 2, CD-DA
                0x29 | (u8::from(self.locked) << 1), // tray, lock, eject
                0x00,
            ]);
            pages.extend(be16(2822)); // max speed (16x), obsolete
            pages.extend(be16(256)); // volume levels
            pages.extend(be16(512)); // buffer size (KiB)
            pages.extend(be16(2822)); // current speed, obsolete
            pages.extend([0, 0, 0, 0, 0, 0]);
        } else if page != 0x01 && page != 0x0D && page != 0x0E {
            return Err(INVALID_FIELD);
        }
        let medium = if self.has_medium() { 0x70 } else { 0x71 };
        let d = if cdb[0] == 0x1A {
            let mut d = vec![(3 + pages.len()) as u8, medium, 0, 0];
            d.extend(pages);
            d.truncate(usize::from(cdb[4]));
            d
        } else {
            let mut d = be16((6 + pages.len()) as u16).to_vec();
            d.extend([medium, 0, 0, 0, 0, 0]);
            d.extend(pages);
            d.truncate(alloc_len16(cdb, 7));
            d
        };
        Ok(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cd(blocks: u64) -> (CdRom, std::path::PathBuf) {
        // Tests run in parallel: each gets its own image file.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "innkeep-cd-{}-{n}-{blocks}.iso",
            std::process::id()
        ));
        let mut data = vec![0u8; (blocks * BLOCK) as usize];
        for b in 0..blocks {
            data[(b * BLOCK) as usize] = b as u8;
        }
        std::fs::write(&path, data).unwrap();
        (CdRom::open(&path).unwrap(), path)
    }

    fn cdb(bytes: &[u8]) -> [u8; 12] {
        let mut c = [0u8; 12];
        c[..bytes.len()].copy_from_slice(bytes);
        c
    }

    #[test]
    fn first_access_reports_new_disc_then_works() {
        let (mut d, path) = cd(20);
        assert_eq!(d.command(&cdb(&[0x00])), Err(MEDIUM_CHANGED));
        let sense = d.command(&cdb(&[0x03, 0, 0, 0, 18])).unwrap();
        assert_eq!((sense[2], sense[12]), (UNIT_ATTENTION, 0x28));
        assert_eq!(d.command(&cdb(&[0x00])), Ok(vec![]));
        let cap = d.command(&cdb(&[0x25])).unwrap();
        assert_eq!(cap, vec![0, 0, 0, 19, 0, 0, 8, 0]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reads_blocks() {
        let (mut d, path) = cd(20);
        let _ = d.command(&cdb(&[0x00]));
        let data = d.command(&cdb(&[0x28, 0, 0, 0, 0, 5, 0, 0, 2])).unwrap();
        assert_eq!(data.len(), 4096);
        assert_eq!((data[0], data[2048]), (5, 6));
        assert_eq!(
            d.command(&cdb(&[0x28, 0, 0, 0, 0, 19, 0, 0, 2])),
            Err(LBA_OUT_OF_RANGE)
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn inquiry_and_toc() {
        let (mut d, path) = cd(300);
        let inq = d.command(&cdb(&[0x12, 0, 0, 0, 36])).unwrap();
        assert_eq!(inq[0], 0x05);
        assert_eq!(&inq[16..31], b"Virtual DVD-ROM");
        let _ = d.command(&cdb(&[0x00]));
        let toc = d.command(&cdb(&[0x43, 0, 0, 0, 0, 0, 0, 0, 100])).unwrap();
        assert_eq!(toc.len(), 20);
        assert_eq!(&toc[16..20], &[0, 0, 1, 44]); // lead-out at block 300
        let toc_msf = d
            .command(&cdb(&[0x43, 0x02, 0, 0, 0, 0, 0, 0, 100]))
            .unwrap();
        assert_eq!(&toc_msf[8..12], &[0, 0, 2, 0]); // 00:02:00
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn unknown_commands_fail_cleanly() {
        let mut d = CdRom::empty();
        assert_eq!(d.command(&cdb(&[0xFF])), Err(INVALID_OPCODE));
        assert_eq!(d.command(&cdb(&[0x00])), Err(NO_MEDIUM));
        let events = d.command(&cdb(&[0x4A, 1, 0, 0, 0x10, 0, 0, 0, 8])).unwrap();
        assert_eq!(events, vec![0, 6, 4, 0x10, 0, 0, 0, 0]);
    }
}
