// SPDX-License-Identifier: GPL-2.0-or-later
//! ACPI tables for the ARM64 machine, laid out like QEMU's for its `virt`
//! board and handed to UEFI firmware through fw_cfg's table loader
//! (`etc/table-loader`, `etc/acpi/tables`, `etc/acpi/rsdp`). The firmware
//! places them in memory, fixes up the pointers and checksums, and installs
//! them; operating systems that want ACPI (Windows always, Linux when the
//! firmware offers it) then use them instead of the device tree.
//!
//! Tables: FADT (hardware-reduced, PSCI over HVC), DSDT (CPUs, the serial
//! port, fw_cfg, virtio-mmio devices, the PCIe host bridge with its
//! interrupt links), MADT (GICv2, its CPU interfaces and the GICv2m MSI
//! frame), GTDT (the generic timer), MCFG (ECAM) and SPCR (the console).

use innkeep_boot::acpi::aml::{self, resource as res};

use crate::pcie;

/// What the tables describe.
pub struct AcpiConfig {
    pub cpus: usize,
    /// (base, interrupt ID) of each virtio-mmio device.
    pub virtio_mmio: Vec<(u64, u32)>,
    /// Base of the TPM's CRB registers, if there is a TPM.
    pub tpm: Option<u64>,
    /// 2 or 3.
    pub gic_version: u8,
    /// The power button's event device: (register base, interrupt ID).
    pub ged: Option<(u64, u32)>,
}

const OEM_ID: &[u8; 6] = b"INNKEE";
const OEM_TABLE_ID: &[u8; 8] = b"INNKEEP ";

fn table(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
    let mut t = Vec::with_capacity(36 + body.len());
    t.extend_from_slice(signature);
    t.extend_from_slice(&((36 + body.len()) as u32).to_le_bytes());
    t.push(revision);
    t.push(0); // checksum: the loader computes it
    t.extend_from_slice(OEM_ID);
    t.extend_from_slice(OEM_TABLE_ID);
    t.extend_from_slice(&1u32.to_le_bytes()); // OEM revision
    t.extend_from_slice(b"INKP"); // creator ID
    t.extend_from_slice(&1u32.to_le_bytes()); // creator revision
    t.extend_from_slice(body);
    t
}

