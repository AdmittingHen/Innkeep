// SPDX-License-Identifier: GPL-2.0-or-later
//! The Linux x86-64 boot protocol (Documentation/arch/x86/boot.rst).
//!
//! Guest memory layout the loader builds:
//!
//! | Address      | Contents                                         |
//! |--------------|--------------------------------------------------|
//! | `0x0500`     | GDT (null, null, 64-bit code `0x10`, data `0x18`) |
//! | `0x7000`     | `boot_params` ("zero page")                      |
//! | `0x8FF0`     | initial stack pointer                            |
//! | `0x9000`     | PML4                                             |
//! | `0xA000`     | PDPT                                             |
//! | `0xB000`-    | 4 page directories: identity map of the first 4 GiB with 2 MiB pages |
//! | `0x20000`    | kernel command line                              |
//! | `0x100000`+  | protected-mode kernel (or its preferred address) |
//! | top of RAM   | initramfs                                        |

use innkeep_core::{GuestMemory, Long64Entry};
use thiserror::Error;

pub const GDT_ADDR: u64 = 0x500;
pub const ZERO_PAGE_ADDR: u64 = 0x7000;
pub const STACK_TOP: u64 = 0x8FF0;
pub const PML4_ADDR: u64 = 0x9000;
pub const PDPT_ADDR: u64 = 0xA000;
pub const PD_ADDR: u64 = 0xB000;
pub const CMDLINE_ADDR: u64 = 0x2_0000;
pub const HIGH_MEMORY_START: u64 = 0x10_0000;

/// Identity-mapped gigabytes (one page directory each).
const IDENTITY_MAP_GIB: u64 = 4;
/// Start of the legacy hole (EBDA, VGA, BIOS) below 1 MiB.
const EBDA_START: u64 = 0x9_FC00;

pub const BOOT_CS: u16 = 0x10;
pub const BOOT_DS: u16 = 0x18;

// Offsets in the bzImage file, which are the same offsets in `boot_params`
// because the setup header is copied to the zero page as-is.
const OFF_SETUP_SECTS: usize = 0x1F1;
const OFF_JUMP: usize = 0x200;
const OFF_HEADER_MAGIC: usize = 0x202;
const OFF_VERSION: usize = 0x206;
const OFF_KERNEL_VERSION: usize = 0x20E;
const OFF_TYPE_OF_LOADER: usize = 0x210;
const OFF_LOADFLAGS: usize = 0x211;
const OFF_RAMDISK_IMAGE: usize = 0x218;
const OFF_RAMDISK_SIZE: usize = 0x21C;
const OFF_HEAP_END_PTR: usize = 0x224;
const OFF_CMD_LINE_PTR: usize = 0x228;
const OFF_INITRD_ADDR_MAX: usize = 0x22C;
const OFF_XLOADFLAGS: usize = 0x236;
const OFF_CMDLINE_SIZE: usize = 0x238;
const OFF_PREF_ADDRESS: usize = 0x258;
const OFF_INIT_SIZE: usize = 0x260;
const OFF_VID_MODE: usize = 0x1FA;
const BP_ACPI_RSDP_ADDR: u64 = 0x070;
const BP_E820_ENTRIES: u64 = 0x1E8;
const BP_E820_TABLE: u64 = 0x2D0;
const E820_MAX_ENTRIES: usize = 128;

const HEADER_MAGIC: &[u8; 4] = b"HdrS";
/// 2.12: first version with `xloadflags` describing the 64-bit entry point.
const MIN_PROTOCOL: u16 = 0x020C;
const XLF_KERNEL_64: u16 = 1 << 0;
const LOADFLAG_CAN_USE_HEAP: u8 = 0x80;
const LOADER_UNDEFINED: u8 = 0xFF;
const E820_RAM: u32 = 1;
const VIDEO_MODE_NORMAL: u16 = 0xFFFF;

