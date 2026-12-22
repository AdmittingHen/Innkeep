// SPDX-License-Identifier: GPL-2.0-or-later
//! The UEFI variable service: the VM's UEFI variables live here, in the
//! hypervisor, instead of in a flash chip the guest can write. Firmware
//! (edk2's VirtMmCommunicationDxe + VariableSmmRuntimeDxe) sends each
//! variable request to this device, which checks access rules, variable
//! policies and the signatures on authenticated writes (Secure Boot keys)
//! before changing anything. So a guest OS, even a compromised one, can't
//! replace the Secure Boot keys without a valid signature: the protection
//! real hardware gets from SMM.
//!
//! This is a port of QEMU's `uefi-vars` device (hw/uefi), with the same
//! register interface and JSON storage format, so tools that edit QEMU
//! variable stores (virt-fw-vars --output-json) work with Innkeep's.

mod auth;
mod pkcs7;
mod policy;
mod siglist;
mod store;
mod vars;

use std::path::PathBuf;
use std::sync::Arc;

use crate::bus::{DeviceAction, MmioDevice};
use crate::memory::GuestMemory;

pub use store::{Variable, VariableStore};

/// Where Innkeep's firmware build looks for the device.
pub const UEFI_VARS_BASE: u64 = 0xFEF0_0000;
pub const UEFI_VARS_SIZE: u64 = 0x1000;

// Registers.
const REG_MAGIC: u64 = 0x00;
const REG_CMD_STS: u64 = 0x02;
const REG_BUFFER_SIZE: u64 = 0x04;
const REG_DMA_BUFFER_ADDR_LO: u64 = 0x08;
const REG_DMA_BUFFER_ADDR_HI: u64 = 0x0C;
const REG_FLAGS: u64 = 0x1C;
const MAGIC_VALUE: u16 = 0xEF1;

const CMD_RESET: u16 = 0x01;
const CMD_DMA_MM: u16 = 0x02;

const STS_SUCCESS: u16 = 0x00;
const STS_ERR_NOT_SUPPORTED: u16 = 0x11;
const STS_ERR_BAD_BUFFER_SIZE: u16 = 0x12;

/// Largest request buffer.
pub const MAX_BUFFER_SIZE: usize = 64 * 1024;
/// Storage for variables and policies.
pub const MAX_STORAGE: u64 = 256 * 1024;

/// A GUID in its in-memory (little-endian fields) byte order.
pub type Guid = [u8; 16];

/// Builds a GUID from its usual written form's numbers.
pub const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Guid {
    let a = d1.to_le_bytes();
    let b = d2.to_le_bytes();
    let c = d3.to_le_bytes();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4], d4[5],
        d4[6], d4[7],
    ]
}

