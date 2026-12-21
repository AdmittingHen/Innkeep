// SPDX-License-Identifier: GPL-2.0-or-later
use thiserror::Error;

/// Errors shared by the core and every backend.
#[derive(Debug, Error)]
pub enum Error {
    #[error("backend `{0}` is not available on this host: {1}")]
    BackendUnavailable(&'static str, String),

    #[error("guest memory access out of range: address {addr:#x}, length {len}")]
    MemoryOutOfRange { addr: u64, len: usize },

    #[error("could not allocate {0} bytes of guest memory")]
    MemoryAllocation(usize),

    #[error(
        "guest executed an unsupported instruction at {cs:04x}:{ip:04x} (opcode {opcode:#04x})"
    )]
    UnsupportedInstruction { cs: u16, ip: u16, opcode: u8 },

    #[error("guest triggered a CPU fault: {0}")]
    GuestFault(String),

    #[error("hypervisor error: {0}")]
    Hypervisor(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