#[derive(Debug, Error)]
pub enum BootError {
    #[error("not a Linux bzImage: {0}")]
    NotBzImage(&'static str),
    #[error("kernel boot protocol {0}.{1:02} is too old (need 2.12 or newer)")]
    ProtocolTooOld(u8, u8),
    #[error("this kernel has no 64-bit entry point (xloadflags.XLF_KERNEL_64 not set)")]
    No64BitEntry,
    #[error("kernel command line is {len} bytes; this kernel accepts at most {max}")]
    CmdlineTooLong { len: usize, max: usize },
    #[error("not enough guest memory: {0}")]
    NotEnoughMemory(String),
    #[error(transparent)]
    Memory(#[from] innkeep_core::Error),
}

pub type Result<T> = std::result::Result<T, BootError>;

/// The parts of a bzImage setup header the loader needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxImage<'a> {
    pub protocol: u16,
    /// The `kernel_version` string, e.g. "6.8.0-31-generic (buildd@...) #31".
    pub version: Option<String>,
    /// The header bytes to copy into `boot_params` at offset 0x1F1.
    setup_header: &'a [u8],
    /// The 64-bit kernel, loaded at `load_address`.
    payload: &'a [u8],
    pub pref_address: u64,
    pub init_size: u64,
    pub initrd_addr_max: u64,
    pub cmdline_size: u64,
}

fn u16_at(d: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([d[off], d[off + 1]])
}

fn u32_at(d: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(d[off..off + 4].try_into().expect("4 bytes"))
}

fn u64_at(d: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(d[off..off + 8].try_into().expect("8 bytes"))
}

impl<'a> LinuxImage<'a> {
    /// Parses and validates a bzImage.
    pub fn parse(kernel: &'a [u8]) -> Result<Self> {
        if kernel.len() < 0x400 {
            return Err(BootError::NotBzImage("file is too small"));
        }
        if &kernel[OFF_HEADER_MAGIC..OFF_HEADER_MAGIC + 4] != HEADER_MAGIC {
            return Err(BootError::NotBzImage("missing \"HdrS\" setup header magic"));
        }
        let protocol = u16_at(kernel, OFF_VERSION);
        if protocol < MIN_PROTOCOL {
            return Err(BootError::ProtocolTooOld(
                (protocol >> 8) as u8,
                protocol as u8,
            ));
        }
        if u16_at(kernel, OFF_XLOADFLAGS) & XLF_KERNEL_64 == 0 {
            return Err(BootError::No64BitEntry);
        }

        let header_end = OFF_JUMP + 2 + usize::from(kernel[OFF_JUMP + 1]);
        let setup_sects = match kernel[OFF_SETUP_SECTS] {
            0 => 4,
            n => usize::from(n),
        };
        let setup_size = (setup_sects + 1) * 512;
        if header_end > setup_size || setup_size >= kernel.len() {
            return Err(BootError::NotBzImage("setup header sizes are inconsistent"));
        }

        let version = {
            let ptr = usize::from(u16_at(kernel, OFF_KERNEL_VERSION));
            let start = ptr + OFF_JUMP;
            (ptr != 0 && start < setup_size).then(|| {
                let bytes = &kernel[start..setup_size];
                let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                String::from_utf8_lossy(&bytes[..end]).into_owned()
            })
        };

        Ok(Self {
            protocol,
            version,
            setup_header: &kernel[OFF_SETUP_SECTS..header_end],
            payload: &kernel[setup_size..],
            pref_address: u64_at(kernel, OFF_PREF_ADDRESS),
            init_size: u64::from(u32_at(kernel, OFF_INIT_SIZE)),
            initrd_addr_max: u64::from(u32_at(kernel, OFF_INITRD_ADDR_MAX)),
            cmdline_size: u64::from(u32_at(kernel, OFF_CMDLINE_SIZE)),
        })
    }
}

/// What the loader put where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedLinux {
    pub entry: Long64Entry,
    pub kernel_address: u64,
    pub initrd: Option<(u64, u64)>,
    pub version: Option<String>,
}

