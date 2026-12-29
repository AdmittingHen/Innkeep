// SPDX-License-Identifier: GPL-2.0-or-later
//! A small encoder for ACPI Machine Language (ACPI 6.x, chapter 20): just
//! the constructs Innkeep's DSDT needs (names, scopes, devices, packages,
//! buffers, integers, strings and resource templates).

const ZERO_OP: u8 = 0x00;
const ONE_OP: u8 = 0x01;
const NAME_OP: u8 = 0x08;
const BYTE_PREFIX: u8 = 0x0A;
const WORD_PREFIX: u8 = 0x0B;
const DWORD_PREFIX: u8 = 0x0C;
const STRING_PREFIX: u8 = 0x0D;
const QWORD_PREFIX: u8 = 0x0E;
const SCOPE_OP: u8 = 0x10;
const BUFFER_OP: u8 = 0x11;
const PACKAGE_OP: u8 = 0x12;
const EXT_OP: u8 = 0x5B;
const DEVICE_OP: u8 = 0x82;

/// Encodes a PkgLength for a body of `body_len` bytes (the length counts
/// its own encoding).
pub fn pkg_length(body_len: usize) -> Vec<u8> {
    if body_len + 1 < 0x40 {
        return vec![(body_len + 1) as u8];
    }
    for n in 2..=4usize {
        let total = body_len + n;
        if total < 1 << (4 + 8 * (n - 1)) {
            let mut out = vec![(((n - 1) as u8) << 6) | (total & 0xF) as u8];
            for i in 0..n - 1 {
                out.push((total >> (4 + 8 * i)) as u8);
            }
            return out;
        }
    }
    panic!("AML package too large");
}

/// A name path: segments padded with `_` to 4 characters, with an optional
/// leading `\` for the root.
pub fn name(path: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let path = match path.strip_prefix('\\') {
        Some(rest) => {
            out.push(b'\\');
            rest
        }
        None => path,
    };
    let segs: Vec<&str> = path.split('.').filter(|s| !s.is_empty()).collect();
    match segs.len() {
        0 => out.push(0), // NullName
        1 => {}
        2 => out.push(0x2E), // DualNamePrefix
        n => {
            out.push(0x2F); // MultiNamePrefix
            out.push(n as u8);
        }
    }
    for seg in segs {
        assert!(
            seg.len() <= 4 && seg.is_ascii(),
            "bad AML name segment {seg}"
        );
        let mut s = seg.as_bytes().to_vec();
        s.resize(4, b'_');
        out.extend_from_slice(&s);
    }
    out
}

/// The smallest encoding of an integer.
pub fn integer(v: u64) -> Vec<u8> {
    match v {
        0 => vec![ZERO_OP],
        1 => vec![ONE_OP],
        2..=0xFF => vec![BYTE_PREFIX, v as u8],
        0x100..=0xFFFF => {
            let mut o = vec![WORD_PREFIX];
            o.extend_from_slice(&(v as u16).to_le_bytes());
            o
        }
        0x1_0000..=0xFFFF_FFFF => {
            let mut o = vec![DWORD_PREFIX];
            o.extend_from_slice(&(v as u32).to_le_bytes());
            o
        }
        _ => {
            let mut o = vec![QWORD_PREFIX];
            o.extend_from_slice(&v.to_le_bytes());
            o
        }
    }
}

/// A 7-character EISA ID like "PNP0A03", as a DWord.
pub fn eisa_id(id: &str) -> Vec<u8> {
    let b = id.as_bytes();
    assert!(b.len() == 7, "EISA IDs are 7 characters");
    let c = |i: usize| u16::from(b[i] - 0x40) & 0x1F;
    let hex = |i: usize| (b[i] as char).to_digit(16).expect("hex digit") as u8;
    let vendor = (c(0) << 10) | (c(1) << 5) | c(2);
    let bytes = [
        (vendor >> 8) as u8,
        vendor as u8,
        (hex(3) << 4) | hex(4),
        (hex(5) << 4) | hex(6),
    ];
    let mut o = vec![DWORD_PREFIX];
    o.extend_from_slice(&bytes);
    o
}

pub fn string(s: &str) -> Vec<u8> {
    let mut o = vec![STRING_PREFIX];
    o.extend_from_slice(s.as_bytes());
    o.push(0);
    o
}

