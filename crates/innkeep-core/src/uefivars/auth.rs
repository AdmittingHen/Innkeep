// SPDX-License-Identifier: GPL-2.0-or-later
//! Secure Boot and authenticated variables (UEFI spec 8.2.2,
//! EFI_VARIABLE_AUTHENTICATION_2):
//! - PK can be replaced only with a signature from the current PK (or set
//!   freely in setup mode, when no PK exists);
//! - KEK needs a PK signature; db and dbx need a KEK (or PK) signature;
//! - other time-based authenticated variables are tied to whoever first
//!   signed them.
//!
//! The service also keeps the derived variables firmware and OSes read:
//! SetupMode, SecureBoot, SecureBootEnable, CustomMode, SignatureSupport,
//! VendorKeys.

use super::pkcs7::{self, Trust};
use super::store::Variable;
use super::vars::Access;
use super::{
    str_equal, ucs2, EfiStatus, EfiTime, Name, UefiVars, ATTR_BOOTSERVICE_ACCESS,
    ATTR_NON_VOLATILE, ATTR_RUNTIME_ACCESS, ATTR_TIME_BASED_AUTHENTICATED_WRITE_ACCESS,
    EFI_CERT_RSA2048, EFI_CERT_SHA256, EFI_CERT_SHA384, EFI_CERT_SHA512, EFI_CERT_TYPE_PKCS7,
    EFI_CERT_X509, EFI_CUSTOM_MODE_ENABLE, EFI_GLOBAL_VARIABLE, EFI_IMAGE_SECURITY_DATABASE,
    EFI_INVALID_PARAMETER, EFI_SECURE_BOOT_ENABLE_DISABLE, EFI_SECURITY_VIOLATION, EFI_SUCCESS,
    EFI_UNSUPPORTED, EFI_WRITE_PROTECTED,
};

const SIGDB_ATTRS: u32 = ATTR_NON_VOLATILE
    | ATTR_BOOTSERVICE_ACCESS
    | ATTR_RUNTIME_ACCESS
    | ATTR_TIME_BASED_AUTHENTICATED_WRITE_ACCESS;

/// EFI_VARIABLE_AUTHENTICATION_2 up to the certificate data: timestamp,
/// then WIN_CERTIFICATE_UEFI_GUID's length, revision, type and GUID.
const AUTH2: usize = 40;
const WIN_CERT_HEADER: usize = AUTH2 - 16;
const WIN_CERT_TYPE_EFI_GUID: u16 = 0x0EF1;

const SETUP_MODE: u8 = 1;
const USER_MODE: u8 = 0;

fn is(var: &Variable, guid: &super::Guid, name: &str) -> bool {
    var.guid == *guid && str_equal(&var.name, &ucs2(name))
}

pub fn is_sb_pk(var: &Variable) -> bool {
    is(var, &EFI_GLOBAL_VARIABLE, "PK")
}

fn is_sb_kek(var: &Variable) -> bool {
    is(var, &EFI_GLOBAL_VARIABLE, "KEK")
}

fn is_sb_db(var: &Variable) -> bool {
    is(var, &EFI_IMAGE_SECURITY_DATABASE, "db") || is(var, &EFI_IMAGE_SECURITY_DATABASE, "dbx")
}

pub fn is_sb_any(var: &Variable) -> bool {
    is_sb_pk(var) || is_sb_kek(var) || is_sb_db(var)
}

fn flag(uv: &UefiVars, guid: &super::Guid, name: &str) -> Option<u8> {
    uv.store
        .get(guid, &ucs2(name))
        .and_then(|v| v.data.first().copied())
}

fn setup_mode(uv: &UefiVars) -> bool {
    flag(uv, &EFI_GLOBAL_VARIABLE, "SetupMode") == Some(SETUP_MODE)
}

fn custom_mode(uv: &UefiVars) -> bool {
    flag(uv, &EFI_CUSTOM_MODE_ENABLE, "CustomMode") == Some(1)
}

