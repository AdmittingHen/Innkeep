// SPDX-License-Identifier: GPL-2.0-or-later
//! SMBIOS tables for firmware boots, handed over the way QEMU does: fw_cfg
//! files `etc/smbios/smbios-anchor` (an SMBIOS 3.0 entry point) and
//! `etc/smbios/smbios-tables` (the structures). edk2's SmbiosPlatformDxe
//! installs them and adds its own BIOS information (type 0); operating
//! systems read the system, processor and memory descriptions (Windows
//! shows them, and its setup checks some).

/// What the tables describe.
pub struct SmbiosConfig {
    pub cpus: usize,
    /// RAM's guest address and size in bytes.
    pub ram_base: u64,
    pub ram_size: u64,
    /// The system UUID (SMBIOS byte order).
    pub uuid: [u8; 16],
}

/// One structure: formatted area (after the 4-byte header) and strings.
fn structure(kind: u8, handle: u16, body: &[u8], strings: &[&str]) -> Vec<u8> {
    let mut s = vec![kind, (4 + body.len()) as u8];
    s.extend_from_slice(&handle.to_le_bytes());
    s.extend_from_slice(body);
    for st in strings {
        s.extend_from_slice(st.as_bytes());
        s.push(0);
    }
    if strings.is_empty() {
        s.push(0);
    }
    s.push(0);
    s
}

const MEMORY_ARRAY: u16 = 0x1000;

/// The structures, ending with type 127.
pub fn tables(c: &SmbiosConfig) -> Vec<u8> {
    let mut t = Vec::new();

    // Type 1: system information.
    let mut b = vec![1, 2, 3, 4]; // manufacturer, product, version, serial
    b.extend_from_slice(&c.uuid);
    b.push(6); // woken by the power switch
    b.extend_from_slice(&[5, 6]); // SKU, family
    t.extend(structure(
        1,
        0x0100,
        &b,
        &[
            "Innkeep",
            "Innkeep Virtual Machine",
            "1.0",
            "0",
            "ARM64",
            "Virtual Machine",
        ],
    ));

    // Type 3: chassis ("other"), all states safe.
    let mut b = vec![1, 0x01, 0, 0, 0, 3, 3, 3, 2];
    b.extend_from_slice(&0u32.to_le_bytes()); // OEM-defined
    b.extend_from_slice(&[0, 0, 0, 0]); // height, cords, contained elements
    t.extend(structure(3, 0x0300, &b, &["Innkeep"]));

    // Type 4: one processor with a core per vCPU.
    let cpus = c.cpus as u16;
    let mut b = vec![1, 3, 0xFE, 2]; // socket, central processor, family 2, maker
    b.extend_from_slice(&[0; 8]); // processor ID
    b.push(3); // version
    b.push(0); // voltage
    b.extend_from_slice(&0u16.to_le_bytes()); // external clock
    b.extend_from_slice(&2000u16.to_le_bytes()); // max speed (MHz)
    b.extend_from_slice(&2000u16.to_le_bytes()); // current speed
    b.push(0x41); // populated, enabled
    b.push(0x02); // upgrade: unknown
    for _ in 0..3 {
        b.extend_from_slice(&0xFFFFu16.to_le_bytes()); // no cache structures
    }
    b.extend_from_slice(&[0, 0, 0]); // serial, asset tag, part number
    let small = cpus.min(255) as u8;
    b.extend_from_slice(&[small, small, small]); // cores, enabled, threads
    b.extend_from_slice(&(0x04u16 | 0x08).to_le_bytes()); // 64-bit, multi-core
    b.extend_from_slice(&0x0101u16.to_le_bytes()); // family 2: ARMv8
    for _ in 0..3 {
        b.extend_from_slice(&cpus.to_le_bytes()); // core/enabled/thread counts
    }
    t.extend(structure(
        4,
        0x0400,
        &b,
        &["CPU 0", "Innkeep", "ARMv8.1 (emulated)"],
    ));

    // Type 16: the memory array.
    let kib = c.ram_size / 1024;
    let mut b = vec![3, 3, 3]; // system board, system memory, no ECC
    b.extend_from_slice(&0x8000_0000u32.to_le_bytes()); // see extended
    b.extend_from_slice(&0xFFFEu16.to_le_bytes()); // no error information
    b.extend_from_slice(&1u16.to_le_bytes()); // one device
    b.extend_from_slice(&(c.ram_size).to_le_bytes()); // extended max (bytes)
    t.extend(structure(16, MEMORY_ARRAY, &b, &[]));

    // Type 17: one memory device holding it all.
    let mib = (c.ram_size >> 20) as u32;
    let mut b = Vec::new();
    b.extend_from_slice(&MEMORY_ARRAY.to_le_bytes());
    b.extend_from_slice(&0xFFFEu16.to_le_bytes());
    b.extend_from_slice(&64u16.to_le_bytes()); // total width
    b.extend_from_slice(&64u16.to_le_bytes()); // data width
    b.extend_from_slice(&0x7FFFu16.to_le_bytes()); // size: see extended
    b.push(0x09); // DIMM
    b.push(0); // not in a set
    b.push(1); // device locator
    b.push(0); // bank locator
    b.push(0x07); // RAM
    b.extend_from_slice(&0x0002u16.to_le_bytes()); // type detail: unknown
    b.extend_from_slice(&0u16.to_le_bytes()); // speed
    b.extend_from_slice(&[2, 0, 0, 0]); // manufacturer, serial, asset, part
    b.push(0); // attributes
    b.extend_from_slice(&mib.to_le_bytes()); // extended size (MiB)
    b.extend_from_slice(&0u16.to_le_bytes()); // configured speed
    b.extend_from_slice(&[0; 6]); // voltages
    t.extend(structure(17, 0x1100, &b, &["DIMM 0", "Innkeep"]));

    // Type 19: where the array is mapped.
    let start = c.ram_base / 1024;
    let mut b = Vec::new();
    b.extend_from_slice(&(start as u32).to_le_bytes());
    b.extend_from_slice(&((start + kib - 1) as u32).to_le_bytes());
    b.extend_from_slice(&MEMORY_ARRAY.to_le_bytes());
    b.push(1); // partition width
    b.extend_from_slice(&0u64.to_le_bytes()); // extended start (unused)
    b.extend_from_slice(&0u64.to_le_bytes()); // extended end (unused)
    t.extend(structure(19, 0x1300, &b, &[]));

    // Type 32: booted without errors.
    t.extend(structure(32, 0x2000, &[0, 0, 0, 0, 0, 0, 0], &[]));
    // Type 127: end of table.
    t.extend(structure(127, 0x7F00, &[], &[]));
    t
}