fn u32le(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

fn u64le(v: u64) -> [u8; 8] {
    v.to_le_bytes()
}

/// FADT (ACPI 6.3): hardware-reduced, PSCI compliant, PSCI calls over HVC.
/// X_DSDT (offset 140) is patched by the loader.
fn fadt() -> Vec<u8> {
    let mut b = vec![0u8; 276 - 36];
    let at = |off: usize| off - 36;
    // Flags: HW_REDUCED_ACPI (bit 20).
    b[at(112)..at(116)].copy_from_slice(&u32le(1 << 20));
    // ARM boot architecture flags: PSCI_COMPLIANT | PSCI_USE_HVC.
    b[at(129)..at(131)].copy_from_slice(&3u16.to_le_bytes());
    b[at(131)] = 3; // FADT minor version: ACPI 6.3
    b[at(268)..at(276)].copy_from_slice(b"INNKEEP\0"); // hypervisor vendor
    table(b"FACP", 6, &b)
}

/// MADT: a GICC per CPU and the GICD, then the GICv2m MSI frame (GICv2)
/// or the redistributors (GICv3).
fn madt(cpus: usize, version: u8) -> Vec<u8> {
    let v3 = version == 3;
    let mut b = Vec::new();
    b.extend_from_slice(&u32le(0)); // local interrupt controller address
    b.extend_from_slice(&u32le(0)); // flags
    for c in 0..cpus as u32 {
        let mut e = vec![0x0B, 80, 0, 0];
        e.extend_from_slice(&u32le(c)); // CPU interface number
        e.extend_from_slice(&u32le(c)); // ACPI processor UID
        e.extend_from_slice(&u32le(1)); // enabled
        e.extend_from_slice(&u32le(0)); // parking protocol version
        e.extend_from_slice(&u32le(0)); // performance interrupt
        e.extend_from_slice(&u64le(0)); // parked address
                                        // GICv3's CPU interface is system registers: no address.
        e.extend_from_slice(&u64le(if v3 { 0 } else { crate::GICC_BASE }));
        e.extend_from_slice(&u64le(0)); // GICV
        e.extend_from_slice(&u64le(0)); // GICH
        e.extend_from_slice(&u32le(0)); // VGIC maintenance interrupt
        e.extend_from_slice(&u64le(0)); // GICR
        e.extend_from_slice(&u64le(u64::from(c))); // MPIDR
        e.push(0); // power efficiency class
        e.push(0);
        e.extend_from_slice(&0u16.to_le_bytes()); // SPE overflow interrupt
        debug_assert_eq!(e.len(), 80);
        b.extend_from_slice(&e);
    }
    let mut d = vec![0x0C, 24, 0, 0];
    d.extend_from_slice(&u32le(0)); // GIC ID
    d.extend_from_slice(&u64le(crate::GICD_BASE));
    d.extend_from_slice(&u32le(0)); // system vector base
    d.push(version);
    d.extend_from_slice(&[0, 0, 0]);
    b.extend_from_slice(&d);
    if v3 {
        // GICR: one region holding every CPU's redistributor.
        let mut r = vec![0x0E, 16, 0, 0];
        r.extend_from_slice(&u64le(crate::GICR_BASE));
        r.extend_from_slice(&u32le((crate::gic::REDIST_STRIDE * cpus as u64) as u32));
        b.extend_from_slice(&r);
        // The ITS.
        let mut i = vec![0x0F, 20, 0, 0];
        i.extend_from_slice(&u32le(0)); // ITS ID
        i.extend_from_slice(&u64le(crate::ITS_BASE));
        i.extend_from_slice(&u32le(0));
        b.extend_from_slice(&i);
        return table(b"APIC", 5, &b);
    }
    let mut m = vec![0x0D, 24, 0, 0];
    m.extend_from_slice(&u32le(0)); // frame ID
    m.extend_from_slice(&u64le(crate::V2M_BASE));
    m.extend_from_slice(&u32le(1)); // the SPI base and count below apply
    m.extend_from_slice(&(crate::gic::V2M_SPIS as u16).to_le_bytes());
    m.extend_from_slice(&((32 + crate::gic::V2M_FIRST_SPI) as u16).to_le_bytes());
    b.extend_from_slice(&m);
    table(b"APIC", 5, &b)
}

/// GTDT: the generic timer's interrupts (level, active high, always on).
fn gtdt() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&u64le(u64::MAX)); // CntControlBase: none
    b.extend_from_slice(&u32le(0));
    for gsiv in [29u32, 30, 27, 26] {
        // Secure EL1, non-secure EL1, virtual, non-secure EL2.
        b.extend_from_slice(&u32le(gsiv));
        b.extend_from_slice(&u32le(1 << 2)); // always on
    }
    b.extend_from_slice(&u64le(u64::MAX)); // CntReadBase: none
    b.extend_from_slice(&u32le(0)); // no platform timers
    b.extend_from_slice(&u32le(0));
    table(b"GTDT", 2, &b)
}

/// MCFG: ECAM for bus 0.
fn mcfg() -> Vec<u8> {
    let mut b = vec![0u8; 8];
    b.extend_from_slice(&u64le(pcie::PCIE_ECAM_BASE));
    b.extend_from_slice(&0u16.to_le_bytes()); // segment
    b.push(0); // first bus
    b.push(((pcie::PCIE_ECAM_SIZE >> 20) - 1) as u8); // last bus
    b.extend_from_slice(&u32le(0));
    table(b"MCFG", 1, &b)
}

