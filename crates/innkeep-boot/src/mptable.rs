// SPDX-License-Identifier: GPL-2.0-or-later
//! The Intel MultiProcessor Specification 1.4 table, which tells the guest
//! how many CPUs it has and how ISA interrupts reach the IOAPIC. Linux
//! reads it when ACPI is off. (ACPI tables replace it with UEFI firmware.)
//!
//! The table lives in the BIOS area at 0xF0000, which the e820 map doesn't
//! report as RAM, so the guest leaves it alone.

use innkeep_core::GuestMemory;

use crate::linux::{BootError, Result};

/// Where Linux scans for the floating pointer (BIOS ROM area).
pub const MPTABLE_ADDR: u64 = 0xF_0000;
pub const MAX_CPUS: u32 = 64;
pub const IOAPIC_ADDR: u32 = 0xFEC0_0000;
pub const LAPIC_ADDR: u32 = 0xFEE0_0000;
const IOAPIC_PINS: u8 = 24;

const APIC_VERSION: u8 = 0x14;
const IOAPIC_VERSION: u8 = 0x11;
const SPEC_REV: u8 = 4;

const ENTRY_PROCESSOR: u8 = 0;
const ENTRY_BUS: u8 = 1;
const ENTRY_IOAPIC: u8 = 2;
const ENTRY_IO_INTERRUPT: u8 = 3;
const ENTRY_LOCAL_INTERRUPT: u8 = 4;

const INT_TYPE_INT: u8 = 0;
const INT_TYPE_NMI: u8 = 1;
const INT_TYPE_EXTINT: u8 = 3;

/// Interrupt flags: active high, level triggered (PCI INTx as KVM delivers it).
const FLAGS_PCI_INTX: u16 = 0x0D;
/// PCI slots 1-8 send INTA# to IOAPIC pins 16-23.
const PCI_FIRST_PIN: u8 = 16;
const PCI_SLOTS: u8 = 8;

const CPU_ENABLED: u8 = 1;
const CPU_BSP: u8 = 2;

fn checksum(bytes: &[u8]) -> u8 {
    0u8.wrapping_sub(bytes.iter().fold(0u8, |a, b| a.wrapping_add(*b)))
}

/// Builds the configuration table entries.
fn entries(cpus: u32, pci: bool) -> (Vec<u8>, u16) {
    let mut e = Vec::new();
    let mut count = 0u16;
    for id in 0..cpus {
        let mut p = [0u8; 20];
        p[0] = ENTRY_PROCESSOR;
        p[1] = id as u8;
        p[2] = APIC_VERSION;
        p[3] = CPU_ENABLED | if id == 0 { CPU_BSP } else { 0 };
        // CPU signature: family 6 (a modern x86 CPU); features: FPU + APIC.
        p[4..8].copy_from_slice(&0x600u32.to_le_bytes());
        p[8..12].copy_from_slice(&0x201u32.to_le_bytes());
        e.extend_from_slice(&p);
        count += 1;
    }

    // Linux compares MP bus IDs with PCI bus numbers directly, so PCI bus 0
    // must be MP bus 0; ISA then takes ID 1.
    let isa_bus = u8::from(pci);
    if pci {
        let mut bus = [0u8; 8];
        bus[0] = ENTRY_BUS;
        bus[1] = 0;
        bus[2..8].copy_from_slice(b"PCI   ");
        e.extend_from_slice(&bus);
        count += 1;
    }
    let mut bus = [0u8; 8];
    bus[0] = ENTRY_BUS;
    bus[1] = isa_bus;
    bus[2..8].copy_from_slice(b"ISA   ");
    e.extend_from_slice(&bus);
    count += 1;

    let ioapic_id = cpus as u8;
    let mut ioapic = [0u8; 8];
    ioapic[0] = ENTRY_IOAPIC;
    ioapic[1] = ioapic_id;
    ioapic[2] = IOAPIC_VERSION;
    ioapic[3] = 1; // enabled
    ioapic[4..8].copy_from_slice(&IOAPIC_ADDR.to_le_bytes());
    e.extend_from_slice(&ioapic);
    count += 1;

    // ISA IRQ n arrives on IOAPIC pin n, as KVM's default routing wires it;
    // pin 0 carries the 8259 PIC (ExtINT) like on PC boards.
    let isa_pins = if pci { PCI_FIRST_PIN } else { IOAPIC_PINS };
    for pin in 0..isa_pins {
        let mut io = [0u8; 8];
        io[0] = ENTRY_IO_INTERRUPT;
        io[1] = if pin == 0 {
            INT_TYPE_EXTINT
        } else {
            INT_TYPE_INT
        };
        io[4] = isa_bus;
        io[5] = pin;
        io[6] = ioapic_id;
        io[7] = pin;
        e.extend_from_slice(&io);
        count += 1;
    }

    if pci {
        for slot in 1..=PCI_SLOTS {
            let mut io = [0u8; 8];
            io[0] = ENTRY_IO_INTERRUPT;
            io[1] = INT_TYPE_INT;
            io[2..4].copy_from_slice(&FLAGS_PCI_INTX.to_le_bytes());
            io[4] = 0; // source bus: PCI bus 0
            io[5] = slot << 2; // device number, INTA#
            io[6] = ioapic_id;
            io[7] = PCI_FIRST_PIN + slot - 1;
            e.extend_from_slice(&io);
            count += 1;
        }
    }

    for (kind, lint) in [(INT_TYPE_EXTINT, 0u8), (INT_TYPE_NMI, 1u8)] {
        let mut li = [0u8; 8];
        li[0] = ENTRY_LOCAL_INTERRUPT;
        li[1] = kind;
        li[6] = 0xFF; // every local APIC
        li[7] = lint;
        e.extend_from_slice(&li);
        count += 1;
    }
    (e, count)
}

