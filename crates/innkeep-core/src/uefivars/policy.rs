// SPDX-License-Identifier: GPL-2.0-or-later
//! Variable policies (edk2's VariablePolicy protocol): rules the firmware
//! registers during boot, enforced from the end of DXE on: required and
//! forbidden attributes, size limits, and locks (now, once created, or
//! when another variable has a given value).

use super::store::Variable;
use super::{
    read_ucs2, str_equal, str_equal_ex, str_is_valid, EfiStatus, Guid, Name, UefiVars,
    EFI_ALREADY_STARTED, EFI_BAD_BUFFER_SIZE, EFI_INVALID_PARAMETER, EFI_OUT_OF_RESOURCES,
    EFI_SUCCESS, EFI_UNSUPPORTED, EFI_WRITE_PROTECTED, MAX_STORAGE, STS_ERR_BAD_BUFFER_SIZE,
    STS_SUCCESS,
};

const CMD_DISABLE: u32 = 1;
const CMD_IS_ENABLED: u32 = 2;
const CMD_REGISTER: u32 = 3;
const CMD_LOCK: u32 = 5;

const ENTRY_REVISION: u32 = 0x0001_0000;
const LOCK_NOW: u8 = 1;
const LOCK_ON_CREATE: u8 = 2;
const LOCK_ON_VAR_STATE: u8 = 3;

/// Size of a policy entry's fixed part.
pub const ENTRY_HEADER: usize = 44;
/// signature (u32), revision (u32), command (u32), result (u64): packed.
const CHECK: usize = 20;
/// The lock-on-variable-state block: GUID, value, padding.
const LOCK_STATE: usize = 18;

/// One registered policy: the raw entry (as the firmware sent it).
#[derive(Debug, Clone)]
pub struct Policy {
    pub entry: Vec<u8>,
    namespace: Guid,
    name: Name,
    /// `#` characters in the name: more wildcards match with lower priority.
    hashmarks: usize,
}

impl Policy {
    fn from_entry(entry: Vec<u8>) -> Option<Self> {
        if entry.len() < ENTRY_HEADER {
            return None;
        }
        let size = usize::from(u16::from_le_bytes([entry[4], entry[5]]));
        let name_at = usize::from(u16::from_le_bytes([entry[6], entry[7]]));
        if size != entry.len() || name_at >= size || name_at < ENTRY_HEADER {
            return None;
        }
        let name = read_ucs2(&entry[name_at..]);
        if !str_is_valid(&name, false) {
            return None;
        }
        let hashmarks = name
            .iter()
            .take_while(|&&c| c != 0)
            .filter(|&&c| c == u16::from(b'#'))
            .count();
        Some(Self {
            namespace: entry[8..24].try_into().expect("16 bytes"),
            entry,
            name,
            hashmarks,
        })
    }

    /// A policy that locks `name` right away (old variable-lock protocol).
    pub fn lock_now(namespace: Guid, name: &[u16]) -> Self {
        let mut e = vec![0u8; ENTRY_HEADER];
        let size = (ENTRY_HEADER + name.len() * 2) as u16;
        e[0..4].copy_from_slice(&ENTRY_REVISION.to_le_bytes());
        e[4..6].copy_from_slice(&size.to_le_bytes());
        e[6..8].copy_from_slice(&(ENTRY_HEADER as u16).to_le_bytes());
        e[8..24].copy_from_slice(&namespace);
        e[24..28].copy_from_slice(&0u32.to_le_bytes()); // min size
        e[28..32].copy_from_slice(&u32::MAX.to_le_bytes()); // max size
        e[40] = LOCK_NOW;
        e.extend(super::ucs2_bytes(name));
        Self::from_entry(e).expect("valid policy")
    }

    fn u32_at(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.entry[at..at + 4].try_into().expect("4 bytes"))
    }
}

/// Adds a policy, keeping exact names ahead of wildcard ones.
pub fn add(uv: &mut UefiVars, p: Policy) {
    let at = uv
        .store
        .policies
        .iter()
        .position(|q| {
            q.hashmarks > p.hashmarks || (q.name.first() == Some(&0) && p.name.first() != Some(&0))
        })
        .unwrap_or(uv.store.policies.len());
    uv.store.policies.insert(at, p);
}