/// SPCR: the console is the PL011.
fn spcr() -> Vec<u8> {
    let mut b = Vec::new();
    b.push(3); // ARM PL011
    b.extend_from_slice(&[0, 0, 0]);
    // Generic address: memory space, 32-bit accesses.
    b.extend_from_slice(&[0, 32, 0, 3]);
    b.extend_from_slice(&u64le(crate::UART_BASE));
    b.push(8); // interrupt type: GIC
    b.push(0); // PC-AT IRQ
    b.extend_from_slice(&u32le(32 + crate::UART_SPI));
    b.push(7); // 115200 baud
    b.push(0); // no parity
    b.push(1); // 1 stop bit
    b.push(0); // no flow control
    b.push(0); // VT100
    b.push(0);
    b.extend_from_slice(&0xFFFFu16.to_le_bytes()); // not a PCI device
    b.extend_from_slice(&0xFFFFu16.to_le_bytes());
    b.extend_from_slice(&[0, 0, 0]);
    b.extend_from_slice(&u32le(0));
    b.push(0);
    b.extend_from_slice(&u32le(0));
    table(b"SPCR", 2, &b)
}

/// IORT (revision E.b, as QEMU writes it): the PCIe root complex's
/// requester IDs go, one to one, to the ITS as device IDs (GICv3).
fn iort() -> Vec<u8> {
    const NODES: u32 = 48; // after the header, node count and offsets
    let its_node = {
        let mut n = vec![0u8, 24, 0, 1]; // ITS group, length, revision 1
        n.extend_from_slice(&u32le(0)); // identifier
        n.extend_from_slice(&u32le(0)); // no ID mappings
        n.extend_from_slice(&u32le(0));
        n.extend_from_slice(&u32le(1)); // one ITS
        n.extend_from_slice(&u32le(0)); // its ID (as in the MADT)
        n
    };
    let rc = {
        let mut n = vec![2u8, 60, 0, 3]; // root complex, length, revision 3
        n.extend_from_slice(&u32le(1)); // identifier
        n.extend_from_slice(&u32le(1)); // one ID mapping
        n.extend_from_slice(&u32le(40)); // ... at offset 40
        n.extend_from_slice(&u32le(1)); // cache coherent
        n.push(0); // allocation hints
        n.extend_from_slice(&0u16.to_le_bytes());
        n.push(3); // memory access: coherent path, device attributes
        n.extend_from_slice(&u32le(0)); // no ATS
        n.extend_from_slice(&u32le(0)); // PCI segment 0
        n.push(64); // memory address size limit (bits)
        n.extend_from_slice(&0u16.to_le_bytes()); // PASID capabilities
        n.push(0);
        n.extend_from_slice(&u32le(0)); // flags
                                        // RIDs 0-0xFFFF -> device IDs 0-0xFFFF on the ITS group node.
        n.extend_from_slice(&u32le(0));
        n.extend_from_slice(&u32le(0xFFFF));
        n.extend_from_slice(&u32le(0));
        n.extend_from_slice(&u32le(NODES));
        n.extend_from_slice(&u32le(0));
        n
    };
    debug_assert_eq!((its_node.len(), rc.len()), (24, 60));
    let mut b = Vec::new();
    b.extend_from_slice(&u32le(2)); // nodes
    b.extend_from_slice(&u32le(NODES));
    b.extend_from_slice(&u32le(0));
    b.extend_from_slice(&its_node);
    b.extend_from_slice(&rc);
    table(b"IORT", 3, &b)
}