/// Writes the floating pointer and configuration table for `cpus` CPUs.
/// With `pci`, also describes PCI bus 0 and its INTx routing.
pub fn write_mp_table(memory: &GuestMemory, cpus: u32, pci: bool) -> Result<()> {
    if cpus == 0 || cpus > MAX_CPUS {
        return Err(BootError::NotEnoughMemory(format!(
            "{cpus} CPUs requested; Innkeep supports 1 to {MAX_CPUS}"
        )));
    }
    let table_addr = MPTABLE_ADDR + 16;
    let (body, count) = entries(cpus, pci);

    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"PCMP");
    let length = (header.len() + body.len()) as u16;
    header[4..6].copy_from_slice(&length.to_le_bytes());
    header[6] = SPEC_REV;
    header[8..16].copy_from_slice(b"INNKEEP ");
    header[16..28].copy_from_slice(b"VIRTUAL PC  ");
    header[34..36].copy_from_slice(&count.to_le_bytes());
    header[36..40].copy_from_slice(&LAPIC_ADDR.to_le_bytes());
    let mut table = header.to_vec();
    table.extend_from_slice(&body);
    table[7] = checksum(&table);

    let mut fp = [0u8; 16];
    fp[0..4].copy_from_slice(b"_MP_");
    fp[4..8].copy_from_slice(&(table_addr as u32).to_le_bytes());
    fp[8] = 1; // length in 16-byte units
    fp[9] = SPEC_REV;
    fp[10] = checksum(&fp);

    memory.write(MPTABLE_ADDR, &fp)?;
    memory.write(table_addr, &table)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_well_formed() {
        let mem = GuestMemory::new(2 << 20).unwrap();
        write_mp_table(&mem, 4, false).unwrap();

        let mut fp = [0u8; 16];
        mem.read(MPTABLE_ADDR, &mut fp).unwrap();
        assert_eq!(&fp[0..4], b"_MP_");
        assert_eq!(fp.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);

        let table_addr = u64::from(u32::from_le_bytes(fp[4..8].try_into().unwrap()));
        let mut hdr = [0u8; 44];
        mem.read(table_addr, &mut hdr).unwrap();
        assert_eq!(&hdr[0..4], b"PCMP");
        let len = u16::from_le_bytes([hdr[4], hdr[5]]) as usize;
        let mut table = vec![0u8; len];
        mem.read(table_addr, &mut table).unwrap();
        assert_eq!(table.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);

        // 4 processors (20 bytes each), then 8-byte entries.
        let count = u16::from_le_bytes([hdr[34], hdr[35]]);
        assert_eq!(count, 4 + 1 + 1 + 24 + 2);
        assert_eq!(len, 44 + 4 * 20 + 28 * 8);
        assert_eq!(table[44], ENTRY_PROCESSOR);
        assert_eq!(table[44 + 3], CPU_ENABLED | CPU_BSP);
        assert_eq!(table[44 + 20 + 3], CPU_ENABLED);
        assert_eq!(table[44 + 3 * 20 + 1], 3, "last CPU has APIC ID 3");
    }

    #[test]
    fn rejects_bad_cpu_counts() {
        let mem = GuestMemory::new(2 << 20).unwrap();
        assert!(write_mp_table(&mem, 0, false).is_err());
        assert!(write_mp_table(&mem, MAX_CPUS + 1, true).is_err());
        write_mp_table(&mem, MAX_CPUS, true).unwrap();
    }

    #[test]
    fn pci_routing_entries() {
        let mem = GuestMemory::new(2 << 20).unwrap();
        write_mp_table(&mem, 1, true).unwrap();
        let mut hdr = [0u8; 44];
        mem.read(MPTABLE_ADDR + 16, &mut hdr).unwrap();
        let len = u16::from_le_bytes([hdr[4], hdr[5]]) as usize;
        let mut t = vec![0u8; len];
        mem.read(MPTABLE_ADDR + 16, &mut t).unwrap();
        assert_eq!(t.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);
        // CPU, 2 buses, IOAPIC, 16 ISA + 8 PCI interrupts, 2 local.
        assert_eq!(
            u16::from_le_bytes([hdr[34], hdr[35]]),
            1 + 2 + 1 + 16 + 8 + 2
        );
        let pci_bus = 44 + 20;
        assert_eq!(&t[pci_bus..pci_bus + 8], b"\x01\x00PCI   ");
        assert_eq!(&t[pci_bus + 8..pci_bus + 16], b"\x01\x01ISA   ");
        // First ISA interrupt entry comes from bus 1.
        let isa0 = 44 + 20 + 16 + 8;
        assert_eq!(t[isa0 + 4], 1);
        // First PCI interrupt entry: bus 0, slot 1 INTA -> pin 16, level/high.
        let first = isa0 + 16 * 8;
        assert_eq!(&t[first..first + 8], &[3, 0, 0x0D, 0, 0, 4, 1, 16]);
    }
}