/// Loads `kernel` (a bzImage), an optional `initrd` and `cmdline` into
/// `memory` and returns the CPU state to start the kernel with.
pub fn load_linux(
    memory: &GuestMemory,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
) -> Result<LoadedLinux> {
    let image = LinuxImage::parse(kernel)?;
    // RAM below 4 GiB, where the kernel and initramfs go.
    let ram_end = memory.low_end();

    // Command line, NUL-terminated.
    let max_cmdline = (image.cmdline_size as usize).min(4095);
    if cmdline.len() > max_cmdline {
        return Err(BootError::CmdlineTooLong {
            len: cmdline.len(),
            max: max_cmdline,
        });
    }
    let mut cmd = cmdline.as_bytes().to_vec();
    cmd.push(0);
    memory.write(CMDLINE_ADDR, &cmd)?;

    // Kernel: at its preferred address if it fits (where it will decompress
    // anyway), otherwise at 1 MiB; relocatable kernels move themselves.
    let needed = image.init_size.max(image.payload.len() as u64);
    let kernel_address =
        if image.pref_address >= HIGH_MEMORY_START && image.pref_address + needed <= ram_end {
            image.pref_address
        } else {
            HIGH_MEMORY_START
        };
    let kernel_end = kernel_address + needed;
    if kernel_end > ram_end {
        return Err(BootError::NotEnoughMemory(format!(
            "the kernel needs {} MiB from {:#x}, but the guest has {} MiB",
            needed >> 20,
            kernel_address,
            ram_end >> 20
        )));
    }
    memory.write(kernel_address, image.payload)?;

    // Initramfs: as high as allowed, page aligned, clear of the kernel.
    let initrd_range = match initrd {
        None => None,
        Some(data) => {
            let limit = ram_end
                .min(image.initrd_addr_max.saturating_add(1))
                .min(1 << 32);
            let size = data.len() as u64;
            let start = limit.checked_sub(size).map(|a| a & !0xFFF);
            match start {
                Some(start) if start >= kernel_end => {
                    memory.write(start, data)?;
                    Some((start, size))
                }
                _ => {
                    return Err(BootError::NotEnoughMemory(format!(
                        "no room for a {} MiB initramfs above the kernel; add guest memory",
                        size >> 20
                    )))
                }
            }
        }
    };

    write_boot_params(memory, &image, initrd_range)?;
    write_gdt(memory)?;
    write_page_tables(memory)?;

    Ok(LoadedLinux {
        entry: Long64Entry {
            // The 64-bit entry point is 0x200 bytes into the protected-mode kernel.
            rip: kernel_address + 0x200,
            rsp: STACK_TOP,
            rsi: ZERO_PAGE_ADDR,
            cr3: PML4_ADDR,
            gdt_base: GDT_ADDR,
            gdt_limit: (4 * 8 - 1) as u16,
            code_selector: BOOT_CS,
            data_selector: BOOT_DS,
        },
        kernel_address,
        initrd: initrd_range,
        version: image.version,
    })
}

/// Tells the kernel where the ACPI RSDP is (`boot_params.acpi_rsdp_addr`),
/// so it doesn't have to scan the BIOS area for it.
pub fn set_rsdp(memory: &GuestMemory, rsdp: u64) -> Result<()> {
    memory.write(ZERO_PAGE_ADDR + BP_ACPI_RSDP_ADDR, &rsdp.to_le_bytes())?;
    Ok(())
}

