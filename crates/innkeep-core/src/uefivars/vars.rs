// SPDX-License-Identifier: GPL-2.0-or-later
//! The variable protocol (edk2's SMM variable messages): get, get next
//! name, set, query info, lock, payload size, and boot phase notices.

use super::store::Variable;
use super::{
    auth, policy, read_ucs2, siglist, str_is_valid, strlen, EfiStatus, EfiTime, UefiVars,
    ATTR_APPEND_WRITE, ATTR_AUTHENTICATED_WRITE_ACCESS, ATTR_BOOTSERVICE_ACCESS, ATTR_NON_VOLATILE,
    ATTR_RUNTIME_ACCESS, ATTR_SUPPORTED, ATTR_TIME_BASED_AUTHENTICATED_WRITE_ACCESS,
    EFI_ACCESS_DENIED, EFI_BAD_BUFFER_SIZE, EFI_BUFFER_TOO_SMALL, EFI_INVALID_PARAMETER,
    EFI_NOT_FOUND, EFI_OUT_OF_RESOURCES, EFI_SECURITY_VIOLATION, EFI_SUCCESS, EFI_UNSUPPORTED,
    MAX_STORAGE, STS_ERR_BAD_BUFFER_SIZE, STS_SUCCESS,
};

const FN_GET_VARIABLE: u64 = 1;
const FN_GET_NEXT_VARIABLE_NAME: u64 = 2;
const FN_SET_VARIABLE: u64 = 3;
const FN_QUERY_VARIABLE_INFO: u64 = 4;
const FN_READY_TO_BOOT: u64 = 5;
const FN_EXIT_BOOT_SERVICE: u64 = 6;
const FN_LOCK_VARIABLE: u64 = 8;
const FN_GET_PAYLOAD_SIZE: u64 = 11;

/// function (u64) + status (u64)
const MVAR: usize = 16;
/// guid, data size (u64), name size (u64), attributes (u32): packed.
const ACCESS: usize = 36;
/// guid, name size (u64)
const NEXT: usize = 24;
/// The request header before the body (GUID + length).
const MM_HDR: usize = 24;

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// The parameters of a get or set request.
pub struct Access {
    pub guid: super::Guid,
    pub data_size: u64,
    pub name_size: u64,
    pub attributes: u32,
}

impl Access {
    fn parse(b: &[u8]) -> Self {
        Self {
            guid: b[..16].try_into().expect("16 bytes"),
            data_size: u64_at(b, 16),
            name_size: u64_at(b, 24),
            attributes: u32_at(b, 32),
        }
    }
}

fn has_access(uv: &UefiVars, var: &Variable) -> bool {
    if uv.exit_boot_service {
        var.attributes & ATTR_RUNTIME_ACCESS != 0
    } else {
        var.attributes & ATTR_BOOTSERVICE_ACCESS != 0
    }
}

/// Room for `length` bytes after the request header?
fn fits(uv: &UefiVars, length: u64) -> bool {
    (uv.buf_size - MM_HDR) as u64 >= length
}

/// Runs one variable request. `body` is everything after the request
/// header; `length` is the request's own length.
pub fn dispatch(uv: &mut UefiVars, body: &mut [u8], length: usize) -> u16 {
    if length < MVAR {
        return STS_ERR_BAD_BUFFER_SIZE;
    }
    let function = u64_at(body, 0);
    let (status, reply_len) = match function {
        FN_GET_VARIABLE => get_variable(uv, body, length as u64),
        FN_GET_NEXT_VARIABLE_NAME => get_next_variable(uv, body, length as u64),
        FN_SET_VARIABLE => set_variable(uv, body, length as u64),
        FN_QUERY_VARIABLE_INFO => query_info(uv, body),
        FN_LOCK_VARIABLE => lock_variable(uv, body, length as u64),
        FN_GET_PAYLOAD_SIZE => payload_size(uv, body),
        FN_READY_TO_BOOT => (EFI_SUCCESS, 0),
        FN_EXIT_BOOT_SERVICE => {
            uv.exit_boot_service = true;
            (EFI_SUCCESS, 0)
        }
        _ => (EFI_UNSUPPORTED, MVAR as u64),
    };
    let status = if (length as u64) < reply_len {
        EFI_BUFFER_TOO_SMALL
    } else {
        status
    };
    put_u64(body, 8, status);
    STS_SUCCESS
}

