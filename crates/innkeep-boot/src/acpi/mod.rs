// SPDX-License-Identifier: GPL-2.0-or-later
//! ACPI tables for a "hardware-reduced" PC (ACPI 6.x): no legacy PM1
//! registers or SCI; power-off and reset go through a small I/O device.
//!
//! - RSDP at 0xE0000, where operating systems scan for it
//! - XSDT, listing the tables below
//! - FADT: hardware-reduced flags, sleep and reset registers
//! - MADT: local APICs (one per CPU) and the IOAPIC
//! - DSDT: the PCI host bridge (resources and INTx routing), COM1, and `_S5`

pub mod aml;

use innkeep_core::GuestMemory;

use crate::linux::{BootError, Result};
use crate::mptable::{IOAPIC_ADDR, LAPIC_ADDR, MAX_CPUS};
use aml::resource;

/// Where the tables go (BIOS area, not RAM in the e820 map).
pub const ACPI_ADDR: u64 = 0xE_0000;
const ACPI_REGION: u64 = 0x1_0000;

/// The power-management device's ports: sleep control, sleep status, reset.
/// The same ports Cloud Hypervisor uses, which its OVMF build expects.
pub const ACPI_PM_PORT: u16 = 0x600;
pub const ACPI_PM_PORT_LEN: u16 = 8;
pub const SLEEP_CONTROL_OFFSET: u16 = 0;
pub const SLEEP_STATUS_OFFSET: u16 = 1;
pub const RESET_OFFSET: u16 = 0;
pub const RESET_VALUE: u8 = 1;
/// The `_S5` (soft off) sleep type the guest writes to sleep control.
pub const S5_SLEEP_TYPE: u8 = 5;

const OEM_ID: &[u8; 6] = b"INNKEP";
const OEM_TABLE_ID: &[u8; 8] = b"INNKEEP ";
const CREATOR_ID: &[u8; 4] = b"INKP";

/// What the DSDT describes besides the CPUs.
#[derive(Debug, Clone)]
pub struct AcpiConfig {
    pub cpus: u32,
    /// PCI host bridge with this BAR window (`None`: no PCI).
    pub pci_window: Option<(u32, u32)>,
    /// (PCI slot, GSI) for each slot's INTA#.
    pub pci_irqs: Vec<(u32, u32)>,
    /// PCIe memory-mapped configuration space (ECAM) base for bus 0.
    pub pci_ecam: Option<u64>,
    /// A TPM 2.0 with the CRB interface: (register base, size, control
    /// area address).
    pub tpm_crb: Option<(u64, u64, u64)>,
    /// A power button the host can press: a Generic Event Device raising
    /// this GSI, with its event register at `ACPI_PM_PORT + 4`.
    pub power_button_gsi: Option<u32>,
}

/// Offset of the Generic Event Device's event register in the PM ports.
pub const GED_EVENT_OFFSET: u16 = 4;

/// The TPM2 table: a PC client TPM using the CRB start method.
fn tpm2(control_area: u64) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&0u16.to_le_bytes()); // platform class: client
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&control_area.to_le_bytes());
    b.extend_from_slice(&7u32.to_le_bytes()); // start method: CRB
    b.extend_from_slice(&[0; 12]); // start-method parameters
    b.extend_from_slice(&0u32.to_le_bytes()); // log area length (none)
    b.extend_from_slice(&0u64.to_le_bytes()); // log area address
    table(b"TPM2", 4, &b)
}

fn checksum(bytes: &[u8]) -> u8 {
    0u8.wrapping_sub(bytes.iter().fold(0u8, |a, b| a.wrapping_add(*b)))
}

/// A table: 36-byte header + body, checksummed.
fn table(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
    let mut t = vec![0u8; 36];
    t[0..4].copy_from_slice(signature);
    t[4..8].copy_from_slice(&((36 + body.len()) as u32).to_le_bytes());
    t[8] = revision;
    t[10..16].copy_from_slice(OEM_ID);
    t[16..24].copy_from_slice(OEM_TABLE_ID);
    t[24..28].copy_from_slice(&1u32.to_le_bytes());
    t[28..32].copy_from_slice(CREATOR_ID);
    t[32..36].copy_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(body);
    t[9] = checksum(&t);
    t
}