fn write_boot_params(
    memory: &GuestMemory,
    image: &LinuxImage<'_>,
    initrd: Option<(u64, u64)>,
) -> Result<()> {
    let mut bp = vec![0u8; 4096];
    bp[OFF_SETUP_SECTS..OFF_SETUP_SECTS + image.setup_header.len()]
        .copy_from_slice(image.setup_header);

    bp[OFF_TYPE_OF_LOADER] = LOADER_UNDEFINED;
    bp[OFF_LOADFLAGS] |= LOADFLAG_CAN_USE_HEAP;
    bp[OFF_VID_MODE..OFF_VID_MODE + 2].copy_from_slice(&VIDEO_MODE_NORMAL.to_le_bytes());
    // Heap end, relative to the real-mode setup code (0xE000 is the usual value).
    bp[OFF_HEAP_END_PTR..OFF_HEAP_END_PTR + 2].copy_from_slice(&0xFE00u16.to_le_bytes());
    bp[OFF_CMD_LINE_PTR..OFF_CMD_LINE_PTR + 4]
        .copy_from_slice(&(CMDLINE_ADDR as u32).to_le_bytes());
    if let Some((start, size)) = initrd {
        bp[OFF_RAMDISK_IMAGE..OFF_RAMDISK_IMAGE + 4].copy_from_slice(&(start as u32).to_le_bytes());
        bp[OFF_RAMDISK_SIZE..OFF_RAMDISK_SIZE + 4].copy_from_slice(&(size as u32).to_le_bytes());
    }

    // Memory map: low RAM below the EBDA, then from 1 MiB up, then any
    // RAM above 4 GiB.
    let mut entries = vec![
        (0, EBDA_START, E820_RAM),
        (
            HIGH_MEMORY_START,
            memory.low_end() - HIGH_MEMORY_START,
            E820_RAM,
        ),
    ];
    for r in memory.regions().iter().skip(1) {
        entries.push((r.guest_addr, r.size as u64, E820_RAM));
    }
    debug_assert!(entries.len() <= E820_MAX_ENTRIES);
    bp[BP_E820_ENTRIES as usize] = entries.len() as u8;
    for (i, (addr, size, kind)) in entries.iter().enumerate() {
        let off = BP_E820_TABLE as usize + i * 20;
        bp[off..off + 8].copy_from_slice(&addr.to_le_bytes());
        bp[off + 8..off + 16].copy_from_slice(&size.to_le_bytes());
        bp[off + 16..off + 20].copy_from_slice(&kind.to_le_bytes());
    }

    memory.write(ZERO_PAGE_ADDR, &bp)?;
    Ok(())
}

fn write_gdt(memory: &GuestMemory) -> Result<()> {
    // Flat descriptors. The boot protocol wants __BOOT_CS = 0x10 and
    // __BOOT_DS = 0x18, so entries 0 and 1 are null.
    let gdt: [u64; 4] = [
        0,
        0,
        0x00AF_9B00_0000_FFFF, // 0x10: 64-bit code, present, DPL 0, execute/read
        0x00CF_9300_0000_FFFF, // 0x18: data, present, DPL 0, read/write
    ];
    for (i, desc) in gdt.iter().enumerate() {
        memory.write(GDT_ADDR + i as u64 * 8, &desc.to_le_bytes())?;
    }
    Ok(())
}