/// DBG2: the debug port, the PL011 (Windows on ARM expects one).
fn dbg2() -> Vec<u8> {
    let name = b"\\_SB.COM0\0";
    let mut b = Vec::new();
    b.extend_from_slice(&u32le(44)); // offset of the device information
    b.extend_from_slice(&u32le(1)); // one device
    let mut d = Vec::new();
    d.push(0); // revision
    d.extend_from_slice(&(22u16 + 12 + 4 + name.len() as u16).to_le_bytes());
    d.push(1); // one address register
    d.extend_from_slice(&(name.len() as u16).to_le_bytes());
    d.extend_from_slice(&38u16.to_le_bytes()); // namespace string offset
    d.extend_from_slice(&0u16.to_le_bytes()); // no OEM data
    d.extend_from_slice(&0u16.to_le_bytes());
    d.extend_from_slice(&0x8000u16.to_le_bytes()); // serial port
    d.extend_from_slice(&0x0003u16.to_le_bytes()); // ARM PL011
    d.extend_from_slice(&0u16.to_le_bytes());
    d.extend_from_slice(&22u16.to_le_bytes()); // address register offset
    d.extend_from_slice(&34u16.to_le_bytes()); // address size offset
    d.extend_from_slice(&[0, 32, 0, 3]); // memory, 32-bit accesses
    d.extend_from_slice(&u64le(crate::UART_BASE));
    d.extend_from_slice(&u32le(0x1000));
    d.extend_from_slice(name);
    b.extend_from_slice(&d);
    table(b"DBG2", 0, &b)
}

/// TPM2: a TPM 2.0 with the CRB start method, its control area at
/// `base + 0x40`.
fn tpm2(base: u64) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&0u16.to_le_bytes()); // platform class: client
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&u64le(base + 0x40));
    b.extend_from_slice(&u32le(7)); // start method: CRB
    b.extend_from_slice(&[0; 12]); // start-method parameters
    b.extend_from_slice(&u32le(0)); // no log area
    b.extend_from_slice(&u64le(0));
    table(b"TPM2", 4, &b)
}

fn crs(items: &[Vec<u8>]) -> Vec<u8> {
    let mut t: Vec<u8> = items.concat();
    t.extend(res::end_tag());
    aml::name_decl("_CRS", &aml::buffer(&t))
}