/// A Generic Address Structure for a byte-wide I/O port.
fn gas_io(port: u16) -> [u8; 12] {
    let mut g = [0u8; 12];
    g[0] = 1; // system I/O
    g[1] = 8; // bit width
    g[3] = 1; // byte access
    g[4..12].copy_from_slice(&u64::from(port).to_le_bytes());
    g
}

fn fadt(dsdt_addr: u64) -> Vec<u8> {
    // ACPI 6.x FADT is 276 bytes; the body starts after the header.
    let mut b = vec![0u8; 276 - 36];
    let at = |off: usize| off - 36;
    b[at(40)..at(44)].copy_from_slice(&(dsdt_addr as u32).to_le_bytes());
    // IA-PC boot flags: legacy devices present, 8042 present, no VGA, no MSI
    // restrictions, no CMOS RTC problems.
    b[at(109)..at(111)].copy_from_slice(&0x0007u16.to_le_bytes());
    // Flags: WBINVD, power and sleep buttons are absent (control methods),
    // reset register supported, hardware-reduced ACPI.
    let flags: u32 = 1 | (1 << 4) | (1 << 5) | (1 << 10) | (1 << 20);
    b[at(112)..at(116)].copy_from_slice(&flags.to_le_bytes());
    b[at(116)..at(128)].copy_from_slice(&gas_io(ACPI_PM_PORT + RESET_OFFSET));
    b[at(128)] = RESET_VALUE;
    b[at(131)] = 3; // FADT minor version (6.3)
    b[at(140)..at(148)].copy_from_slice(&dsdt_addr.to_le_bytes());
    b[at(244)..at(256)].copy_from_slice(&gas_io(ACPI_PM_PORT + SLEEP_CONTROL_OFFSET));
    b[at(256)..at(268)].copy_from_slice(&gas_io(ACPI_PM_PORT + SLEEP_STATUS_OFFSET));
    b[at(268)..at(276)].copy_from_slice(b"INNKEEP ");
    table(b"FACP", 6, &b)
}

fn madt(cpus: u32) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&LAPIC_ADDR.to_le_bytes());
    b.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT: 8259 PICs present
    for id in 0..cpus {
        // Processor Local APIC: UID, APIC ID, flags = enabled.
        b.extend_from_slice(&[0, 8, id as u8, id as u8, 1, 0, 0, 0]);
    }
    // I/O APIC: ID (after the CPUs), address, GSI base 0.
    b.extend_from_slice(&[1, 12, cpus as u8, 0]);
    b.extend_from_slice(&IOAPIC_ADDR.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    // Local APIC NMI on LINT1 for every processor.
    b.extend_from_slice(&[4, 6, 0xFF, 0, 0, 1]);
    table(b"APIC", 5, &b)
}

/// MCFG: where PCIe configuration space is memory-mapped (segment 0, bus 0).
fn mcfg(base: u64) -> Vec<u8> {
    let mut b = vec![0u8; 8]; // reserved
    b.extend_from_slice(&base.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes()); // segment
    b.push(0); // first bus
    b.push(0); // last bus
    b.extend_from_slice(&[0; 4]);
    table(b"MCFG", 1, &b)
}