/// Checks the name in a request at `name_at` (`name_size` bytes) and
/// returns it, or the error to give.
fn request_name(
    body: &[u8],
    name_at: usize,
    name_size: u64,
    length: u64,
) -> Result<super::Name, EfiStatus> {
    let end = (name_at as u64)
        .checked_add(name_size)
        .ok_or(EFI_BAD_BUFFER_SIZE)?;
    if length < end {
        return Err(EFI_BAD_BUFFER_SIZE);
    }
    let name = read_ucs2(&body[name_at..end as usize]);
    if !str_is_valid(&name, true) || name_size % 2 != 0 {
        return Err(EFI_INVALID_PARAMETER);
    }
    Ok(name)
}

fn get_variable(uv: &mut UefiVars, body: &mut [u8], length: u64) -> (EfiStatus, u64) {
    let err = |s| (s, MVAR as u64);
    if length < (MVAR + ACCESS) as u64 {
        return err(EFI_BAD_BUFFER_SIZE);
    }
    let va = Access::parse(&body[MVAR..]);
    if va.name_size > MAX_STORAGE || va.data_size > MAX_STORAGE {
        return err(EFI_OUT_OF_RESOURCES);
    }
    let name_at = MVAR + ACCESS;
    let name = match request_name(body, name_at, va.name_size, length) {
        Ok(n) => n,
        Err(e) => return err(e),
    };
    let Some(var) = uv.store.get(&va.guid, &name) else {
        return err(EFI_NOT_FOUND);
    };
    if !has_access(uv, var) {
        return err(EFI_ACCESS_DENIED);
    }
    let data_at = name_at as u64 + va.name_size;
    let mut reply = data_at + va.data_size;
    if !fits(uv, reply) {
        return err(EFI_BAD_BUFFER_SIZE);
    }
    let (attrs, data) = (var.attributes, var.data.clone());
    body[MVAR + 32..MVAR + 36].copy_from_slice(&attrs.to_le_bytes());
    put_u64(body, MVAR + 16, data.len() as u64);
    if va.data_size < data.len() as u64 {
        reply -= va.data_size;
        return (EFI_BUFFER_TOO_SMALL, reply);
    }
    body[data_at as usize..data_at as usize + data.len()].copy_from_slice(&data);
    (EFI_SUCCESS, reply)
}

fn get_next_variable(uv: &mut UefiVars, body: &mut [u8], length: u64) -> (EfiStatus, u64) {
    let err = |s| (s, MVAR as u64);
    if length < (MVAR + NEXT) as u64 {
        return err(EFI_BAD_BUFFER_SIZE);
    }
    let guid: super::Guid = body[MVAR..MVAR + 16].try_into().expect("16 bytes");
    let name_size = u64_at(body, MVAR + 16);
    if name_size > MAX_STORAGE {
        return err(EFI_OUT_OF_RESOURCES);
    }
    let name_at = MVAR + NEXT;
    let name = match request_name(body, name_at, name_size, length) {
        Ok(n) => n,
        Err(e) => return err(e),
    };
    let start = if strlen(&name) == 0 {
        0
    } else {
        match uv.store.find(&guid, &name) {
            Some(i) => i + 1,
            None => return err(EFI_INVALID_PARAMETER),
        }
    };
    let Some(var) = uv.store.vars[start..]
        .iter()
        .find(|v| !v.data.is_empty() && has_access(uv, v))
    else {
        return err(EFI_NOT_FOUND);
    };
    let name_bytes = super::ucs2_bytes(&var.name);
    let reply = (name_at + name_bytes.len()) as u64;
    if !fits(uv, reply) {
        return err(EFI_BAD_BUFFER_SIZE);
    }
    let var_guid = var.guid;
    body[MVAR..MVAR + 16].copy_from_slice(&var_guid);
    put_u64(body, MVAR + 16, name_bytes.len() as u64);
    body[name_at..name_at + name_bytes.len()].copy_from_slice(&name_bytes);
    (EFI_SUCCESS, reply)
}