fn dsdt(config: &AcpiConfig) -> Vec<u8> {
    let mut sb = Vec::new();
    for c in 0..config.cpus {
        let mut d = aml::name_decl("_HID", &aml::string("ACPI0007"));
        d.extend(aml::name_decl("_UID", &aml::integer(c as u64)));
        sb.extend(aml::device(&format!("C{c:03X}"), &d));
    }

    let mut com = aml::name_decl("_HID", &aml::string("ARMH0011"));
    com.extend(aml::name_decl("_UID", &aml::integer(0)));
    com.extend(crs(&[
        res::memory32_fixed(crate::UART_BASE as u32, 0x1000),
        res::interrupt_level(32 + crate::UART_SPI),
    ]));
    sb.extend(aml::device("COM0", &com));

    if let Some((base, intid)) = config.ged {
        // Hardware-reduced ACPI has no fixed power button: the GED's
        // interrupt runs _EVT, which reads (and so clears) the event
        // register and notifies PWRB.
        let mut ged = aml::name_decl("_HID", &aml::string("ACPI0013"));
        ged.extend(aml::name_decl("_UID", &aml::integer(0)));
        ged.extend(crs(&[res::interrupt_level(intid)]));
        ged.extend(aml::op_region_memory("GDST", base, 1));
        ged.extend(aml::field_byte_acc("GDST", &[("GDAT", 8)]));
        let mut evt = aml::store(&aml::name("GDAT"), &[aml::LOCAL0]);
        evt.extend(aml::if_(
            &aml::and(&[aml::LOCAL0], &aml::integer(1)),
            &aml::notify("\\_SB.PWRB", 0x80),
        ));
        ged.extend(aml::method("_EVT", 1, &evt));
        sb.extend(aml::device("GED0", &ged));
        let mut pwrb = aml::name_decl("_HID", &aml::eisa_id("PNP0C0C"));
        pwrb.extend(aml::name_decl("_UID", &aml::integer(0)));
        sb.extend(aml::device("PWRB", &pwrb));
    }

    let mut fw = aml::name_decl("_HID", &aml::string("QEMU0002"));
    fw.extend(aml::name_decl("_STA", &aml::integer(0x0B)));
    fw.extend(aml::name_decl("_CCA", &aml::integer(1)));
    fw.extend(crs(&[res::memory32_fixed(crate::FW_CFG_BASE as u32, 0x18)]));
    sb.extend(aml::device("FWCF", &fw));

    for (n, (base, intid)) in config.virtio_mmio.iter().enumerate() {
        let mut v = aml::name_decl("_HID", &aml::string("LNRO0005"));
        v.extend(aml::name_decl("_UID", &aml::integer(n as u64)));
        v.extend(aml::name_decl("_CCA", &aml::integer(1)));
        v.extend(crs(&[
            res::memory32_fixed(*base as u32, crate::VIRTIO_STRIDE as u32),
            res::interrupt_level(*intid),
        ]));
        sb.extend(aml::device(&format!("VR{n:02X}"), &v));
    }

    // PCIe: INTA-INTD through four interrupt links (GIC SPIs are active
    // high, which a plain _PRT entry can't say).
    let mut pci = aml::name_decl("_HID", &aml::eisa_id("PNP0A08"));
    pci.extend(aml::name_decl("_CID", &aml::eisa_id("PNP0A03")));
    pci.extend(aml::name_decl("_SEG", &aml::integer(0)));
    pci.extend(aml::name_decl("_BBN", &aml::integer(0)));
    pci.extend(aml::name_decl("_UID", &aml::integer(0)));
    pci.extend(aml::name_decl("_CCA", &aml::integer(1)));
    let mut prt = Vec::new();
    for slot in 0..32u64 {
        for pin in 0..4u64 {
            let link = (slot + pin) % 4;
            prt.push(aml::package(&[
                aml::integer((slot << 16) | 0xFFFF),
                aml::integer(pin),
                aml::name(&format!("GSI{link}")),
                aml::integer(0),
            ]));
        }
    }
    pci.extend(aml::name_decl("_PRT", &aml::package(&prt)));
    pci.extend(crs(&[
        res::bus_numbers(0, ((pcie::PCIE_ECAM_SIZE >> 20) - 1) as u16),
        res::memory32(
            pcie::PCIE_MMIO_BASE as u32,
            (pcie::PCIE_MMIO_BASE + pcie::PCIE_MMIO_SIZE - 1) as u32,
        ),
    ]));
    // _OSC: grant whatever the OS asks for (no native hot plug, AER...).
    pci.extend(aml::method("_OSC", 4, &[0xA4, 0x6B])); // Return (Arg3)
    for link in 0..4u32 {
        let mut l = aml::name_decl("_HID", &aml::eisa_id("PNP0C0F"));
        l.extend(aml::name_decl("_UID", &aml::integer(u64::from(link))));
        let irq = [
            res::interrupt_level(32 + pcie::PCIE_FIRST_SPI + link),
            res::end_tag(),
        ]
        .concat();
        l.extend(aml::name_decl("_PRS", &aml::buffer(&irq)));
        l.extend(aml::name_decl("_CRS", &aml::buffer(&irq)));
        l.extend(aml::method("_SRS", 1, &[]));
        l.extend(aml::method("_DIS", 0, &[]));
        pci.extend(aml::device(&format!("GSI{link}"), &l));
    }
    sb.extend(aml::device("PCI0", &pci));

    if let Some(base) = config.tpm {
        let mut t = aml::name_decl("_HID", &aml::string("MSFT0101"));
        t.extend(aml::name_decl("_CID", &aml::string("MSFT0101")));
        t.extend(aml::name_decl("_UID", &aml::integer(0)));
        t.extend(aml::name_decl("_STA", &aml::integer(0x0F)));
        t.extend(crs(&[res::memory32_fixed(
            base as u32,
            innkeep_core::devices::TPM_CRB_SIZE as u32,
        )]));
        t.extend(aml::tpm_dsm());
        sb.extend(aml::device("TPM0", &t));
    }

    // The ECAM window, reserved from everything else.
    let mut r = aml::name_decl("_HID", &aml::eisa_id("PNP0C02"));
    r.extend(aml::name_decl("_UID", &aml::integer(1)));
    r.extend(crs(&[res::memory32_fixed(
        pcie::PCIE_ECAM_BASE as u32,
        pcie::PCIE_ECAM_SIZE as u32,
    )]));
    sb.extend(aml::device("RES0", &r));

    table(b"DSDT", 2, &aml::scope("\\_SB", &sb))
}