fn dsdt(config: &AcpiConfig) -> Vec<u8> {
    let mut sb = Vec::new();

    if let Some((min, max)) = config.pci_window {
        let mut crs = Vec::new();
        crs.extend(resource::bus_numbers(0, 0));
        crs.extend(resource::io(0xCF8, 8));
        crs.extend(resource::io_window(0x0000, 0x0CF7));
        crs.extend(resource::io_window(0x0D00, 0xFFFF));
        crs.extend(resource::memory32(min, max));
        crs.extend(resource::end_tag());

        let prt: Vec<Vec<u8>> = config
            .pci_irqs
            .iter()
            .map(|&(slot, gsi)| {
                aml::package(&[
                    aml::integer((u64::from(slot) << 16) | 0xFFFF),
                    aml::integer(0), // INTA#
                    aml::integer(0), // no link device: a GSI follows
                    aml::integer(u64::from(gsi)),
                ])
            })
            .collect();

        let mut pci = Vec::new();
        if config.pci_ecam.is_some() {
            pci.extend(aml::name_decl("_HID", &aml::eisa_id("PNP0A08")));
            pci.extend(aml::name_decl("_CID", &aml::eisa_id("PNP0A03")));
        } else {
            pci.extend(aml::name_decl("_HID", &aml::eisa_id("PNP0A03")));
        }
        pci.extend(aml::name_decl("_UID", &aml::integer(0)));
        pci.extend(aml::name_decl("_SEG", &aml::integer(0)));
        pci.extend(aml::name_decl("_BBN", &aml::integer(0)));
        pci.extend(aml::name_decl("_ADR", &aml::integer(0)));
        pci.extend(aml::name_decl("_CRS", &aml::buffer(&crs)));
        pci.extend(aml::name_decl("_PRT", &aml::package(&prt)));
        sb.extend(aml::device("PCI0", &pci));
    }

    let mut com_crs = resource::io(0x3F8, 8);
    com_crs.extend(resource::irq(4));
    com_crs.extend(resource::end_tag());
    let mut com = Vec::new();
    com.extend(aml::name_decl("_HID", &aml::eisa_id("PNP0501")));
    com.extend(aml::name_decl("_UID", &aml::integer(1)));
    com.extend(aml::name_decl("_CRS", &aml::buffer(&com_crs)));
    sb.extend(aml::device("COM1", &com));

    let mut kbd_crs = resource::io(0x60, 1);
    kbd_crs.extend(resource::io(0x64, 1));
    kbd_crs.extend(resource::irq(1));
    kbd_crs.extend(resource::end_tag());
    let mut kbd = Vec::new();
    kbd.extend(aml::name_decl("_HID", &aml::eisa_id("PNP0303")));
    kbd.extend(aml::name_decl("_CRS", &aml::buffer(&kbd_crs)));
    sb.extend(aml::device("KBD0", &kbd));

    if let Some((base, size, _)) = config.tpm_crb {
        let mut crs = resource::memory32_fixed(base as u32, size as u32);
        crs.extend(resource::end_tag());
        let mut tpm = Vec::new();
        tpm.extend(aml::name_decl("_HID", &aml::string("MSFT0101")));
        tpm.extend(aml::name_decl("_CID", &aml::string("MSFT0101")));
        tpm.extend(aml::name_decl("_UID", &aml::integer(1)));
        tpm.extend(aml::name_decl("_CRS", &aml::buffer(&crs)));
        tpm.extend(aml::tpm_dsm());
        sb.extend(aml::device("TPM0", &tpm));
    }

    if let Some(gsi) = config.power_button_gsi {
        // Hardware-reduced ACPI has no fixed power button: a GED interrupt
        // runs _EVT, which reads the event register and notifies PWRB.
        let mut crs = resource::interrupt_edge(gsi);
        crs.extend(resource::end_tag());
        let mut ged = Vec::new();
        ged.extend(aml::name_decl("_HID", &aml::string("ACPI0013")));
        ged.extend(aml::name_decl("_UID", &aml::integer(0)));
        ged.extend(aml::name_decl("_CRS", &aml::buffer(&crs)));
        ged.extend(aml::op_region_io(
            "GDST",
            ACPI_PM_PORT + GED_EVENT_OFFSET,
            1,
        ));
        ged.extend(aml::field_byte_acc("GDST", &[("GDAT", 8)]));
        let mut evt = aml::store(&aml::name("GDAT"), &[aml::LOCAL0]);
        evt.extend(aml::if_(
            &aml::and(&[aml::LOCAL0], &aml::integer(1)),
            &aml::notify("\\_SB.PWRB", 0x80),
        ));
        ged.extend(aml::method("_EVT", 1, &evt));
        sb.extend(aml::device("GED0", &ged));

        let mut pwrb = Vec::new();
        pwrb.extend(aml::name_decl("_HID", &aml::eisa_id("PNP0C0C")));
        pwrb.extend(aml::name_decl("_UID", &aml::integer(0)));
        sb.extend(aml::device("PWRB", &pwrb));
    }

    let mut body = aml::scope("\\_SB", &sb);
    body.extend(aml::name_decl(
        "\\_S5",
        &aml::package(&[
            aml::integer(u64::from(S5_SLEEP_TYPE)),
            aml::integer(0),
            aml::integer(0),
            aml::integer(0),
        ]),
    ));
    table(b"DSDT", 2, &body)
}