pub const EFI_GLOBAL_VARIABLE: Guid = guid(
    0x8be4df61,
    0x93ca,
    0x11d2,
    [0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c],
);
pub const EFI_IMAGE_SECURITY_DATABASE: Guid = guid(
    0xd719b2cb,
    0x3d3a,
    0x4596,
    [0xa3, 0xbc, 0xda, 0xd0, 0x0e, 0x67, 0x65, 0x6f],
);
pub const EFI_CUSTOM_MODE_ENABLE: Guid = guid(
    0xc076ec0c,
    0x7028,
    0x4399,
    [0xa0, 0x72, 0x71, 0xee, 0x5c, 0x44, 0x8b, 0x9f],
);
pub const EFI_SECURE_BOOT_ENABLE_DISABLE: Guid = guid(
    0xf0a30bc7,
    0xaf08,
    0x4556,
    [0x99, 0xc4, 0x00, 0x10, 0x09, 0xc9, 0x3a, 0x44],
);
pub const EFI_CERT_SHA256: Guid = guid(
    0xc1c41626,
    0x504c,
    0x4092,
    [0xac, 0xa9, 0x41, 0xf9, 0x36, 0x93, 0x43, 0x28],
);
pub const EFI_CERT_SHA384: Guid = guid(
    0xff3e5307,
    0x9fd0,
    0x48c9,
    [0x85, 0xf1, 0x8a, 0xd5, 0x6c, 0x70, 0x1e, 0x01],
);
pub const EFI_CERT_SHA512: Guid = guid(
    0x093e0fae,
    0xa6c4,
    0x4f50,
    [0x9f, 0x1b, 0xd4, 0x1e, 0x2b, 0x89, 0xc1, 0x9a],
);
pub const EFI_CERT_RSA2048: Guid = guid(
    0x3c5766e8,
    0x269c,
    0x4e34,
    [0xaa, 0x14, 0xed, 0x77, 0x6e, 0x85, 0xb3, 0xb6],
);
pub const EFI_CERT_X509: Guid = guid(
    0xa5c059a1,
    0x94e4,
    0x4aa7,
    [0x87, 0xb5, 0xab, 0x15, 0x5c, 0x2b, 0xf0, 0x72],
);
pub const EFI_CERT_TYPE_PKCS7: Guid = guid(
    0x4aafd29d,
    0x68df,
    0x49ee,
    [0x8a, 0xa9, 0x34, 0x7d, 0x37, 0x56, 0x65, 0xa7],
);
const EFI_SMM_VARIABLE_PROTOCOL: Guid = guid(
    0xed32d533,
    0x99e6,
    0x4209,
    [0x9c, 0xc0, 0x2d, 0x72, 0xcd, 0xd9, 0x98, 0xa7],
);
const VAR_CHECK_POLICY_MMI_HANDLER: Guid = guid(
    0xda1b0d11,
    0xd1a7,
    0x46c4,
    [0x9d, 0xc9, 0xf3, 0x71, 0x48, 0x75, 0xc6, 0xeb],
);
const EFI_END_OF_DXE_EVENT_GROUP: Guid = guid(
    0x02ce967a,
    0xdd7e,
    0x4ffc,
    [0x9e, 0xe7, 0x81, 0x0c, 0xf0, 0x47, 0x08, 0x80],
);
const EFI_EVENT_READY_TO_BOOT: Guid = guid(
    0x7ce88fb3,
    0x4bd7,
    0x4679,
    [0x87, 0xa8, 0xa8, 0xd8, 0xde, 0xe5, 0x0d, 0x2b],
);
const EFI_EVENT_EXIT_BOOT_SERVICES: Guid = guid(
    0x27abf055,
    0xb1b8,
    0x4c26,
    [0x80, 0x48, 0x74, 0x8f, 0x37, 0xba, 0xa2, 0xdf],
);

// EFI status codes.
pub type EfiStatus = u64;
const fn err(code: u64) -> EfiStatus {
    (1 << 63) | code
}
pub const EFI_SUCCESS: EfiStatus = 0;
pub const EFI_INVALID_PARAMETER: EfiStatus = err(2);
pub const EFI_UNSUPPORTED: EfiStatus = err(3);
pub const EFI_BAD_BUFFER_SIZE: EfiStatus = err(4);
pub const EFI_BUFFER_TOO_SMALL: EfiStatus = err(5);
pub const EFI_WRITE_PROTECTED: EfiStatus = err(8);
pub const EFI_OUT_OF_RESOURCES: EfiStatus = err(9);
pub const EFI_NOT_FOUND: EfiStatus = err(14);
pub const EFI_ACCESS_DENIED: EfiStatus = err(15);
pub const EFI_ALREADY_STARTED: EfiStatus = err(20);
pub const EFI_SECURITY_VIOLATION: EfiStatus = err(26);

// Variable attributes.
pub const ATTR_NON_VOLATILE: u32 = 0x01;
pub const ATTR_BOOTSERVICE_ACCESS: u32 = 0x02;
pub const ATTR_RUNTIME_ACCESS: u32 = 0x04;
pub const ATTR_HARDWARE_ERROR_RECORD: u32 = 0x08;
pub const ATTR_AUTHENTICATED_WRITE_ACCESS: u32 = 0x10;
pub const ATTR_TIME_BASED_AUTHENTICATED_WRITE_ACCESS: u32 = 0x20;
pub const ATTR_APPEND_WRITE: u32 = 0x40;
const ATTR_SUPPORTED: u32 = ATTR_NON_VOLATILE
    | ATTR_BOOTSERVICE_ACCESS
    | ATTR_RUNTIME_ACCESS
    | ATTR_HARDWARE_ERROR_RECORD
    | ATTR_TIME_BASED_AUTHENTICATED_WRITE_ACCESS
    | ATTR_APPEND_WRITE;