/// `Name(path, value)`.
pub fn name_decl(path: &str, value: &[u8]) -> Vec<u8> {
    let mut o = vec![NAME_OP];
    o.extend(name(path));
    o.extend_from_slice(value);
    o
}

fn with_pkg(prefix: &[u8], body: &[u8]) -> Vec<u8> {
    let mut o = prefix.to_vec();
    o.extend(pkg_length(body.len()));
    o.extend_from_slice(body);
    o
}

/// `Scope(path) { body }`.
pub fn scope(path: &str, body: &[u8]) -> Vec<u8> {
    let mut b = name(path);
    b.extend_from_slice(body);
    with_pkg(&[SCOPE_OP], &b)
}

/// `Device(name) { body }`.
pub fn device(dev_name: &str, body: &[u8]) -> Vec<u8> {
    let mut b = name(dev_name);
    b.extend_from_slice(body);
    with_pkg(&[EXT_OP, DEVICE_OP], &b)
}

/// `Package() { elements }`.
pub fn package(elements: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![elements.len() as u8];
    for e in elements {
        b.extend_from_slice(e);
    }
    with_pkg(&[PACKAGE_OP], &b)
}

/// `Buffer() { bytes }`.
pub fn buffer(bytes: &[u8]) -> Vec<u8> {
    let mut b = integer(bytes.len() as u64);
    b.extend_from_slice(bytes);
    with_pkg(&[BUFFER_OP], &b)
}

const METHOD_OP: u8 = 0x14;
const STORE_OP: u8 = 0x70;
const AND_OP: u8 = 0x7B;
const NOTIFY_OP: u8 = 0x86;
const IF_OP: u8 = 0xA0;
const OP_REGION_OP: u8 = 0x80;
const FIELD_OP: u8 = 0x81;
/// `Local0`.
pub const LOCAL0: u8 = 0x60;

/// `OperationRegion(name, SystemIO, port, len)`.
pub fn op_region_io(region: &str, port: u16, len: u8) -> Vec<u8> {
    let mut b = vec![EXT_OP, OP_REGION_OP];
    b.extend(name(region));
    b.push(0x01); // SystemIO
    b.extend(integer(u64::from(port)));
    b.extend(integer(u64::from(len)));
    b
}

/// `OperationRegion(region, SystemMemory, addr, len)`.
pub fn op_region_memory(region: &str, addr: u64, len: u8) -> Vec<u8> {
    let mut b = vec![EXT_OP, OP_REGION_OP];
    b.extend(name(region));
    b.push(0x00); // SystemMemory
    b.extend(integer(addr));
    b.extend(integer(u64::from(len)));
    b
}

/// `Field(region, ByteAcc, NoLock, Preserve) { name, bits, ... }`.
pub fn field_byte_acc(region: &str, fields: &[(&str, u8)]) -> Vec<u8> {
    let mut b = name(region);
    b.push(0x01); // ByteAcc, NoLock, Preserve
    for (n, bits) in fields {
        let seg = name(n);
        assert_eq!(seg.len(), 4, "field names are single segments");
        b.extend(seg);
        assert!(*bits < 0x40);
        b.push(*bits);
    }
    with_pkg(&[EXT_OP, FIELD_OP], &b)
}

/// `Method(name, args, NotSerialized) { body }`.
pub fn method(method_name: &str, args: u8, body: &[u8]) -> Vec<u8> {
    let mut b = name(method_name);
    b.push(args & 7);
    b.extend_from_slice(body);
    with_pkg(&[METHOD_OP], &b)
}

/// `Store(source, target)`; `target` is a name or a local (as bytes).
pub fn store(source: &[u8], target: &[u8]) -> Vec<u8> {
    let mut b = vec![STORE_OP];
    b.extend_from_slice(source);
    b.extend_from_slice(target);
    b
}

/// `And(a, b)` with no target (an expression).
pub fn and(a: &[u8], b2: &[u8]) -> Vec<u8> {
    let mut b = vec![AND_OP];
    b.extend_from_slice(a);
    b.extend_from_slice(b2);
    b.push(ZERO_OP); // NullName: no target
    b
}