/// Writes all tables into the BIOS area and returns the RSDP's address.
pub fn write_acpi_tables(memory: &GuestMemory, config: &AcpiConfig) -> Result<u64> {
    if config.cpus == 0 || config.cpus > MAX_CPUS {
        return Err(BootError::NotEnoughMemory(format!(
            "{} CPUs requested; Innkeep supports 1 to {MAX_CPUS}",
            config.cpus
        )));
    }
    let rsdp_addr = ACPI_ADDR;
    let mut next = ACPI_ADDR + 64;
    let mut place = |bytes: &[u8]| -> Result<u64> {
        let addr = next;
        if addr + bytes.len() as u64 > ACPI_ADDR + ACPI_REGION {
            return Err(BootError::NotEnoughMemory("ACPI tables don't fit".into()));
        }
        memory.write(addr, bytes)?;
        next = (addr + bytes.len() as u64 + 15) & !15;
        Ok(addr)
    };

    let dsdt_addr = place(&dsdt(config))?;
    let fadt_addr = place(&fadt(dsdt_addr))?;
    let madt_addr = place(&madt(config.cpus))?;
    let mut xsdt_body = Vec::new();
    for a in [fadt_addr, madt_addr] {
        xsdt_body.extend_from_slice(&a.to_le_bytes());
    }
    if let Some(base) = config.pci_ecam {
        let mcfg_addr = place(&mcfg(base))?;
        xsdt_body.extend_from_slice(&mcfg_addr.to_le_bytes());
    }
    if let Some((_, _, control)) = config.tpm_crb {
        let tpm2_addr = place(&tpm2(control))?;
        xsdt_body.extend_from_slice(&tpm2_addr.to_le_bytes());
    }
    let xsdt_addr = place(&table(b"XSDT", 1, &xsdt_body))?;

    let mut rsdp = [0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(OEM_ID);
    rsdp[15] = 2; // ACPI 2.0+ (XSDT)
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&xsdt_addr.to_le_bytes());
    rsdp[8] = checksum(&rsdp[..20]);
    rsdp[32] = checksum(&rsdp);
    memory.write(rsdp_addr, &rsdp)?;
    Ok(rsdp_addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(b: &[u8]) -> u8 {
        b.iter().fold(0u8, |a, x| a.wrapping_add(*x))
    }

    fn read(mem: &GuestMemory, addr: u64, len: usize) -> Vec<u8> {
        let mut v = vec![0u8; len];
        mem.read(addr, &mut v).unwrap();
        v
    }

    fn read_table(mem: &GuestMemory, addr: u64) -> Vec<u8> {
        let hdr = read(mem, addr, 8);
        let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
        read(mem, addr, len)
    }

    #[test]
    fn tables_chain_and_checksum() {
        let mem = GuestMemory::new(2 << 20).unwrap();
        let cfg = AcpiConfig {
            cpus: 4,
            pci_window: Some((0xC000_0000, 0xCFFF_FFFF)),
            pci_irqs: (1..=8).map(|s| (s, 15 + s)).collect(),
            pci_ecam: Some(0xE800_0000),
            tpm_crb: Some((0xFED4_0000, 0x5000, 0xFED4_0040)),
            power_button_gsi: Some(9),
        };
        let rsdp_addr = write_acpi_tables(&mem, &cfg).unwrap();
        let rsdp = read(&mem, rsdp_addr, 36);
        assert_eq!(&rsdp[0..8], b"RSD PTR ");
        assert_eq!(sum(&rsdp[..20]), 0);
        assert_eq!(sum(&rsdp), 0);

        let xsdt_addr = u64::from_le_bytes(rsdp[24..32].try_into().unwrap());
        let xsdt = read_table(&mem, xsdt_addr);
        assert_eq!(&xsdt[0..4], b"XSDT");
        assert_eq!(sum(&xsdt), 0);
        let entries: Vec<u64> = xsdt[36..]
            .chunks(8)
            .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
            .collect();
        let tables: Vec<Vec<u8>> = entries.iter().map(|a| read_table(&mem, *a)).collect();
        let sigs: Vec<&[u8]> = tables.iter().map(|t| &t[0..4]).collect();
        assert_eq!(
            sigs,
            vec![&b"FACP"[..], &b"APIC"[..], &b"MCFG"[..], &b"TPM2"[..]]
        );
        assert_eq!(tables[3].len(), 76);
        assert_eq!(
            u64::from_le_bytes(tables[3][40..48].try_into().unwrap()),
            0xFED4_0040
        );
        assert_eq!(
            u64::from_le_bytes(tables[2][44..52].try_into().unwrap()),
            0xE800_0000
        );
        for t in &tables {
            assert_eq!(sum(t), 0, "{} checksum", String::from_utf8_lossy(&t[0..4]));
        }

        let fadt = &tables[0];
        assert_eq!(fadt.len(), 276);
        let flags = u32::from_le_bytes(fadt[112..116].try_into().unwrap());
        assert_ne!(flags & (1 << 20), 0, "hardware-reduced");
        let dsdt_addr = u64::from_le_bytes(fadt[140..148].try_into().unwrap());
        let dsdt = read_table(&mem, dsdt_addr);
        assert_eq!(&dsdt[0..4], b"DSDT");
        assert_eq!(sum(&dsdt), 0);
        for needle in [&b"PCI0"[..], b"_PRT", b"COM1", b"_S5_"] {
            assert!(dsdt.windows(4).any(|w| w == needle));
        }

        let madt = &tables[1];
        let lapics = madt[44..].windows(2).filter(|w| w == &[0, 8]).count();
        assert!(lapics >= 4);
    }

    #[test]
    fn works_without_pci() {
        let mem = GuestMemory::new(2 << 20).unwrap();
        let cfg = AcpiConfig {
            cpus: 1,
            pci_window: None,
            pci_irqs: vec![],
            pci_ecam: None,
            tpm_crb: None,
            power_button_gsi: None,
        };
        write_acpi_tables(&mem, &cfg).unwrap();
    }
}

/// Writes each table to `$INNKEEP_DUMP_ACPI/<SIG>.dat` for inspection with
/// `iasl -d`, e.g. `INNKEEP_DUMP_ACPI=/tmp/acpi cargo test -p innkeep-boot dump`.
#[cfg(test)]
#[test]
fn dump_tables_for_iasl() {
    let Ok(dir) = std::env::var("INNKEEP_DUMP_ACPI") else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = AcpiConfig {
        cpus: 2,
        pci_window: Some((0xC000_0000, 0xCFFF_FFFF)),
        pci_irqs: (1..=8).map(|s| (s, 15 + s)).collect(),
        pci_ecam: Some(0xE800_0000),
        tpm_crb: None,
        power_button_gsi: Some(9),
    };
    for (sig, t) in [
        ("DSDT", dsdt(&cfg)),
        ("FACP", fadt(0x1234_5000)),
        ("APIC", madt(cfg.cpus)),
    ] {
        std::fs::write(format!("{dir}/{sig}.dat"), t).unwrap();
    }
}
