// SPDX-License-Identifier: GPL-2.0-or-later
//! Guest physical memory.
//!
//! One page-aligned host allocation backs the guest's RAM. Small VMs have
//! it all at guest physical address 0; RAM beyond [`LOW_RAM_LIMIT`] (where
//! the PCI device window starts) continues at [`HIGH_RAM_START`] (4 GiB),
//! as on a real PC. Hardware backends map each region straight into the
//! guest (KVM: `KVM_SET_USER_MEMORY_REGION`); the emulator reads and writes
//! through the methods below, which translate guest addresses.
//!
//! Guest memory is shared mutable state by nature: the guest, devices and the
//! VMM all touch it. Accesses go through raw pointers with bounds checks,
//! the same model rust-vmm's `vm-memory` uses.

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::ptr::NonNull;

use crate::error::{Error, Result};

pub const PAGE_SIZE: usize = 4096;
/// RAM below 4 GiB ends here (the PCI device window starts at 3 GiB).
pub const LOW_RAM_LIMIT: u64 = 0xC000_0000;
/// The rest of RAM starts at 4 GiB.
pub const HIGH_RAM_START: u64 = 0x1_0000_0000;

/// A contiguous piece of guest RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub guest_addr: u64,
    /// Offset in the host allocation.
    pub host_offset: usize,
    pub size: usize,
}

pub struct GuestMemory {
    ptr: NonNull<u8>,
    layout: Layout,
    /// Bytes at guest address `base`; the rest starts at [`HIGH_RAM_START`].
    low_size: usize,
    /// Guest address of the first byte (0 on PCs; ARM boards put RAM higher).
    base: u64,
    /// Told about every [`write`](Self::write) (devices' DMA), so a JIT can
    /// drop code it translated from those bytes.
    write_hook: std::sync::RwLock<Option<WriteHook>>,
}

/// Called with the guest address and length of each write through
/// [`GuestMemory::write`].
pub type WriteHook = Box<dyn Fn(u64, usize) + Send + Sync>;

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
        Ok(Self {
            ptr,
            layout,
            low_size: size,
            base: 0,
            write_hook: std::sync::RwLock::new(None),
        })
    }

    /// `size` bytes of RAM at guest address `base`, in one piece.
    pub fn new_at(base: u64, size: usize) -> Result<Self> {
        let mut m = Self::new(size)?;
        m.base = base;
        Ok(m)
    }

    /// Guest address of the start of RAM.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// Guest RAM of `size` bytes, laid out like a PC: up to 3 GiB at
    /// address 0, the rest from 4 GiB.
    pub fn new_ram(size: usize) -> Result<Self> {
        let mut m = Self::new(size)?;
        m.low_size = m.size().min(LOW_RAM_LIMIT as usize);
        Ok(m)
    }

    /// Size of guest RAM in bytes.
    pub fn size(&self) -> usize {
        self.layout.size()
    }

    /// Where the first piece of RAM ends.
    pub fn low_end(&self) -> u64 {
        self.base + self.low_size as u64
    }

    /// The pieces of RAM, for mapping and memory maps.
    pub fn regions(&self) -> Vec<Region> {
        let mut r = vec![Region {
            guest_addr: self.base,
            host_offset: 0,
            size: self.low_size,
        }];
        if self.size() > self.low_size {
            r.push(Region {
                guest_addr: HIGH_RAM_START,
                host_offset: self.low_size,
                size: self.size() - self.low_size,
            });
        }
        r
    }

    /// Host address of the start of the allocation (guest address `base`).
    pub fn host_address(&self) -> u64 {
        self.ptr.as_ptr() as u64
    }

    /// The host offset of `len` bytes at guest address `addr`, which must
    /// lie within one region.
    fn check(&self, addr: u64, len: usize) -> Result<usize> {
        let oob = Error::MemoryOutOfRange { addr, len };
        let end = addr.checked_add(len as u64).ok_or(oob)?;
        let low = self.low_size as u64;
        if addr >= self.base && end <= self.base + low {
            return usize::try_from(addr - self.base)
                .map_err(|_| Error::MemoryOutOfRange { addr, len });
        }
        let high_size = (self.size() - self.low_size) as u64;
        if addr >= HIGH_RAM_START && end <= HIGH_RAM_START + high_size && high_size > 0 {
            return Ok((addr - HIGH_RAM_START) as usize + self.low_size);
        }
        Err(Error::MemoryOutOfRange { addr, len })
    }

    /// Host address of `len` bytes of RAM at guest address `addr` (within
    /// one region), for handing guest buffers to host libraries.
    pub fn host_ptr(&self, addr: u64, len: usize) -> Option<u64> {
        self.check(addr, len)
            .ok()
            .map(|off| self.host_address() + off as u64)
    }

    /// Whether `len` bytes at guest address `addr` are RAM (within one region).
    pub fn contains(&self, addr: u64, len: u64) -> bool {
        usize::try_from(len).is_ok_and(|len| self.check(addr, len).is_ok())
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
        if let Some(hook) = self.write_hook.read().expect("hook lock").as_ref() {
            hook(addr, data.len());
        }
        Ok(())
    }

    /// Sets (or with `None` clears) the hook told about every write.
    pub fn set_write_hook(&self, hook: Option<WriteHook>) {
        *self.write_hook.write().expect("hook lock") = hook;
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
    fn ram_past_3g_continues_at_4g() {
        let m = GuestMemory::new_ram(4 << 30).unwrap();
        let r = m.regions();
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].guest_addr, r[0].size), (0, LOW_RAM_LIMIT as usize));
        assert_eq!(
            (r[1].guest_addr, r[1].host_offset),
            (HIGH_RAM_START, LOW_RAM_LIMIT as usize)
        );
        assert_eq!(r[1].size, 1 << 30);
        assert_eq!(m.low_end(), LOW_RAM_LIMIT);
        // The device window isn't RAM.
        assert!(m.write_u8(LOW_RAM_LIMIT, 1).is_err());
        assert!(m.write_u8(HIGH_RAM_START - 1, 1).is_err());
        // Accesses can't straddle the hole.
        assert!(m.read(LOW_RAM_LIMIT - 2, &mut [0u8; 4]).is_err());
        m.write_u8(HIGH_RAM_START, 0xAB).unwrap();
        m.write_u8(HIGH_RAM_START + (1 << 30) - 1, 0xCD).unwrap();
        assert!(m.write_u8(HIGH_RAM_START + (1 << 30), 0).is_err());
        assert_eq!(m.read_u8(HIGH_RAM_START).unwrap(), 0xAB);
        // Virtio rings may live in high RAM (the bound isn't the RAM size).
        assert!(m.contains(HIGH_RAM_START + (1 << 30) - 4096, 4096));
        assert!(!m.contains(HIGH_RAM_START + (1 << 30) - 4096, 4097));
        // A small VM is all low RAM.
        let small = GuestMemory::new_ram(1 << 30).unwrap();
        assert_eq!(small.regions().len(), 1);
    }

    #[test]
    fn rounds_up_and_is_page_aligned() {
        let mem = GuestMemory::new(5000).unwrap();
        assert_eq!(mem.size(), 8192);
        assert!(mem.contains(0, 8192));
        assert!(!mem.contains(8000, 200));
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