/// `If (predicate) { body }`.
pub fn if_(predicate: &[u8], body: &[u8]) -> Vec<u8> {
    let mut b = predicate.to_vec();
    b.extend_from_slice(body);
    with_pkg(&[IF_OP], &b)
}

/// `Notify(object, value)`.
pub fn notify(object: &str, value: u64) -> Vec<u8> {
    let mut b = vec![NOTIFY_OP];
    b.extend(name(object));
    b.extend(integer(value));
    b
}

/// `LEqual(a, b)` (integers, strings or buffers).
pub fn lequal(a: &[u8], b2: &[u8]) -> Vec<u8> {
    let mut b = vec![0x93];
    b.extend_from_slice(a);
    b.extend_from_slice(b2);
    b
}

/// `Return(value)`.
pub fn return_(value: &[u8]) -> Vec<u8> {
    let mut b = vec![0xA4];
    b.extend_from_slice(value);
    b
}

/// `ArgN` of the method.
pub fn arg(n: u8) -> Vec<u8> {
    vec![0x68 + n]
}

/// A GUID as `ToUUID("...")` gives it: a 16-byte buffer, the first three
/// fields little-endian.
pub fn uuid(s: &str) -> Vec<u8> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    let b: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("uuid hex"))
        .collect();
    let mut o = vec![b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6]];
    o.extend_from_slice(&b[8..]);
    buffer(&o)
}

/// The TPM's `_DSM`, which Windows' TPM driver asks for the physical
/// presence interface (PPI 1.3) and the memory-clear (MOR) settings:
/// requests are taken but nothing needs confirming or doing at boot.
/// Without it, every query fails (TPM event 15 in Windows' log).
pub fn tpm_dsm() -> Vec<u8> {
    let f = |n: u64, v: Vec<u8>| if_(&lequal(&arg(2), &integer(n)), &return_(&v));
    let mut ppi = Vec::new();
    ppi.extend(f(0, buffer(&[0xFF, 0x01]))); // functions 0-8
    ppi.extend(f(1, string("1.3")));
    ppi.extend(f(3, package(&[integer(0), integer(0)]))); // nothing pending
    ppi.extend(f(4, integer(2))); // a reboot carries out requests
    ppi.extend(f(5, package(&[integer(0), integer(0), integer(0)])));
    ppi.extend(f(6, integer(3))); // no preferred language
    ppi.extend(f(8, integer(4))); // allowed without confirmation
    ppi.extend(return_(&integer(0))); // 2, 7: request taken
    let mut mor = Vec::new();
    mor.extend(f(0, buffer(&[0x03])));
    mor.extend(return_(&integer(0)));
    let mut b = if_(
        &lequal(&arg(0), &uuid("3DDDFAA6-361B-4EB4-A424-8D10089D1653")),
        &ppi,
    );
    b.extend(if_(
        &lequal(&arg(0), &uuid("376054ED-CC13-4675-901C-4756D7F2D45D")),
        &mor,
    ));
    b.extend(return_(&buffer(&[0])));
    method("_DSM", 4, &b)
}

/// Resource descriptors for `ResourceTemplate()`; finish with [`end_tag`].
pub mod resource {
    /// WordBusNumber: buses `min..=max`.
    pub fn bus_numbers(min: u16, max: u16) -> Vec<u8> {
        let mut o = vec![0x88, 13, 0, 2, 0x0C, 0];
        for v in [0u16, min, max, 0, max - min + 1] {
            o.extend_from_slice(&v.to_le_bytes());
        }
        o
    }

    /// WordIO: I/O ports `min..=max`, forwarded by the bridge.
    pub fn io_window(min: u16, max: u16) -> Vec<u8> {
        let mut o = vec![0x88, 13, 0, 1, 0x0C, 3];
        for v in [0u16, min, max, 0, max - min + 1] {
            o.extend_from_slice(&v.to_le_bytes());
        }
        o
    }

    /// DWordMemory: a read/write, non-cacheable window `min..=max`.
    pub fn memory32(min: u32, max: u32) -> Vec<u8> {
        let mut o = vec![0x87, 23, 0, 0, 0x0C, 0x01];
        for v in [0u32, min, max, 0, max - min + 1] {
            o.extend_from_slice(&v.to_le_bytes());
        }
        o
    }

