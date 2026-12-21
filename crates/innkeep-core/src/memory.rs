// SPDX-License-Identifier: GPL-2.0-or-later
//! Guest physical memory.
//!
//! One page-aligned host allocation backs the guest's RAM starting at guest
//! physical address 0. Hardware backends map it straight into the guest
//! (KVM: `KVM_SET_USER_MEMORY_REGION`); the emulator reads and writes it
//! through the methods below.
//!
//! Guest memory is shared mutable state by nature: the guest, devices and the
//! VMM all touch it. Accesses go through raw pointers with bounds checks,
//! the same model rust-vmm's `vm-memory` uses.

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::ptr::NonNull;

use crate::error::{Error, Result};

pub const PAGE_SIZE: usize = 4096;

pub struct GuestMemory {
    ptr: NonNull<u8>,
    layout: Layout,
}

// SAFETY: the allocation is owned by this struct for its whole life and never
// reallocated. Concurrent access from vCPU threads is the same hazard real
// hardware has; callers synchronise at the device level.
unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    /// Allocates `size` bytes of zeroed guest RAM, rounded up to whole pages.
    pub fn new(size: usize) -> Result<Self> {
        let size = size.max(PAGE_SIZE).div_ceil(PAGE_SIZE) * PAGE_SIZE;
        let layout =
            Layout::from_size_align(size, PAGE_SIZE).map_err(|_| Error::MemoryAllocation(size))?;
        // SAFETY: layout has non-zero size.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).ok_or(Error::MemoryAllocation(size))?;
        Ok(Self { ptr, layout })
    }

    /// Size of guest RAM in bytes.
    pub fn size(&self) -> usize {
        self.layout.size()
    }

    /// Host address of guest physical address 0, for hardware backends.
    pub fn host_address(&self) -> u64 {
        self.ptr.as_ptr() as u64
    }

    fn check(&self, addr: u64, len: usize) -> Result<usize> {
        let start = usize::try_from(addr).map_err(|_| Error::MemoryOutOfRange { addr, len })?;
        match start.checked_add(len) {
            Some(end) if end <= self.size() => Ok(start),
            _ => Err(Error::MemoryOutOfRange { addr, len }),
        }
    }

    pub fn read(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        let start = self.check(addr, buf.len())?;
        // SAFETY: range checked above; source and destination cannot overlap
        // because `buf` is a Rust reference outside guest memory.
        unsafe {
            std::ptr::copy_nonoverlapping(self.ptr.as_ptr().add(start), buf.as_mut_ptr(), buf.len())
        };
        Ok(())
    }

    pub fn write(&self, addr: u64, data: &[u8]) -> Result<()> {
        let start = self.check(addr, data.len())?;
        // SAFETY: range checked above.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.as_ptr().add(start), data.len())
        };
        Ok(())
    }

    pub fn read_u8(&self, addr: u64) -> Result<u8> {
        let mut b = [0u8; 1];
        self.read(addr, &mut b)?;
        Ok(b[0])
    }

    pub fn read_u16(&self, addr: u64) -> Result<u16> {
        let mut b = [0u8; 2];
        self.read(addr, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    pub fn write_u8(&self, addr: u64, value: u8) -> Result<()> {
        self.write(addr, &[value])
    }

    pub fn write_u16(&self, addr: u64, value: u16) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this exact layout.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

impl std::fmt::Debug for GuestMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestMemory")
            .field("size", &self.size())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_up_and_is_page_aligned() {
        let mem = GuestMemory::new(5000).unwrap();
        assert_eq!(mem.size(), 8192);
        assert_eq!(mem.host_address() as usize % PAGE_SIZE, 0);
    }

    #[test]
    fn read_write_round_trip_and_bounds() {
        let mem = GuestMemory::new(PAGE_SIZE).unwrap();
        mem.write_u16(0x10, 0xBEEF).unwrap();
        assert_eq!(mem.read_u16(0x10).unwrap(), 0xBEEF);
        assert_eq!(mem.read_u8(0x10).unwrap(), 0xEF);
        assert!(mem.write_u8(PAGE_SIZE as u64, 1).is_err());
        assert!(mem.read_u16(PAGE_SIZE as u64 - 1).is_err());
        assert!(mem.read_u8(u64::MAX).is_err());
    }
}