fn set_variable(uv: &mut UefiVars, body: &mut [u8], length: u64) -> (EfiStatus, u64) {
    let done = |s| (s, MVAR as u64);
    if length < (MVAR + ACCESS) as u64 {
        return done(EFI_BAD_BUFFER_SIZE);
    }
    let va = Access::parse(&body[MVAR..]);
    if va.name_size > MAX_STORAGE || va.data_size > MAX_STORAGE {
        return done(EFI_OUT_OF_RESOURCES);
    }
    let name_at = MVAR + ACCESS;
    let name = match request_name(body, name_at, va.name_size, length) {
        Ok(n) => n,
        Err(e) => return done(e),
    };
    let data_at = name_at as u64 + va.name_size;
    if length < data_at + va.data_size {
        return done(EFI_BAD_BUFFER_SIZE);
    }
    let data = &body[data_at as usize..(data_at + va.data_size) as usize];

    let old = uv.store.find(&va.guid, &name);
    let mut new = None;
    if va.data_size > 0 {
        let mut var = Variable::new(
            va.guid,
            name.clone(),
            va.attributes & !ATTR_APPEND_WRITE,
            Vec::new(),
        );
        if va.attributes & ATTR_AUTHENTICATED_WRITE_ACCESS != 0 {
            // Deprecated in the UEFI spec; not supported.
            return done(EFI_UNSUPPORTED);
        } else if va.attributes & ATTR_TIME_BASED_AUTHENTICATED_WRITE_ACCESS != 0 {
            let status = auth::check_auth_2(uv, &mut var, &va, &name, data);
            if status != EFI_SUCCESS {
                auth::report_rejected(&name, status);
                return done(status);
            }
            if let Some(i) = old {
                let o = &uv.store.vars[i];
                // No replays: a full write must be newer than the last one.
                if va.attributes & ATTR_APPEND_WRITE == 0
                    && o.time.partial_cmp(&var.time) == Some(std::cmp::Ordering::Greater)
                {
                    auth::report_rejected(&name, EFI_SECURITY_VIOLATION);
                    return done(EFI_SECURITY_VIOLATION);
                }
                // Same signer as before.
                if (!o.digest.is_empty() || !var.digest.is_empty()) && o.digest != var.digest {
                    auth::report_rejected(&name, EFI_SECURITY_VIOLATION);
                    return done(EFI_SECURITY_VIOLATION);
                }
            }
        } else {
            var.data = data.to_vec();
        }
        // An authenticated write with no data deletes the variable.
        if !var.data.is_empty() {
            new = Some(var);
        }
    }

    if old.is_none() && new.is_none() {
        // Deleting a variable that doesn't exist.
        return done(EFI_SUCCESS);
    }

    let status = check_update(uv, old.map(|i| &uv.store.vars[i]), new.as_ref());
    if status != EFI_SUCCESS {
        return done(status);
    }

    if let (true, Some(i), Some(n)) = (va.attributes & ATTR_APPEND_WRITE != 0, old, new.as_mut()) {
        // Appending merges signature lists (only for Secure Boot databases).
        if !auth::is_sb_any(n) {
            return done(EFI_UNSUPPORTED);
        }
        n.data = siglist::merge(&uv.store.vars[i].data, &n.data);
    }

    let mut storage = uv.store.used_storage();
    if let Some(i) = old {
        storage -= uv.store.vars[i].size();
    }
    if let Some(n) = &new {
        storage += n.size();
    }
    if storage > MAX_STORAGE {
        return done(EFI_OUT_OF_RESOURCES);
    }

    // Commit.
    let attributes = new
        .as_ref()
        .map(|n| n.attributes)
        .unwrap_or_else(|| uv.store.vars[old.expect("old or new")].attributes);
    let is_pk = new.as_ref().is_some_and(auth::is_sb_pk);
    if let Some(i) = old {
        uv.store.vars.remove(i);
    }
    if let Some(n) = new {
        uv.store.vars.push(n);
    }
    if is_pk {
        auth::init(uv);
    }
    if attributes & ATTR_NON_VOLATILE != 0 {
        uv.save();
    }
    done(EFI_SUCCESS)
}

