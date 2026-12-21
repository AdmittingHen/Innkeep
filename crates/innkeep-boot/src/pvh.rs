// SPDX-License-Identifier: GPL-2.0-or-later
//! The PVH boot protocol (Xen's "direct boot" ABI, also used by Cloud
//! Hypervisor and QEMU): load an ELF image, find its 32-bit entry point in
//! a Xen ELF note, and start it in 32-bit protected mode with EBX pointing
//! at an `hvm_start_info` structure that lists RAM and the ACPI RSDP.
//!
//! This is how Innkeep loads UEFI firmware built for VMMs (OVMF's
//! `CLOUDHV.fd`).

use innkeep_core::{GuestMemory, Protected32Entry};

use crate::linux::{BootError, Result};

pub const START_INFO_ADDR: u64 = 0x6000;
pub const MEMMAP_ADDR: u64 = 0x7000;
const GDT_ADDR: u64 = 0x500;
const CODE_SELECTOR: u16 = 0x08;
const DATA_SELECTOR: u16 = 0x10;

const START_INFO_MAGIC: u32 = 0x336E_C578;
const XEN_ELFNOTE_PHYS32_ENTRY: u32 = 18;
const PT_LOAD: u32 = 1;
const PT_NOTE: u32 = 4;

pub const E820_RAM: u32 = 1;
pub const E820_RESERVED: u32 = 2;

/// One memory-map entry: (address, size, type).
pub type MemoryRegion = (u64, u64, u32);

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(d: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(d.get(o..o + 8)?.try_into().ok()?))
}

struct Segment {
    kind: u32,
    offset: u64,
    paddr: u64,
    filesz: u64,
    memsz: u64,
}

/// Program headers of an ELF32 or ELF64 little-endian image.
fn segments(image: &[u8]) -> Option<Vec<Segment>> {
    if image.get(0..4)? != b"\x7FELF" || image.get(5)? != &1 {
        return None;
    }
    let class64 = *image.get(4)? == 2;
    let (phoff, phentsize, phnum) = if class64 {
        (
            u64_at(image, 0x20)?,
            u16_at(image, 0x36)?,
            u16_at(image, 0x38)?,
        )
    } else {
        (
            u64::from(u32_at(image, 0x1C)?),
            u16_at(image, 0x2A)?,
            u16_at(image, 0x2C)?,
        )
    };
    let mut out = Vec::new();
    for i in 0..usize::from(phnum) {
        let o = phoff as usize + i * usize::from(phentsize);
        out.push(if class64 {
            Segment {
                kind: u32_at(image, o)?,
                offset: u64_at(image, o + 8)?,
                paddr: u64_at(image, o + 24)?,
                filesz: u64_at(image, o + 32)?,
                memsz: u64_at(image, o + 40)?,
            }
        } else {
            Segment {
                kind: u32_at(image, o)?,
                offset: u64::from(u32_at(image, o + 4)?),
                paddr: u64::from(u32_at(image, o + 12)?),
                filesz: u64::from(u32_at(image, o + 16)?),
                memsz: u64::from(u32_at(image, o + 20)?),
            }
        });
    }
    Some(out)
}

/// Finds the PVH 32-bit entry point in the image's ELF notes.
fn pvh_entry(image: &[u8], segs: &[Segment]) -> Option<u32> {
    for seg in segs.iter().filter(|s| s.kind == PT_NOTE) {
        let mut o = seg.offset as usize;
        let end = o + seg.filesz as usize;
        while o + 12 <= end {
            let namesz = u32_at(image, o)? as usize;
            let descsz = u32_at(image, o + 4)? as usize;
            let kind = u32_at(image, o + 8)?;
            let name_at = o + 12;
            let desc_at = name_at + ((namesz + 3) & !3);
            let name = image.get(name_at..name_at + namesz)?;
            if kind == XEN_ELFNOTE_PHYS32_ENTRY && name.starts_with(b"Xen") {
                return match descsz {
                    8 => u64_at(image, desc_at).map(|v| v as u32),
                    _ => u32_at(image, desc_at),
                };
            }
            o = desc_at + ((descsz + 3) & !3);
        }
    }
    None
}