/// A UCS-2 name as stored: the bytes, including the terminating NUL.
pub type Name = Vec<u16>;

/// `name` (UTF-8) as a NUL-terminated UCS-2 name.
pub fn ucs2(name: &str) -> Name {
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Reads a UCS-2 string of `bytes` bytes.
fn read_ucs2(b: &[u8]) -> Name {
    b.chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect()
}

fn ucs2_bytes(name: &[u16]) -> Vec<u8> {
    name.iter().flat_map(|c| c.to_le_bytes()).collect()
}

/// Is `s` a valid name: no surrogates, and (if required) a NUL in it?
fn str_is_valid(s: &[u16], must_be_terminated: bool) -> bool {
    for &c in s {
        match c {
            0 => return true,
            0xD800..=0xDFFF => return false,
            _ => {}
        }
    }
    !must_be_terminated
}

fn strlen(s: &[u16]) -> usize {
    s.iter().position(|&c| c == 0).unwrap_or(s.len())
}

/// Compares names up to their NULs. With `wildcards`, a `#` in `a` matches
/// any hex digit in `b` (variable policies use this).
fn str_equal_ex(a: &[u16], b: &[u16], wildcards: bool) -> bool {
    let mut i = 0;
    loop {
        let ca = a.get(i).copied().unwrap_or(0);
        let cb = b.get(i).copied().unwrap_or(0);
        if ca == 0 && cb == 0 {
            return true;
        }
        if wildcards && ca == u16::from(b'#') {
            if !char::from_u32(u32::from(cb)).is_some_and(|c| c.is_ascii_hexdigit()) {
                return false;
            }
        } else if ca != cb {
            return false;
        }
        i += 1;
    }
}

fn str_equal(a: &[u16], b: &[u16]) -> bool {
    str_equal_ex(a, b, false)
}

/// An `EFI_TIME`, kept as its 16 bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EfiTime(pub [u8; 16]);

impl EfiTime {
    /// Compares year, month, day, hour, minute, second, nanosecond.
    fn key(&self) -> (u16, u8, u8, u8, u8, u8, u32) {
        let b = &self.0;
        (
            u16::from_le_bytes([b[0], b[1]]),
            b[2],
            b[3],
            b[4],
            b[5],
            b[6],
            u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        )
    }
}

impl PartialOrd for EfiTime {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.key().cmp(&other.key()))
    }
}

/// The variable service.
pub struct UefiVars {
    mem: Arc<GuestMemory>,
    store: VariableStore,
    /// Saved here after every change of a non-volatile variable.
    file: Option<PathBuf>,
    sts: u16,
    buf_size: usize,
    buf_addr: u64,
    /// Boot phase: set by the firmware's notifications.
    end_of_dxe: bool,
    exit_boot_service: bool,
    policy_locked: bool,
}

impl UefiVars {
    /// A service holding `store`, saving to `file` when given.
    pub fn new(mem: Arc<GuestMemory>, store: VariableStore, file: Option<PathBuf>) -> Self {
        let mut uv = Self {
            mem,
            store,
            file,
            sts: 0,
            buf_size: 0,
            buf_addr: 0,
            end_of_dxe: false,
            exit_boot_service: false,
            policy_locked: false,
        };
        uv.hard_reset();
        uv
    }

    /// The variables (for saving across a VM restart).
    pub fn store(&self) -> &VariableStore {
        &self.store
    }

    /// Machine reset: volatile variables and policies go; Secure Boot state
    /// is recomputed.
    pub fn hard_reset(&mut self) {
        self.buf_size = 0;
        self.buf_addr = 0;
        self.end_of_dxe = false;
        self.exit_boot_service = false;
        self.policy_locked = false;
        self.store.clear_volatile();
        self.store.policies.clear();
        auth::init(self);
    }

    fn save(&self) {
        if let Some(path) = &self.file {
            if let Err(e) = self.store.save_json(path) {
                eprintln!(
                    "[innkeep] cannot save UEFI variables to {}: {e}",
                    path.display()
                );
            }
        }
    }