/// Access, attribute, policy and Secure Boot checks for a change.
fn check_update(uv: &UefiVars, old: Option<&Variable>, new: Option<&Variable>) -> EfiStatus {
    if let Some(o) = old {
        if !has_access(uv, o) {
            return EFI_ACCESS_DENIED;
        }
    }
    if let Some(n) = new {
        if n.attributes & !ATTR_SUPPORTED != 0 {
            return EFI_UNSUPPORTED;
        }
        if !has_access(uv, n) {
            return EFI_ACCESS_DENIED;
        }
    }
    if let (Some(o), Some(n)) = (old, new) {
        if o.attributes != n.attributes {
            return EFI_INVALID_PARAMETER;
        }
    }
    let target = new.or(old).expect("old or new");
    let status = policy::check(uv, target, new.is_some() && old.is_none());
    if status != EFI_SUCCESS {
        return status;
    }
    auth::check_secure_boot(uv, target)
}

fn query_info(uv: &mut UefiVars, body: &mut [u8]) -> (EfiStatus, u64) {
    let reply = (MVAR + 28) as u64;
    if !fits(uv, reply) {
        return (EFI_BAD_BUFFER_SIZE, MVAR as u64);
    }
    put_u64(body, MVAR, MAX_STORAGE);
    put_u64(body, MVAR + 8, uv.store.free_storage());
    put_u64(body, MVAR + 16, MAX_STORAGE >> 2);
    body[MVAR + 24..MVAR + 28].copy_from_slice(&0u32.to_le_bytes());
    (EFI_SUCCESS, reply)
}

fn payload_size(uv: &mut UefiVars, body: &mut [u8]) -> (EfiStatus, u64) {
    let reply = (MVAR + 8) as u64;
    if !fits(uv, reply) {
        return (EFI_BAD_BUFFER_SIZE, MVAR as u64);
    }
    put_u64(body, MVAR, (uv.buf_size - MM_HDR - MVAR) as u64);
    (EFI_SUCCESS, reply)
}

/// The old variable-lock protocol, done as a lock-now policy.
fn lock_variable(uv: &mut UefiVars, body: &mut [u8], length: u64) -> (EfiStatus, u64) {
    let err = |s| (s, MVAR as u64);
    if length < (MVAR + NEXT) as u64 {
        return err(EFI_BAD_BUFFER_SIZE);
    }
    let guid: super::Guid = body[MVAR..MVAR + 16].try_into().expect("16 bytes");
    let name_size = u64_at(body, MVAR + 16);
    let name_at = MVAR + NEXT;
    let name = match request_name(body, name_at, name_size, length) {
        Ok(n) => n,
        Err(e) => return err(e),
    };
    if policy::ENTRY_HEADER as u64 + name_size > u64::from(u16::MAX) {
        return err(EFI_BAD_BUFFER_SIZE);
    }
    policy::add(uv, policy::Policy::lock_now(guid, &name));
    (EFI_SUCCESS, name_at as u64 + name_size)
}

/// Used by tests: a timestamp-free time.
#[allow(dead_code)]
pub fn zero_time() -> EfiTime {
    EfiTime::default()
}
