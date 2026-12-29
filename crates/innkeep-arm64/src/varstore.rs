// SPDX-License-Identifier: GPL-2.0-or-later
//! Reading and writing variables in an edk2 flash variable store (the
//! `AAVMF_VARS.fd` / `efi-vars.fd` format), so settings can be put there
//! before the firmware starts: a firmware volume holding a variable store
//! of (authenticated or plain) variable headers, each followed by its
//! UCS-2 name and its data.
//!
//! New variables go into the store's free (erased, 0xFF) space and an old
//! copy is marked deleted, as the firmware itself does on flash.

const FVH_SIGNATURE: &[u8; 4] = b"_FVH";
/// gEfiAuthenticatedVariableGuid.
const AUTH_STORE: [u8; 16] = guid(
    0xaaf3_2c78,
    0x947b,
    0x439a,
    [0xa1, 0x80, 0x2e, 0x14, 0x4e, 0xc3, 0x77, 0x92],
);
/// gEfiVariableGuid.
const PLAIN_STORE: [u8; 16] = guid(
    0xddcf_3616,
    0x3275,
    0x4164,
    [0x98, 0xb6, 0xfe, 0x85, 0x70, 0x7f, 0xfe, 0x7d],
);
const STORE_HEADER: usize = 28;
const START_ID: u16 = 0x55AA;
const VAR_ADDED: u8 = 0x3F;
const VAR_DELETED: u8 = 0xFD;
const VAR_IN_DELETED_TRANSITION: u8 = 0xFE;

/// EFI_VARIABLE_NON_VOLATILE | EFI_VARIABLE_BOOTSERVICE_ACCESS.
pub const NV_BS: u32 = 0x3;

/// A GUID in its in-memory (mixed-endian) byte order.
pub const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let a = a.to_le_bytes();
    let b = b.to_le_bytes();
    let c = c.to_le_bytes();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

/// OVMF's (and ArmVirtQemu's) platform settings: `PlatformConfig`, whose
/// data is the screen resolution the firmware's display drivers start in.
pub const PLATFORM_CONFIG_GUID: [u8; 16] = guid(
    0x7235_c51c,
    0x0c80,
    0x4cab,
    [0x87, 0xac, 0x3b, 0x08, 0x4a, 0x63, 0x04, 0xb1],
);

struct Store {
    /// Offset of the first variable and the end of the store.
    start: usize,
    end: usize,
    auth: bool,
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().expect("4 bytes"))
}

fn store(fv: &[u8]) -> Result<Store, String> {
    if fv.len() < 64 || &fv[40..44] != FVH_SIGNATURE {
        return Err("not a UEFI variable store (no firmware volume header)".into());
    }
    let header = u16_at(fv, 48) as usize;
    let s = header;
    if fv.len() < s + STORE_HEADER {
        return Err("the variable store is cut short".into());
    }
    let sig: [u8; 16] = fv[s..s + 16].try_into().expect("16 bytes");
    let auth = match sig {
        AUTH_STORE => true,
        PLAIN_STORE => false,
        _ => return Err("unknown variable store format".into()),
    };
    let size = u32_at(fv, s + 16) as usize;
    let end = (s + size).min(fv.len());
    Ok(Store {
        start: s + STORE_HEADER,
        end,
        auth,
    })
}

struct Entry {
    offset: usize,
    state: u8,
    name: Vec<u16>,
    guid: [u8; 16],
    data: std::ops::Range<usize>,
}

fn entries(fv: &[u8], st: &Store) -> (Vec<Entry>, usize) {
    let hlen = if st.auth { 60 } else { 32 };
    let mut out = Vec::new();
    let mut o = st.start;
    while o + hlen <= st.end && u16_at(fv, o) == START_ID {
        let state = fv[o + 2];
        let (name_size, data_size, guid_at) = if st.auth {
            (
                u32_at(fv, o + 36) as usize,
                u32_at(fv, o + 40) as usize,
                o + 44,
            )
        } else {
            (
                u32_at(fv, o + 8) as usize,
                u32_at(fv, o + 12) as usize,
                o + 16,
            )
        };
        let name_at = o + hlen;
        let data_at = name_at + name_size;
        let next = (data_at + data_size + 3) & !3;
        if next > st.end {
            break;
        }
        let name = fv[name_at..data_at]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        out.push(Entry {
            offset: o,
            state,
            name,
            guid: fv[guid_at..guid_at + 16].try_into().expect("16 bytes"),
            data: data_at..data_at + data_size,
        });
        o = next;
    }
    (out, o)
}

fn live(state: u8) -> bool {
    state == VAR_ADDED || state == VAR_ADDED & VAR_IN_DELETED_TRANSITION
}

/// The data of variable `name` in `guid`, if it's there.
pub fn get(fv: &[u8], guid: &[u8; 16], name: &str) -> Option<Vec<u8>> {
    let st = store(fv).ok()?;
    let want: Vec<u16> = name.encode_utf16().collect();
    let (list, _) = entries(fv, &st);
    list.iter()
        .rev()
        .find(|e| live(e.state) && &e.guid == guid && e.name == want)
        .map(|e| fv[e.data.clone()].to_vec())
}