/// fw_cfg's table-loader script and the blobs it works on.
pub struct Blobs {
    pub tables: Vec<u8>,
    pub rsdp: Vec<u8>,
    pub loader: Vec<u8>,
}

const TABLES: &str = "etc/acpi/tables";
const RSDP: &str = "etc/acpi/rsdp";

fn name56(name: &str) -> [u8; 56] {
    let mut n = [0u8; 56];
    n[..name.len()].copy_from_slice(name.as_bytes());
    n
}

fn allocate(name: &str, align: u32, zone: u8) -> Vec<u8> {
    let mut c = u32le(1).to_vec();
    c.extend_from_slice(&name56(name));
    c.extend_from_slice(&u32le(align));
    c.push(zone);
    c.resize(128, 0);
    c
}

fn add_pointer(dest: &str, src: &str, offset: u32, size: u8) -> Vec<u8> {
    let mut c = u32le(2).to_vec();
    c.extend_from_slice(&name56(dest));
    c.extend_from_slice(&name56(src));
    c.extend_from_slice(&u32le(offset));
    c.push(size);
    c.resize(128, 0);
    c
}

fn add_checksum(file: &str, result: u32, start: u32, len: u32) -> Vec<u8> {
    let mut c = u32le(3).to_vec();
    c.extend_from_slice(&name56(file));
    c.extend_from_slice(&u32le(result));
    c.extend_from_slice(&u32le(start));
    c.extend_from_slice(&u32le(len));
    c.resize(128, 0);
    c
}