/// The SMBIOS 3.0 entry point for `tables` (the firmware fills in where
/// they end up).
pub fn anchor(tables: &[u8]) -> Vec<u8> {
    let mut a = vec![0u8; 24];
    a[0..5].copy_from_slice(b"_SM3_");
    a[6] = 24;
    a[7] = 3; // SMBIOS 3.0
    a[8] = 0;
    a[9] = 0; // docrev
    a[10] = 1; // entry point revision
    a[12..16].copy_from_slice(&(tables.len() as u32).to_le_bytes());
    let sum = a.iter().fold(0u8, |s, &b| s.wrapping_add(b));
    a[5] = 0u8.wrapping_sub(sum);
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structures_walk_to_the_end_marker() {
        let t = tables(&SmbiosConfig {
            cpus: 4,
            ram_base: 0x4000_0000,
            ram_size: 4 << 30,
            uuid: [7; 16],
        });
        // Walk like a reader: header length, then strings to a double NUL.
        let (mut at, mut kinds) = (0usize, Vec::new());
        loop {
            let kind = t[at];
            kinds.push(kind);
            let mut p = at + usize::from(t[at + 1]);
            while !(t[p] == 0 && t[p + 1] == 0) {
                p += 1;
            }
            at = p + 2;
            if kind == 127 {
                break;
            }
        }
        assert_eq!(at, t.len());
        assert_eq!(kinds, vec![1, 3, 4, 16, 17, 19, 32, 127]);
        // Lengths of the formatted areas, as the specification gives them.
        let a = anchor(&t);
        assert_eq!(a.iter().fold(0u8, |s, &b| s.wrapping_add(b)), 0);
        assert_eq!(
            u32::from_le_bytes(a[12..16].try_into().unwrap()) as usize,
            t.len()
        );
    }

    #[test]
    fn formatted_lengths() {
        assert_eq!(structure(4, 0, &[0; 0x30 - 4], &[]).len(), 0x30 + 2);
        let t = tables(&SmbiosConfig {
            cpus: 1,
            ram_base: 0x4000_0000,
            ram_size: 1 << 30,
            uuid: [0; 16],
        });
        let mut lens = Vec::new();
        let mut at = 0usize;
        loop {
            lens.push((t[at], t[at + 1]));
            let mut p = at + usize::from(t[at + 1]);
            while !(t[p] == 0 && t[p + 1] == 0) {
                p += 1;
            }
            at = p + 2;
            if lens.last().unwrap().0 == 127 {
                break;
            }
        }
        assert_eq!(
            lens,
            vec![
                (1, 0x1B),
                (3, 0x15),
                (4, 0x30),
                (16, 0x17),
                (17, 0x28),
                (19, 0x1F),
                (32, 0x0B),
                (127, 4)
            ]
        );
    }
}