    /// IO: fixed 16-bit-decoded ports.
    pub fn io(base: u16, len: u8) -> Vec<u8> {
        let mut o = vec![0x47, 1];
        o.extend_from_slice(&base.to_le_bytes());
        o.extend_from_slice(&base.to_le_bytes());
        o.push(1);
        o.push(len);
        o
    }

    /// IRQNoFlags: one ISA interrupt.
    pub fn irq(n: u8) -> Vec<u8> {
        let mut o = vec![0x22];
        o.extend_from_slice(&(1u16 << n).to_le_bytes());
        o
    }

    /// Memory32Fixed: a read/write register block.
    pub fn memory32_fixed(base: u32, len: u32) -> Vec<u8> {
        let mut o = vec![0x86, 9, 0, 1];
        o.extend_from_slice(&base.to_le_bytes());
        o.extend_from_slice(&len.to_le_bytes());
        o
    }

    /// Extended Interrupt: one edge-triggered, active-high, exclusive GSI.
    pub fn interrupt_edge(gsi: u32) -> Vec<u8> {
        let mut o = vec![0x89, 6, 0, 0x03, 1];
        o.extend_from_slice(&gsi.to_le_bytes());
        o
    }

    /// Extended Interrupt: one level-triggered, active-high, exclusive GSI
    /// (what ARM's GIC takes).
    pub fn interrupt_level(gsi: u32) -> Vec<u8> {
        let mut o = vec![0x89, 6, 0, 0x01, 1];
        o.extend_from_slice(&gsi.to_le_bytes());
        o
    }

    pub fn end_tag() -> Vec<u8> {
        vec![0x79, 0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_bytes() {
        assert_eq!(
            uuid("3DDDFAA6-361B-4EB4-A424-8D10089D1653")[4..],
            [
                0xA6, 0xFA, 0xDD, 0x3D, 0x1B, 0x36, 0xB4, 0x4E, 0xA4, 0x24, 0x8D, 0x10, 0x08, 0x9D,
                0x16, 0x53
            ]
        );
    }

    #[test]
    fn pkg_length_encodings() {
        assert_eq!(pkg_length(10), vec![11]);
        assert_eq!(pkg_length(62), vec![63]);
        // 63 + 2 = 65 = 0x41: lead byte 0x41 (n-1=1, low nibble 1), then 0x04.
        assert_eq!(pkg_length(63), vec![0x41, 0x04]);
        let three = pkg_length(5000);
        assert_eq!(three[0] >> 6, 2);
        let total =
            (three[0] & 0xF) as usize | (three[1] as usize) << 4 | (three[2] as usize) << 12;
        assert_eq!(total, 5003);
    }

    #[test]
    fn names_and_integers() {
        assert_eq!(name("_SB"), b"_SB_".to_vec());
        assert_eq!(name("\\_SB.PCI0"), b"\\\x2E_SB_PCI0".to_vec());
        assert_eq!(integer(0), vec![0]);
        assert_eq!(integer(1), vec![1]);
        assert_eq!(integer(5), vec![0x0A, 5]);
        assert_eq!(integer(0x1234), vec![0x0B, 0x34, 0x12]);
        assert_eq!(integer(0x0001_FFFF), vec![0x0C, 0xFF, 0xFF, 0x01, 0x00]);
    }

    #[test]
    fn eisa_ids_match_iasl() {
        // iasl encodes EisaId("PNP0A03") as 0x030AD041.
        assert_eq!(eisa_id("PNP0A03"), vec![0x0C, 0x41, 0xD0, 0x0A, 0x03]);
        assert_eq!(eisa_id("PNP0501"), vec![0x0C, 0x41, 0xD0, 0x05, 0x01]);
    }

    #[test]
    fn device_and_package_structure() {
        let d = device("COM1", &name_decl("_UID", &integer(1)));
        assert_eq!(&d[..2], &[0x5B, 0x82]);
        assert_eq!(d[2] as usize, d.len() - 2);
        assert_eq!(&d[3..7], b"COM1");
        let p = package(&[integer(5), integer(0)]);
        assert_eq!(p, vec![0x12, 0x05, 0x02, 0x0A, 0x05, 0x00]);
        let b = buffer(&[1, 2, 3]);
        assert_eq!(b, vec![0x11, 0x06, 0x0A, 0x03, 1, 2, 3]);
    }
}