/// The key list that may sign an update of `var`: PK for PK and KEK, KEK
/// for db and dbx.
fn signers(uv: &UefiVars, var: &Variable) -> Option<Vec<u8>> {
    let key = if is_sb_pk(var) || is_sb_kek(var) {
        "PK"
    } else if is_sb_db(var) {
        "KEK"
    } else {
        return None;
    };
    uv.store
        .get(&EFI_GLOBAL_VARIABLE, &ucs2(key))
        .map(|v| v.data.clone())
}

/// Logs a refused authenticated write (a sign of tampering or a bad tool).
pub fn report_rejected(name: &Name, status: EfiStatus) {
    let n = super::strlen(name);
    let why = if status == EFI_SECURITY_VIOLATION {
        "signature not valid"
    } else {
        "malformed"
    };
    eprintln!(
        "[innkeep] UEFI variables: refused an authenticated write to {} ({why})",
        String::from_utf16_lossy(&name[..n])
    );
}

/// What the signature covers: name (no NUL), vendor GUID, attributes,
/// timestamp, and the new data.
fn signed_bytes(va: &Access, name: &Name, timestamp: &[u8], content: &[u8]) -> Vec<u8> {
    let n = super::strlen(name);
    let mut out = super::ucs2_bytes(&name[..n]);
    out.extend_from_slice(&va.guid);
    out.extend(va.attributes.to_le_bytes());
    out.extend_from_slice(timestamp);
    out.extend_from_slice(content);
    out
}

/// Checks an EFI_VARIABLE_AUTHENTICATION_2 write and, if it's good, fills
/// in `var`'s data, timestamp and (for non-Secure-Boot variables) digest.
pub fn check_auth_2(
    uv: &UefiVars,
    var: &mut Variable,
    va: &Access,
    name: &Name,
    data: &[u8],
) -> EfiStatus {
    if data.len() < AUTH2 {
        return EFI_SECURITY_VIOLATION;
    }
    let timestamp = &data[..16];
    let hdr_length = u32::from_le_bytes(data[16..20].try_into().expect("4 bytes")) as usize;
    let revision = u16::from_le_bytes([data[20], data[21]]);
    let cert_type = u16::from_le_bytes([data[22], data[23]]);
    if hdr_length < WIN_CERT_HEADER {
        return EFI_SECURITY_VIOLATION;
    }
    let Some(data_offset) = 16usize.checked_add(hdr_length) else {
        return EFI_SECURITY_VIOLATION;
    };
    if data.len() < data_offset {
        return EFI_SECURITY_VIOLATION;
    }
    if revision != 0x0200
        || cert_type != WIN_CERT_TYPE_EFI_GUID
        || data[24..40] != EFI_CERT_TYPE_PKCS7
    {
        return EFI_UNSUPPORTED;
    }
    let signature = &data[AUTH2..data_offset];
    let content = &data[data_offset..];
    let to_check = signed_bytes(va, name, timestamp, content);

    if is_sb_any(var) {
        let status = check_sb(uv, var, signature, &to_check, content);
        if status != EFI_SUCCESS {
            return status;
        }
    } else {
        match pkcs7::verify(signature, &to_check, Trust::FirstSigner) {
            Ok(Some(digest)) => var.digest = digest,
            Ok(None) => return EFI_SECURITY_VIOLATION,
            Err(e) => {
                eprintln!("[innkeep] UEFI variables: signature check failed: {}", e.0);
                return EFI_SECURITY_VIOLATION;
            }
        }
    }
    var.time = EfiTime(timestamp.try_into().expect("16 bytes"));
    var.data = content.to_vec();
    EFI_SUCCESS
}