/// Checks a change to `var` against the policies.
pub fn check(uv: &UefiVars, var: &Variable, is_new: bool) -> EfiStatus {
    if !uv.end_of_dxe {
        return EFI_SUCCESS;
    }
    let Some(p) = uv
        .store
        .policies
        .iter()
        .find(|p| p.namespace == var.guid && str_equal_ex(&p.name, &var.name, true))
    else {
        return EFI_SUCCESS;
    };
    let (min, max) = (p.u32_at(24), p.u32_at(28));
    let (must, cant) = (p.u32_at(32), p.u32_at(36));
    if var.attributes & must != must || var.attributes & cant != 0 {
        return EFI_INVALID_PARAMETER;
    }
    let size = var.data.len() as u64;
    if size < u64::from(min) || size > u64::from(max) {
        return EFI_INVALID_PARAMETER;
    }
    match p.entry[40] {
        LOCK_NOW => EFI_WRITE_PROTECTED,
        LOCK_ON_CREATE if !is_new => EFI_WRITE_PROTECTED,
        LOCK_ON_VAR_STATE => {
            let name_at = usize::from(u16::from_le_bytes([p.entry[6], p.entry[7]]));
            let st = &p.entry[ENTRY_HEADER..];
            if name_at < ENTRY_HEADER + LOCK_STATE {
                return EFI_SUCCESS;
            }
            let ns: Guid = st[..16].try_into().expect("16 bytes");
            let value = st[16];
            let lname = read_ucs2(&p.entry[ENTRY_HEADER + LOCK_STATE..name_at]);
            match uv.store.get(&ns, &lname) {
                Some(l) if l.data.len() == 1 && l.data[0] == value => EFI_WRITE_PROTECTED,
                _ => EFI_SUCCESS,
            }
        }
        _ => EFI_SUCCESS,
    }
}

fn put_result(body: &mut [u8], status: EfiStatus) {
    body[12..20].copy_from_slice(&status.to_le_bytes());
}

/// Runs one policy request.
pub fn dispatch(uv: &mut UefiVars, body: &mut [u8], length: usize) -> u16 {
    if length < CHECK {
        return STS_ERR_BAD_BUFFER_SIZE;
    }
    let command = u32::from_le_bytes(body[8..12].try_into().expect("4 bytes"));
    let status = match command {
        CMD_DISABLE => EFI_UNSUPPORTED,
        CMD_IS_ENABLED => {
            if length < CHECK + 1 {
                EFI_BAD_BUFFER_SIZE
            } else {
                body[CHECK] = 1;
                EFI_SUCCESS
            }
        }
        CMD_REGISTER if uv.policy_locked => EFI_WRITE_PROTECTED,
        CMD_REGISTER => register(uv, &body[CHECK..length]),
        CMD_LOCK => {
            uv.policy_locked = true;
            EFI_SUCCESS
        }
        _ => EFI_UNSUPPORTED,
    };
    put_result(body, status);
    STS_SUCCESS
}

fn register(uv: &mut UefiVars, e: &[u8]) -> EfiStatus {
    if e.len() < ENTRY_HEADER {
        return EFI_BAD_BUFFER_SIZE;
    }
    let size = usize::from(u16::from_le_bytes([e[4], e[5]]));
    let name_at = usize::from(u16::from_le_bytes([e[6], e[7]]));
    if size > e.len() || size < ENTRY_HEADER || name_at < ENTRY_HEADER || name_at > size {
        return EFI_BAD_BUFFER_SIZE;
    }
    if e[40] == LOCK_ON_VAR_STATE && name_at < ENTRY_HEADER + LOCK_STATE {
        return EFI_BAD_BUFFER_SIZE;
    }
    let Some(p) = Policy::from_entry(e[..size].to_vec()) else {
        return EFI_INVALID_PARAMETER;
    };
    if uv
        .store
        .policies
        .iter()
        .any(|q| q.namespace == p.namespace && str_equal(&q.name, &p.name))
    {
        return EFI_ALREADY_STARTED;
    }
    if uv.store.used_storage() + size as u64 > MAX_STORAGE {
        return EFI_OUT_OF_RESOURCES;
    }
    add(uv, p);
    EFI_SUCCESS
}