/// What the loader put where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPvh {
    pub entry: Protected32Entry,
    /// Lowest and highest guest addresses the image occupies.
    pub image_range: (u64, u64),
}

/// Loads a PVH ELF `image`, writes `hvm_start_info` with `memory_map` and
/// `rsdp`, and returns the CPU state to start it with.
pub fn load_pvh(
    memory: &GuestMemory,
    image: &[u8],
    memory_map: &[MemoryRegion],
    rsdp: u64,
) -> Result<LoadedPvh> {
    let segs = segments(image).ok_or(BootError::NotBzImage("not a little-endian ELF image"))?;
    let eip = pvh_entry(image, &segs).ok_or(BootError::NotBzImage(
        "ELF image has no PVH entry point (Xen PHYS32_ENTRY note)",
    ))?;

    let mut lo = u64::MAX;
    let mut hi = 0;
    for seg in segs.iter().filter(|s| s.kind == PT_LOAD) {
        let data = image
            .get(seg.offset as usize..(seg.offset + seg.filesz) as usize)
            .ok_or(BootError::NotBzImage(
                "ELF segment runs past the end of the file",
            ))?;
        if seg.paddr + seg.memsz > memory.size() as u64 {
            return Err(BootError::NotEnoughMemory(format!(
                "the image needs memory up to {:#x}",
                seg.paddr + seg.memsz
            )));
        }
        memory.write(seg.paddr, data)?;
        if seg.memsz > seg.filesz {
            let zeros = vec![0u8; (seg.memsz - seg.filesz) as usize];
            memory.write(seg.paddr + seg.filesz, &zeros)?;
        }
        lo = lo.min(seg.paddr);
        hi = hi.max(seg.paddr + seg.memsz);
    }

    // Memory map: 24-byte entries (addr, size, type, reserved).
    for (i, &(addr, size, kind)) in memory_map.iter().enumerate() {
        let mut e = [0u8; 24];
        e[0..8].copy_from_slice(&addr.to_le_bytes());
        e[8..16].copy_from_slice(&size.to_le_bytes());
        e[16..20].copy_from_slice(&kind.to_le_bytes());
        memory.write(MEMMAP_ADDR + 24 * i as u64, &e)?;
    }

    let mut info = [0u8; 56];
    info[0..4].copy_from_slice(&START_INFO_MAGIC.to_le_bytes());
    info[4..8].copy_from_slice(&1u32.to_le_bytes()); // version 1 (has memmap)
    info[32..40].copy_from_slice(&rsdp.to_le_bytes());
    info[40..48].copy_from_slice(&MEMMAP_ADDR.to_le_bytes());
    info[48..52].copy_from_slice(&(memory_map.len() as u32).to_le_bytes());
    memory.write(START_INFO_ADDR, &info)?;

    // Flat 32-bit code and data descriptors.
    let gdt: [u64; 3] = [0, 0x00CF_9B00_0000_FFFF, 0x00CF_9300_0000_FFFF];
    for (i, d) in gdt.iter().enumerate() {
        memory.write(GDT_ADDR + 8 * i as u64, &d.to_le_bytes())?;
    }

    Ok(LoadedPvh {
        entry: Protected32Entry {
            eip,
            ebx: START_INFO_ADDR as u32,
            gdt_base: GDT_ADDR,
            gdt_limit: (gdt.len() * 8 - 1) as u16,
            code_selector: CODE_SELECTOR,
            data_selector: DATA_SELECTOR,
        },
        image_range: (lo, hi),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal ELF64 with one PT_LOAD and one PVH note.
    fn tiny_elf(entry: u32) -> Vec<u8> {
        let mut e = vec![0u8; 0x200];
        e[0..4].copy_from_slice(b"\x7FELF");
        e[4] = 2; // 64-bit
        e[5] = 1; // little endian
        e[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes()); // phoff
        e[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        e[0x38..0x3A].copy_from_slice(&2u16.to_le_bytes());
        // PT_LOAD: file 0x100.. (0x20 bytes) -> 0x10_0000, memsz 0x40.
        let ph = 0x40;
        e[ph..ph + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        e[ph + 8..ph + 16].copy_from_slice(&0x100u64.to_le_bytes());
        e[ph + 24..ph + 32].copy_from_slice(&0x10_0000u64.to_le_bytes());
        e[ph + 32..ph + 40].copy_from_slice(&0x20u64.to_le_bytes());
        e[ph + 40..ph + 48].copy_from_slice(&0x40u64.to_le_bytes());
        // PT_NOTE at file 0x180.
        let ph = 0x40 + 56;
        e[ph..ph + 4].copy_from_slice(&PT_NOTE.to_le_bytes());
        e[ph + 8..ph + 16].copy_from_slice(&0x180u64.to_le_bytes());
        e[ph + 32..ph + 40].copy_from_slice(&20u64.to_le_bytes());
        let n = 0x180;
        e[n..n + 4].copy_from_slice(&4u32.to_le_bytes());
        e[n + 4..n + 8].copy_from_slice(&4u32.to_le_bytes());
        e[n + 8..n + 12].copy_from_slice(&XEN_ELFNOTE_PHYS32_ENTRY.to_le_bytes());
        e[n + 12..n + 16].copy_from_slice(b"Xen\0");
        e[n + 16..n + 20].copy_from_slice(&entry.to_le_bytes());
        e[0x100..0x120].fill(0xCC);
        e
    }

    #[test]
    fn loads_segments_and_start_info() {
        let mem = GuestMemory::new(4 << 20).unwrap();
        mem.write(0x10_0030, &[0xEE; 16]).unwrap();
        let map = [(0, 0xA_0000, E820_RAM), (0x10_0000, 3 << 20, E820_RAM)];
        let loaded = load_pvh(&mem, &tiny_elf(0x10_0010), &map, 0xE_0000).unwrap();
        assert_eq!(loaded.entry.eip, 0x10_0010);
        assert_eq!(loaded.entry.ebx, START_INFO_ADDR as u32);
        assert_eq!(loaded.image_range, (0x10_0000, 0x10_0040));
        assert_eq!(mem.read_u8(0x10_001F).unwrap(), 0xCC);
        assert_eq!(mem.read_u8(0x10_0030).unwrap(), 0, "bss must be zeroed");

        let mut info = [0u8; 56];
        mem.read(START_INFO_ADDR, &mut info).unwrap();
        assert_eq!(
            u32::from_le_bytes(info[0..4].try_into().unwrap()),
            START_INFO_MAGIC
        );
        assert_eq!(
            u64::from_le_bytes(info[32..40].try_into().unwrap()),
            0xE_0000
        );
        assert_eq!(u32::from_le_bytes(info[48..52].try_into().unwrap()), 2);
        let mut e = [0u8; 24];
        mem.read(MEMMAP_ADDR + 24, &mut e).unwrap();
        assert_eq!(u64::from_le_bytes(e[0..8].try_into().unwrap()), 0x10_0000);
    }

    #[test]
    fn rejects_images_without_pvh_note() {
        let mem = GuestMemory::new(4 << 20).unwrap();
        let mut elf = tiny_elf(1);
        elf[0x180 + 8] = 1; // some other note type
        assert!(load_pvh(&mem, &elf, &[], 0).is_err());
        assert!(load_pvh(&mem, b"not an elf", &[], 0).is_err());
    }

    /// Loads a real CLOUDHV.fd when one is supplied, e.g.
    /// `INNKEEP_TEST_FIRMWARE=/tmp/CLOUDHV.fd cargo test -p innkeep-boot pvh`.
    #[test]
    fn loads_real_firmware_if_provided() {
        let Ok(path) = std::env::var("INNKEEP_TEST_FIRMWARE") else {
            return;
        };
        let image = std::fs::read(path).unwrap();
        let mem = GuestMemory::new(64 << 20).unwrap();
        let loaded = load_pvh(&mem, &image, &[(0x10_0000, 63 << 20, E820_RAM)], 0).unwrap();
        eprintln!("{loaded:#x?}");
        assert!(loaded.entry.eip as u64 >= loaded.image_range.0);
    }
}