fn check_sb(
    uv: &UefiVars,
    var: &Variable,
    signature: &[u8],
    to_check: &[u8],
    content: &[u8],
) -> EfiStatus {
    if custom_mode(uv) {
        // Custom mode: the platform owner is changing keys in setup.
        return EFI_SUCCESS;
    }
    if setup_mode(uv) && !is_sb_pk(var) {
        // Setup mode: anything but PK goes in without a signature.
        return EFI_SUCCESS;
    }
    if signature.is_empty() {
        return EFI_SECURITY_VIOLATION;
    }
    let anchors = match signers(uv, var) {
        Some(list) => super::siglist::certificates(&list),
        None if setup_mode(uv) && is_sb_pk(var) => {
            // Enrolling the first PK. edk2's PcdRequireSelfSignedPk is off
            // in OVMF builds, so it needn't be self-signed.
            let _ = content;
            return EFI_SUCCESS;
        }
        None => return EFI_SECURITY_VIOLATION,
    };
    match pkcs7::verify(signature, to_check, Trust::Anchors(&anchors)) {
        Ok(_) => EFI_SUCCESS,
        Err(e) => {
            eprintln!("[innkeep] UEFI variables: signature check failed: {}", e.0);
            EFI_SECURITY_VIOLATION
        }
    }
}

/// Rules that apply whatever the signature: Secure Boot databases need
/// their standard attributes, and SetupMode is read-only.
pub fn check_secure_boot(_uv: &UefiVars, var: &Variable) -> EfiStatus {
    if is_sb_any(var) && var.attributes != SIGDB_ATTRS {
        return EFI_INVALID_PARAMETER;
    }
    if is(var, &EFI_GLOBAL_VARIABLE, "SetupMode") {
        return EFI_WRITE_PROTECTED;
    }
    EFI_SUCCESS
}

/// Recomputes the derived Secure Boot variables (at reset, and when PK
/// changes).
pub fn init(uv: &mut UefiVars) {
    let bs_rt = ATTR_BOOTSERVICE_ACCESS | ATTR_RUNTIME_ACCESS;
    let has_pk = uv.store.get(&EFI_GLOBAL_VARIABLE, &ucs2("PK")).is_some();
    let mode = if has_pk { USER_MODE } else { SETUP_MODE };
    uv.store
        .set(EFI_GLOBAL_VARIABLE, "SetupMode", bs_rt, vec![mode]);

    let sigs: Vec<u8> = [
        EFI_CERT_SHA256,
        EFI_CERT_SHA384,
        EFI_CERT_SHA512,
        EFI_CERT_RSA2048,
        EFI_CERT_X509,
    ]
    .concat();
    uv.store
        .set(EFI_GLOBAL_VARIABLE, "SignatureSupport", bs_rt, sigs);

    // SecureBootEnable: the user's switch (defaults to on once a PK exists).
    let mut sbe = 0;
    match flag(uv, &EFI_SECURE_BOOT_ENABLE_DISABLE, "SecureBootEnable") {
        Some(v) if mode == USER_MODE => sbe = v,
        Some(_) => {}
        None if mode == USER_MODE => {
            sbe = 1;
            uv.store.set(
                EFI_SECURE_BOOT_ENABLE_DISABLE,
                "SecureBootEnable",
                ATTR_NON_VOLATILE | ATTR_BOOTSERVICE_ACCESS,
                vec![1],
            );
        }
        None => {}
    }
    let sb = u8::from(sbe == 1 && mode == USER_MODE);
    uv.store
        .set(EFI_GLOBAL_VARIABLE, "SecureBoot", bs_rt, vec![sb]);
    uv.store.set(
        EFI_CUSTOM_MODE_ENABLE,
        "CustomMode",
        ATTR_NON_VOLATILE | ATTR_BOOTSERVICE_ACCESS,
        vec![0],
    );
    uv.store.set(
        EFI_GLOBAL_VARIABLE,
        "VendorKeysNv",
        ATTR_NON_VOLATILE | ATTR_BOOTSERVICE_ACCESS | ATTR_TIME_BASED_AUTHENTICATED_WRITE_ACCESS,
        vec![0],
    );
    uv.store
        .set(EFI_GLOBAL_VARIABLE, "VendorKeys", bs_rt, vec![0]);
    uv.save();
}
