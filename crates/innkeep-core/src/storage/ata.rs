// SPDX-License-Identifier: GPL-2.0-or-later
//! A SATA hard disk backed by a raw image file (512-byte sectors, 48-bit
//! addressing, no NCQ), and the IDENTIFY data for disks and ATAPI drives.
//! Every OS drives SATA disks without extra drivers, which matters for
//! installing Windows.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

pub const SECTOR: u64 = 512;

/// Writes `s` into IDENTIFY words as ATA strings (two characters per word,
/// first character in the high byte), padded with spaces.
fn put_string(words: &mut [u16; 256], first: usize, len_words: usize, s: &str) {
    let mut bytes: Vec<u8> = s.bytes().take(len_words * 2).collect();
    bytes.resize(len_words * 2, b' ');
    for i in 0..len_words {
        words[first + i] = u16::from_be_bytes([bytes[2 * i], bytes[2 * i + 1]]);
    }
}

fn to_bytes(words: &[u16; 256]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// IDENTIFY PACKET DEVICE data for a CD/DVD drive.
pub fn identify_packet(serial: &str) -> Vec<u8> {
    let mut w = [0u16; 256];
    w[0] = 0x85C0; // ATAPI, CD/DVD, removable, 12-byte packets
    put_string(&mut w, 10, 10, serial);
    put_string(&mut w, 23, 4, "1.0");
    put_string(&mut w, 27, 20, "Innkeep Virtual DVD-ROM");
    w[49] = 0x0300; // LBA, DMA
    w[53] = 0x0006; // words 64-70 and 88 valid
    w[63] = 0x0007; // multiword DMA 0-2
    w[64] = 0x0003; // PIO 3-4
    w[65..=68].fill(120);
    w[76] = 0x0006; // SATA gen 1 and 2
    w[80] = 0x00F0; // ATA/ATAPI-4 to -7
    w[82] = 0x4010; // NOP, PACKET
    w[83] = 0x4000;
    w[84] = 0x4000;
    w[85] = 0x4010;
    w[87] = 0x4000;
    w[88] = 0x203F; // UDMA 0-5, mode 5 selected
    to_bytes(&w)
}

pub struct AtaDisk {
    file: File,
    sectors: u64,
    read_only: bool,
    serial: String,
}

impl AtaDisk {
    pub fn open(path: &Path, read_only: bool, serial: &str) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let sectors = file.metadata()?.len() / SECTOR;
        Ok(Self {
            file,
            sectors,
            read_only,
            serial: serial.to_string(),
        })
    }

    pub fn sectors(&self) -> u64 {
        self.sectors
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// IDENTIFY DEVICE data.
    pub fn identify(&self) -> Vec<u8> {
        let mut w = [0u16; 256];
        let lba28 = self.sectors.min(0x0FFF_FFFF) as u32;
        w[0] = 0x0040; // fixed disk
        w[1] = 16383; // legacy geometry
        w[3] = 16;
        w[6] = 63;
        put_string(&mut w, 10, 10, &self.serial);
        put_string(&mut w, 23, 4, "1.0");
        put_string(&mut w, 27, 20, "Innkeep Virtual Disk");
        w[47] = 0x8010; // up to 16 sectors per READ MULTIPLE
        w[49] = 0x0300; // LBA, DMA
        w[53] = 0x0006;
        w[54] = 16383;
        w[55] = 16;
        w[56] = 63;
        w[59] = 0x0110; // multiple-sector setting 16
        w[60] = lba28 as u16;
        w[61] = (lba28 >> 16) as u16;
        w[63] = 0x0007;
        w[64] = 0x0003;
        w[65..=68].fill(120);
        w[76] = 0x0006; // SATA gen 1 and 2, no NCQ
        w[80] = 0x01F0; // ATA/ATAPI-4 to -8
        w[82] = 0x4020; // NOP, write cache
        w[83] = 0x7400; // LBA48, FLUSH CACHE (EXT)
        w[84] = 0x4000;
        w[85] = 0x4020; // write cache enabled
        w[86] = 0x3400;
        w[87] = 0x4000;
        w[88] = 0x203F;
        for (i, part) in (100..104).enumerate() {
            w[part] = (self.sectors >> (16 * i)) as u16;
        }
        w[106] = 0x4000; // 512-byte logical and physical sectors
        w[217] = 1; // not rotating (an SSD)
        to_bytes(&w)
    }

    /// Reads `count` sectors from `lba`.
    pub fn read(&self, lba: u64, count: u64) -> io::Result<Vec<u8>> {
        if lba + count > self.sectors {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut buf = vec![0u8; (count * SECTOR) as usize];
        crate::virtio::block::read_at(&self.file, &mut buf, lba * SECTOR)?;
        Ok(buf)
    }

    /// Writes whole sectors at `lba`.
    pub fn write(&self, lba: u64, data: &[u8]) -> io::Result<()> {
        let count = data.len() as u64 / SECTOR;
        if self.read_only || lba + count > self.sectors {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        crate::virtio::block::write_at(&self.file, data, lba * SECTOR)
    }

    pub fn flush(&self) -> io::Result<()> {
        if self.read_only {
            Ok(())
        } else {
            self.file.sync_data()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identify_strings_are_byte_swapped() {
        let id = identify_packet("SN1");
        // Word 27 holds "In": 'I' in the high byte.
        assert_eq!(&id[54..56], b"nI");
        assert_eq!(u16::from_le_bytes([id[0], id[1]]), 0x85C0);
    }

    #[test]
    fn disk_reports_its_size_and_round_trips_data() {
        let path = std::env::temp_dir().join(format!("innkeep-ata-{}.img", std::process::id()));
        std::fs::write(&path, vec![0u8; 1 << 20]).unwrap();
        let d = AtaDisk::open(&path, false, "SN").unwrap();
        let id = d.identify();
        let word = |i: usize| u16::from_le_bytes([id[2 * i], id[2 * i + 1]]);
        assert_eq!(word(60), 2048);
        assert_eq!(word(100), 2048);
        d.write(3, &[0xAB; 512]).unwrap();
        assert_eq!(d.read(3, 1).unwrap(), vec![0xAB; 512]);
        assert!(d.read(2048, 1).is_err());
        std::fs::remove_file(path).unwrap();
    }
}