/// Sets variable `name` in `guid` to `data` with `attributes` (not
/// time-authenticated ones): the old copy is marked deleted and the new
/// one written in the free space.
pub fn set(
    fv: &mut [u8],
    guid: &[u8; 16],
    name: &str,
    attributes: u32,
    data: &[u8],
) -> Result<(), String> {
    let st = store(fv)?;
    let want: Vec<u16> = name.encode_utf16().collect();
    let (list, free) = entries(fv, &st);
    if list
        .iter()
        .any(|e| live(e.state) && &e.guid == guid && e.name == want && fv[e.data.clone()] == *data)
    {
        return Ok(());
    }
    let mut name_bytes: Vec<u8> = want.iter().flat_map(|c| c.to_le_bytes()).collect();
    name_bytes.extend_from_slice(&[0, 0]);
    let hlen = if st.auth { 60 } else { 32 };
    let total = hlen + name_bytes.len() + data.len();
    if free + total > st.end || fv[free..free + total].iter().any(|&b| b != 0xFF) {
        return Err("no room left in the variable store".into());
    }
    let mut h = vec![0u8; hlen];
    h[0..2].copy_from_slice(&START_ID.to_le_bytes());
    h[2] = VAR_ADDED;
    h[4..8].copy_from_slice(&attributes.to_le_bytes());
    if st.auth {
        // MonotonicCount, TimeStamp and PubKeyIndex stay zero.
        h[36..40].copy_from_slice(&(name_bytes.len() as u32).to_le_bytes());
        h[40..44].copy_from_slice(&(data.len() as u32).to_le_bytes());
        h[44..60].copy_from_slice(guid);
    } else {
        h[8..12].copy_from_slice(&(name_bytes.len() as u32).to_le_bytes());
        h[12..16].copy_from_slice(&(data.len() as u32).to_le_bytes());
        h[16..32].copy_from_slice(guid);
    }
    let mut o = free;
    for part in [&h[..], &name_bytes, data] {
        fv[o..o + part.len()].copy_from_slice(part);
        o += part.len();
    }
    for e in list
        .iter()
        .filter(|e| live(e.state) && &e.guid == guid && e.name == want)
    {
        fv[e.offset + 2] &= VAR_DELETED;
    }
    Ok(())
}

/// The screen resolution the firmware starts in (ArmVirtQemu's and OVMF's
/// `PlatformConfig`), which Windows keeps with its basic display driver.
pub fn set_resolution(fv: &mut [u8], width: u32, height: u32) -> Result<(), String> {
    let mut d = Vec::with_capacity(8);
    d.extend_from_slice(&width.to_le_bytes());
    d.extend_from_slice(&height.to_le_bytes());
    set(fv, &PLATFORM_CONFIG_GUID, "PlatformConfig", NV_BS, &d)
}

/// The resolution set with `set_resolution`, if any.
pub fn resolution(fv: &[u8]) -> Option<(u32, u32)> {
    let d = get(fv, &PLATFORM_CONFIG_GUID, "PlatformConfig")?;
    (d.len() >= 8).then(|| (u32_at(&d, 0), u32_at(&d, 4)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small authenticated store: FV header, store header, free space.
    fn blank() -> Vec<u8> {
        let mut fv = vec![0xFFu8; 0x4000];
        fv[..0x48].fill(0);
        fv[32..40].copy_from_slice(&0x4000u64.to_le_bytes());
        fv[40..44].copy_from_slice(FVH_SIGNATURE);
        fv[48..50].copy_from_slice(&0x48u16.to_le_bytes());
        let s = 0x48;
        fv[s..s + 16].copy_from_slice(&AUTH_STORE);
        fv[s + 16..s + 20].copy_from_slice(&0x3000u32.to_le_bytes());
        fv[s + 20] = 0x5A;
        fv[s + 21] = 0xFE;
        fv[s + 22..s + 28].fill(0);
        fv
    }

    #[test]
    fn set_get_and_replace() {
        let mut fv = blank();
        assert_eq!(resolution(&fv), None);
        set_resolution(&mut fv, 1920, 1080).unwrap();
        assert_eq!(resolution(&fv), Some((1920, 1080)));
        set_resolution(&mut fv, 1280, 720).unwrap();
        assert_eq!(resolution(&fv), Some((1280, 720)));
        let st = store(&fv).unwrap();
        let (list, _) = entries(&fv, &st);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].state, VAR_ADDED & VAR_DELETED);
        assert!(live(list[1].state));
        // The same value again changes nothing.
        let before = fv.clone();
        set_resolution(&mut fv, 1280, 720).unwrap();
        assert_eq!(fv, before);
    }

    #[test]
    fn real_aavmf_store() {
        for p in [
            "/usr/share/AAVMF/AAVMF_VARS.fd",
            "/usr/share/AAVMF/AAVMF_VARS.ms.fd",
        ] {
            let Ok(mut fv) = std::fs::read(p) else {
                continue;
            };
            let n = entries(&fv, &store(&fv).unwrap()).0.len();
            set_resolution(&mut fv, 1024, 768).unwrap();
            assert_eq!(resolution(&fv), Some((1024, 768)));
            assert_eq!(entries(&fv, &store(&fv).unwrap()).0.len(), n + 1);
        }
    }
}