    fn command(&mut self, cmd: u16) -> u16 {
        match cmd {
            CMD_RESET => {
                self.buf_size = 0;
                self.buf_addr = 0;
                STS_SUCCESS
            }
            CMD_DMA_MM => self.mm_request(),
            _ => STS_ERR_NOT_SUPPORTED,
        }
    }

    /// Reads the request from guest memory, runs it, writes the reply back.
    fn mm_request(&mut self) -> u16 {
        const HDR: usize = 24; // GUID + u64 length
        if self.buf_size < HDR {
            return STS_ERR_BAD_BUFFER_SIZE;
        }
        let mut hdr = [0u8; HDR];
        if self.mem.read(self.buf_addr, &mut hdr).is_err() {
            return STS_ERR_BAD_BUFFER_SIZE;
        }
        let length = u64::from_le_bytes(hdr[16..24].try_into().expect("8 bytes"));
        let Some(size) = (HDR as u64).checked_add(length) else {
            return STS_ERR_BAD_BUFFER_SIZE;
        };
        if size > self.buf_size as u64 {
            return STS_ERR_BAD_BUFFER_SIZE;
        }
        // The whole buffer, zero past the request.
        let mut buf = vec![0u8; self.buf_size];
        if self
            .mem
            .read(self.buf_addr, &mut buf[..size as usize])
            .is_err()
        {
            return STS_ERR_BAD_BUFFER_SIZE;
        }
        let guid: Guid = buf[..16].try_into().expect("16 bytes");
        let body = &mut buf[HDR..];
        let length = length as usize;
        let sts = match guid {
            EFI_SMM_VARIABLE_PROTOCOL => vars::dispatch(self, body, length),
            VAR_CHECK_POLICY_MMI_HANDLER => policy::dispatch(self, body, length),
            EFI_END_OF_DXE_EVENT_GROUP => {
                self.end_of_dxe = true;
                STS_SUCCESS
            }
            EFI_EVENT_READY_TO_BOOT => STS_SUCCESS,
            EFI_EVENT_EXIT_BOOT_SERVICES => {
                self.exit_boot_service = true;
                STS_SUCCESS
            }
            _ => STS_ERR_NOT_SUPPORTED,
        };
        if sts == STS_ERR_BAD_BUFFER_SIZE {
            return sts;
        }
        let _ = self.mem.write(self.buf_addr, &buf[..size as usize]);
        sts
    }

    fn read_reg(&self, off: u64) -> u64 {
        match off {
            REG_MAGIC => u64::from(MAGIC_VALUE),
            REG_CMD_STS => u64::from(self.sts),
            REG_BUFFER_SIZE => self.buf_size as u64,
            REG_DMA_BUFFER_ADDR_LO => self.buf_addr & 0xFFFF_FFFF,
            REG_DMA_BUFFER_ADDR_HI => self.buf_addr >> 32,
            REG_FLAGS => 0, // DMA transfers
            _ => u64::MAX,
        }
    }

    fn write_reg(&mut self, off: u64, v: u64) {
        match off {
            REG_CMD_STS => self.sts = self.command(v as u16),
            REG_BUFFER_SIZE => self.buf_size = (v as usize).min(MAX_BUFFER_SIZE),
            REG_DMA_BUFFER_ADDR_LO => {
                self.buf_addr = (self.buf_addr & !0xFFFF_FFFF) | (v & 0xFFFF_FFFF);
            }
            REG_DMA_BUFFER_ADDR_HI => {
                self.buf_addr = (self.buf_addr & 0xFFFF_FFFF) | ((v & 0xFFFF_FFFF) << 32);
            }
            _ => {}
        }
    }
}

impl MmioDevice for UefiVars {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let v = self.read_reg(offset).to_le_bytes();
        let n = data.len().min(8);
        data[..n].copy_from_slice(&v[..n]);
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        let mut v = [0u8; 8];
        let n = data.len().min(8);
        v[..n].copy_from_slice(&data[..n]);
        self.write_reg(offset, u64::from_le_bytes(v));
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests;