/// Builds the tables and the loader script.
pub fn build(config: &AcpiConfig) -> Blobs {
    let mut tables = Vec::new();
    let mut loader = Vec::new();
    loader.extend(allocate(TABLES, 64, 1));
    loader.extend(allocate(RSDP, 16, 2));
    let place = |tables: &mut Vec<u8>, t: Vec<u8>| -> usize {
        while tables.len() % 8 != 0 {
            tables.push(0);
        }
        let at = tables.len();
        tables.extend_from_slice(&t);
        at
    };
    let dsdt_at = place(&mut tables, dsdt(config));
    let fadt_at = place(&mut tables, fadt());
    // X_DSDT holds the DSDT's offset in the blob; the loader adds the
    // blob's address.
    tables[fadt_at + 140..fadt_at + 148].copy_from_slice(&u64le(dsdt_at as u64));
    loader.extend(add_pointer(TABLES, TABLES, (fadt_at + 140) as u32, 8));
    let mut others = vec![
        fadt_at,
        place(&mut tables, madt(config.cpus, config.gic_version)),
        place(&mut tables, gtdt()),
        place(&mut tables, mcfg()),
        place(&mut tables, spcr()),
        place(&mut tables, dbg2()),
    ];
    if config.gic_version == 3 {
        others.push(place(&mut tables, iort()));
    }
    if let Some(base) = config.tpm {
        others.push(place(&mut tables, tpm2(base)));
    }
    let mut xsdt_body = Vec::new();
    for &at in &others {
        xsdt_body.extend_from_slice(&u64le(at as u64));
    }
    let xsdt_at = place(&mut tables, table(b"XSDT", 1, &xsdt_body));
    for (i, _) in others.iter().enumerate() {
        loader.extend(add_pointer(
            TABLES,
            TABLES,
            (xsdt_at + 36 + 8 * i) as u32,
            8,
        ));
    }
    // Checksums, after the pointers are patched.
    for at in [dsdt_at, xsdt_at].iter().chain(others.iter()) {
        let len = u32::from_le_bytes(tables[at + 4..at + 8].try_into().expect("4"));
        loader.extend(add_checksum(TABLES, (at + 9) as u32, *at as u32, len));
    }

    let mut rsdp = Vec::new();
    rsdp.extend_from_slice(b"RSD PTR ");
    rsdp.push(0); // checksum
    rsdp.extend_from_slice(OEM_ID);
    rsdp.push(2); // revision
    rsdp.extend_from_slice(&u32le(0)); // RSDT: none
    rsdp.extend_from_slice(&u32le(36)); // length
    rsdp.extend_from_slice(&u64le(xsdt_at as u64));
    rsdp.push(0); // extended checksum
    rsdp.extend_from_slice(&[0, 0, 0]);
    loader.extend(add_pointer(RSDP, TABLES, 24, 8));
    loader.extend(add_checksum(RSDP, 8, 0, 20));
    loader.extend(add_checksum(RSDP, 32, 0, 36));
    Blobs {
        tables,
        rsdp,
        loader,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_have_their_lengths_and_the_loader_is_whole_commands() {
        let b = build(&AcpiConfig {
            cpus: 4,
            virtio_mmio: vec![(0x0a00_0000, 48)],
            tpm: None,
            gic_version: 2,
            ged: Some((crate::GED_BASE, 32 + crate::GED_SPI)),
        });
        assert_eq!(b.loader.len() % 128, 0);
        assert_eq!(&b.rsdp[..8], b"RSD PTR ");
        assert_eq!(b.rsdp.len(), 36);
        // Walk the blob: every table's length lands inside it.
        let mut at = 0;
        let mut sigs = Vec::new();
        while at + 36 <= b.tables.len() {
            let len = u32::from_le_bytes(b.tables[at + 4..at + 8].try_into().unwrap()) as usize;
            sigs.push(String::from_utf8_lossy(&b.tables[at..at + 4]).to_string());
            at = (at + len + 7) & !7;
        }
        assert_eq!(
            sigs,
            ["DSDT", "FACP", "APIC", "GTDT", "MCFG", "SPCR", "DBG2", "XSDT"]
        );
        assert_eq!(madt(4, 2).len(), 36 + 8 + 4 * 80 + 24 + 24);
        assert_eq!(madt(4, 3).len(), 36 + 8 + 4 * 80 + 24 + 16 + 20);
        assert_eq!(iort().len(), 48 + 24 + 60);
        assert_eq!(fadt().len(), 276);
        assert_eq!(spcr().len(), 80);
        assert_eq!(gtdt().len(), 96);
        assert_eq!(mcfg().len(), 60);
    }
}

#[cfg(test)]
mod dump {
    /// `INNKEEP_DUMP_ACPI=dir cargo test -p innkeep-arm64 dump_acpi`
    /// writes the tables for `iasl -d`.
    #[test]
    fn dump_acpi() {
        let Some(dir) = std::env::var_os("INNKEEP_DUMP_ACPI") else {
            return;
        };
        let b = super::build(&super::AcpiConfig {
            cpus: 2,
            virtio_mmio: vec![(0x0a00_0000, 48)],
            tpm: Some(0x0c00_0000),
            gic_version: std::env::var("INNKEEP_DUMP_GIC").map_or(2, |v| v.parse().unwrap_or(2)),
            ged: Some((crate::GED_BASE, 32 + crate::GED_SPI)),
        });
        let mut at = 0;
        while at + 36 <= b.tables.len() {
            let len = u32::from_le_bytes(b.tables[at + 4..at + 8].try_into().unwrap()) as usize;
            let sig = String::from_utf8_lossy(&b.tables[at..at + 4]).to_string();
            let mut t = b.tables[at..at + len].to_vec();
            let sum = t.iter().fold(0u8, |a, x| a.wrapping_add(*x));
            t[9] = t[9].wrapping_sub(sum);
            std::fs::write(std::path::Path::new(&dir).join(format!("{sig}.dat")), t).unwrap();
            at = (at + len + 7) & !7;
        }
    }
}