fn write_page_tables(memory: &GuestMemory) -> Result<()> {
    const PRESENT_RW: u64 = 0x3;
    const HUGE_2M: u64 = 0x80;
    memory.write(PML4_ADDR, &(PDPT_ADDR | PRESENT_RW).to_le_bytes())?;
    for gib in 0..IDENTITY_MAP_GIB {
        let pd = PD_ADDR + gib * 0x1000;
        memory.write(PDPT_ADDR + gib * 8, &(pd | PRESENT_RW).to_le_bytes())?;
        let mut table = vec![0u8; 4096];
        for (i, entry) in table.chunks_exact_mut(8).enumerate() {
            let phys = (gib << 30) | ((i as u64) << 21);
            entry.copy_from_slice(&(phys | PRESENT_RW | HUGE_2M).to_le_bytes());
        }
        memory.write(pd, &table)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a minimal fake bzImage: 4 setup sectors + `payload`.
    fn fake_bzimage(payload: &[u8], protocol: u16, xloadflags: u16) -> Vec<u8> {
        let mut k = vec![0u8; 5 * 512];
        k[OFF_SETUP_SECTS] = 4;
        k[OFF_JUMP] = 0xEB;
        k[OFF_JUMP + 1] = 0x66; // header runs to 0x268
        k[OFF_HEADER_MAGIC..OFF_HEADER_MAGIC + 4].copy_from_slice(HEADER_MAGIC);
        k[OFF_VERSION..OFF_VERSION + 2].copy_from_slice(&protocol.to_le_bytes());
        k[OFF_XLOADFLAGS..OFF_XLOADFLAGS + 2].copy_from_slice(&xloadflags.to_le_bytes());
        k[OFF_INITRD_ADDR_MAX..OFF_INITRD_ADDR_MAX + 4]
            .copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        k[OFF_CMDLINE_SIZE..OFF_CMDLINE_SIZE + 4].copy_from_slice(&2047u32.to_le_bytes());
        k[OFF_PREF_ADDRESS..OFF_PREF_ADDRESS + 8].copy_from_slice(&0x100_0000u64.to_le_bytes());
        k[OFF_INIT_SIZE..OFF_INIT_SIZE + 4].copy_from_slice(&0x40_0000u32.to_le_bytes());
        // kernel_version string at 0x300 (pointer is relative to 0x200).
        k[OFF_KERNEL_VERSION..OFF_KERNEL_VERSION + 2].copy_from_slice(&0x100u16.to_le_bytes());
        k[0x300..0x30B].copy_from_slice(b"6.9.0-test\0");
        k.extend_from_slice(payload);
        k
    }

    fn read_u32(mem: &GuestMemory, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        mem.read(addr, &mut b).unwrap();
        u32::from_le_bytes(b)
    }

    fn read_u64(mem: &GuestMemory, addr: u64) -> u64 {
        let mut b = [0u8; 8];
        mem.read(addr, &mut b).unwrap();
        u64::from_le_bytes(b)
    }

    #[test]
    fn loads_kernel_initrd_cmdline_and_tables() {
        let mem = GuestMemory::new(64 << 20).unwrap();
        let kernel = fake_bzimage(b"KERNELCODE", 0x020F, XLF_KERNEL_64);
        let initrd = vec![0xAB; 10_000];
        let loaded = load_linux(&mem, &kernel, Some(&initrd), "console=ttyS0").unwrap();

        // Kernel at its preferred 16 MiB address, entry 0x200 in.
        assert_eq!(loaded.kernel_address, 0x100_0000);
        assert_eq!(loaded.entry.rip, 0x100_0200);
        let mut code = [0u8; 10];
        mem.read(0x100_0000, &mut code).unwrap();
        assert_eq!(&code, b"KERNELCODE");
        assert_eq!(loaded.version.as_deref(), Some("6.9.0-test"));

        // Initrd page-aligned at the top of RAM.
        let (start, size) = loaded.initrd.unwrap();
        assert_eq!(start % 4096, 0);
        assert!(start + size <= 64 << 20 && start + size > (64 << 20) - 4096);
        assert_eq!(mem.read_u8(start).unwrap(), 0xAB);

        // boot_params fields.
        let zp = ZERO_PAGE_ADDR;
        assert_eq!(
            read_u32(&mem, zp + OFF_HEADER_MAGIC as u64),
            u32::from_le_bytes(*HEADER_MAGIC)
        );
        assert_eq!(
            mem.read_u8(zp + OFF_TYPE_OF_LOADER as u64).unwrap(),
            LOADER_UNDEFINED
        );
        assert_eq!(
            read_u32(&mem, zp + OFF_CMD_LINE_PTR as u64),
            CMDLINE_ADDR as u32
        );
        assert_eq!(read_u32(&mem, zp + OFF_RAMDISK_IMAGE as u64), start as u32);
        assert_eq!(read_u32(&mem, zp + OFF_RAMDISK_SIZE as u64), 10_000);
        assert_eq!(mem.read_u8(zp + BP_E820_ENTRIES).unwrap(), 2);
        assert_eq!(read_u64(&mem, zp + BP_E820_TABLE + 20), HIGH_MEMORY_START);
        assert_eq!(
            read_u64(&mem, zp + BP_E820_TABLE + 28),
            (64 << 20) - HIGH_MEMORY_START
        );

        // Command line.
        let mut cmd = [0u8; 14];
        mem.read(CMDLINE_ADDR, &mut cmd).unwrap();
        assert_eq!(&cmd, b"console=ttyS0\0");

        // Page tables identity-map 0x4060_0000 (GiB 1, 2 MiB page 3).
        assert_eq!(read_u64(&mem, PML4_ADDR) & !0xFFF, PDPT_ADDR);
        let pd1 = read_u64(&mem, PDPT_ADDR + 8) & !0xFFF;
        assert_eq!(read_u64(&mem, pd1 + 3 * 8) & !0xFFF, 0x4060_0000);

        // GDT selectors as the boot protocol requires.
        assert_eq!(
            read_u64(&mem, GDT_ADDR + u64::from(BOOT_CS)),
            0x00AF_9B00_0000_FFFF
        );
        assert_eq!(
            read_u64(&mem, GDT_ADDR + u64::from(BOOT_DS)),
            0x00CF_9300_0000_FFFF
        );
    }

    #[test]
    fn falls_back_to_one_mib_when_preferred_address_does_not_fit() {
        let mem = GuestMemory::new(16 << 20).unwrap();
        let kernel = fake_bzimage(b"K", 0x020F, XLF_KERNEL_64);
        let loaded = load_linux(&mem, &kernel, None, "").unwrap();
        assert_eq!(loaded.kernel_address, HIGH_MEMORY_START);
    }

    #[test]
    fn rejects_bad_images() {
        let mem = GuestMemory::new(64 << 20).unwrap();
        assert!(matches!(
            load_linux(&mem, &[0u8; 4096], None, ""),
            Err(BootError::NotBzImage(_))
        ));
        let old = fake_bzimage(b"K", 0x0206, XLF_KERNEL_64);
        assert!(matches!(
            load_linux(&mem, &old, None, ""),
            Err(BootError::ProtocolTooOld(2, 6))
        ));
        let no64 = fake_bzimage(b"K", 0x020F, 0);
        assert!(matches!(
            load_linux(&mem, &no64, None, ""),
            Err(BootError::No64BitEntry)
        ));
        let ok = fake_bzimage(b"K", 0x020F, XLF_KERNEL_64);
        let long = "x".repeat(3000);
        assert!(matches!(
            load_linux(&mem, &ok, None, &long),
            Err(BootError::CmdlineTooLong { .. })
        ));
    }

    #[test]
    fn rejects_initrd_that_does_not_fit() {
        let mem = GuestMemory::new(24 << 20).unwrap();
        let kernel = fake_bzimage(b"K", 0x020F, XLF_KERNEL_64);
        let initrd = vec![0u8; 20 << 20];
        assert!(matches!(
            load_linux(&mem, &kernel, Some(&initrd), ""),
            Err(BootError::NotEnoughMemory(_))
        ));
    }

    /// Parses a real kernel when one is supplied, e.g.
    /// `INNKEEP_TEST_KERNEL=/boot/vmlinuz cargo test -p innkeep-boot`.
    #[test]
    fn parses_real_kernel_if_provided() {
        let Ok(path) = std::env::var("INNKEEP_TEST_KERNEL") else {
            return;
        };
        let data = std::fs::read(path).unwrap();
        let image = LinuxImage::parse(&data).unwrap();
        assert!(image.protocol >= MIN_PROTOCOL);
        assert!(image.version.is_some());
        let mem = GuestMemory::new(512 << 20).unwrap();
        let loaded = load_linux(&mem, &data, Some(&[1, 2, 3]), "console=ttyS0").unwrap();
        eprintln!("{loaded:#x?}");
    }
}
