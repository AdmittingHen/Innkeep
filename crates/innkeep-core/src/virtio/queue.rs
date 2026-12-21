// SPDX-License-Identifier: GPL-2.0-or-later
//! Split virtqueues (virtio 1.x, section 2.7).
//!
//! The guest driver puts buffer chains in the descriptor table and their
//! head indexes in the available ring; the device takes them, does the
//! work and returns the heads through the used ring.

use std::sync::atomic::{fence, Ordering};

use crate::memory::GuestMemory;

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;

/// One buffer in a chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    /// The device writes this buffer (otherwise it only reads it).
    pub writable: bool,
}

/// A request from the driver: a chain of buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescriptorChain {
    pub head: u16,
    pub descriptors: Vec<Descriptor>,
}

impl DescriptorChain {
    /// The buffers the device reads, in order.
    pub fn readable(&self) -> impl Iterator<Item = &Descriptor> {
        self.descriptors.iter().filter(|d| !d.writable)
    }

    /// The buffers the device writes, in order.
    pub fn writable(&self) -> impl Iterator<Item = &Descriptor> {
        self.descriptors.iter().filter(|d| d.writable)
    }

    /// Copies all readable bytes into one buffer (bounded by `limit`).
    pub fn read_all(&self, mem: &GuestMemory, limit: usize) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for d in self.readable() {
            let len = d.len as usize;
            if out.len() + len > limit {
                return None;
            }
            let start = out.len();
            out.resize(start + len, 0);
            mem.read(d.addr, &mut out[start..]).ok()?;
        }
        Some(out)
    }

    /// Writes `data` across the writable buffers; returns bytes written.
    pub fn write_all(&self, mem: &GuestMemory, data: &[u8]) -> usize {
        let mut done = 0;
        for d in self.writable() {
            if done == data.len() {
                break;
            }
            let n = (d.len as usize).min(data.len() - done);
            if mem.write(d.addr, &data[done..done + n]).is_err() {
                break;
            }
            done += n;
        }
        done
    }
}

#[derive(Debug, Clone, Default)]
pub struct Queue {
    /// Largest size the device supports.
    pub max_size: u16,
    /// Size the driver chose (a power of two, at most `max_size`).
    pub size: u16,
    pub ready: bool,
    pub desc_table: u64,
    pub avail_ring: u64,
    pub used_ring: u64,
    next_avail: u16,
    next_used: u16,
}

impl Queue {
    pub fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            ..Default::default()
        }
    }

    /// Back to the state after a device reset.
    pub fn reset(&mut self) {
        *self = Self::new(self.max_size);
    }

    fn is_valid(&self, mem: &GuestMemory) -> bool {
        let size = u64::from(self.size);
        self.ready
            && self.size > 0
            && self.size <= self.max_size
            && self.size.is_power_of_two()
            && self.desc_table + 16 * size <= mem.size() as u64
            && self.avail_ring + 6 + 2 * size <= mem.size() as u64
            && self.used_ring + 6 + 8 * size <= mem.size() as u64
    }

    /// Takes the next request the driver made available, if any.
    pub fn pop(&mut self, mem: &GuestMemory) -> Option<DescriptorChain> {
        if !self.is_valid(mem) {
            return None;
        }
        let avail_idx = mem.read_u16(self.avail_ring + 2).ok()?;
        if avail_idx == self.next_avail {
            return None;
        }
        // Read the ring entry only after seeing the index move.
        fence(Ordering::Acquire);
        let slot = u64::from(self.next_avail % self.size);
        let head = mem.read_u16(self.avail_ring + 4 + 2 * slot).ok()?;
        self.next_avail = self.next_avail.wrapping_add(1);

        let mut descriptors = Vec::new();
        let mut index = head;
        // A chain can't be longer than the table; this also stops loops.
        for _ in 0..self.size {
            if index >= self.size {
                return None;
            }
            let base = self.desc_table + 16 * u64::from(index);
            let mut raw = [0u8; 16];
            mem.read(base, &mut raw).ok()?;
            let addr = u64::from_le_bytes(raw[0..8].try_into().ok()?);
            let len = u32::from_le_bytes(raw[8..12].try_into().ok()?);
            let flags = u16::from_le_bytes(raw[12..14].try_into().ok()?);
            let next = u16::from_le_bytes(raw[14..16].try_into().ok()?);
            descriptors.push(Descriptor {
                addr,
                len,
                writable: flags & DESC_F_WRITE != 0,
            });
            if flags & DESC_F_NEXT == 0 {
                return Some(DescriptorChain { head, descriptors });
            }
            index = next;
        }
        None
    }

    /// Returns a finished request; `len` is how many bytes the device wrote.
    pub fn add_used(&mut self, mem: &GuestMemory, head: u16, len: u32) {
        if !self.is_valid(mem) {
            return;
        }
        let slot = u64::from(self.next_used % self.size);
        let entry = self.used_ring + 4 + 8 * slot;
        let _ = mem.write(entry, &u32::from(head).to_le_bytes());
        let _ = mem.write(entry + 4, &len.to_le_bytes());
        self.next_used = self.next_used.wrapping_add(1);
        // The entry must be visible before the index that publishes it.
        fence(Ordering::Release);
        let _ = mem.write_u16(self.used_ring + 2, self.next_used);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A guest-side driver for tests: builds tables and posts chains.
    pub struct TestDriver {
        pub desc: u64,
        pub avail: u64,
        pub used: u64,
        pub size: u16,
        next_desc: u16,
        avail_idx: u16,
    }

    impl TestDriver {
        pub fn new(desc: u64, avail: u64, used: u64, size: u16) -> Self {
            Self {
                desc,
                avail,
                used,
                size,
                next_desc: 0,
                avail_idx: 0,
            }
        }

        pub fn queue(&self) -> Queue {
            Queue {
                max_size: self.size,
                size: self.size,
                ready: true,
                desc_table: self.desc,
                avail_ring: self.avail,
                used_ring: self.used,
                ..Default::default()
            }
        }

        /// Posts a chain of (addr, len, writable) buffers; returns its head.
        pub fn post(&mut self, mem: &GuestMemory, bufs: &[(u64, u32, bool)]) -> u16 {
            let head = self.next_desc;
            for (i, &(addr, len, writable)) in bufs.iter().enumerate() {
                let idx = self.next_desc;
                self.next_desc += 1;
                let last = i + 1 == bufs.len();
                let mut flags = if writable { DESC_F_WRITE } else { 0 };
                if !last {
                    flags |= DESC_F_NEXT;
                }
                let base = self.desc + 16 * u64::from(idx);
                mem.write(base, &addr.to_le_bytes()).unwrap();
                mem.write(base + 8, &len.to_le_bytes()).unwrap();
                mem.write(base + 12, &flags.to_le_bytes()).unwrap();
                mem.write(base + 14, &(idx + 1).to_le_bytes()).unwrap();
            }
            let slot = u64::from(self.avail_idx % self.size);
            mem.write_u16(self.avail + 4 + 2 * slot, head).unwrap();
            self.avail_idx += 1;
            mem.write_u16(self.avail + 2, self.avail_idx).unwrap();
            head
        }

        pub fn used_idx(&self, mem: &GuestMemory) -> u16 {
            mem.read_u16(self.used + 2).unwrap()
        }

        pub fn used_entry(&self, mem: &GuestMemory, i: u16) -> (u32, u32) {
            let e = self.used + 4 + 8 * u64::from(i % self.size);
            let mut b = [0u8; 8];
            mem.read(e, &mut b).unwrap();
            (
                u32::from_le_bytes(b[0..4].try_into().unwrap()),
                u32::from_le_bytes(b[4..8].try_into().unwrap()),
            )
        }
    }

    #[test]
    fn pop_and_add_used_round_trip() {
        let mem = GuestMemory::new(1 << 20).unwrap();
        let mut drv = TestDriver::new(0x1000, 0x2000, 0x3000, 8);
        let mut q = drv.queue();
        assert!(q.pop(&mem).is_none());

        mem.write(0x8000, b"hello").unwrap();
        let head = drv.post(&mem, &[(0x8000, 5, false), (0x9000, 16, true)]);
        let chain = q.pop(&mem).unwrap();
        assert_eq!(chain.head, head);
        assert_eq!(chain.read_all(&mem, 100).unwrap(), b"hello");
        assert_eq!(chain.write_all(&mem, b"world"), 5);
        q.add_used(&mem, chain.head, 5);
        assert!(q.pop(&mem).is_none());

        assert_eq!(drv.used_idx(&mem), 1);
        assert_eq!(drv.used_entry(&mem, 0), (u32::from(head), 5));
        let mut out = [0u8; 5];
        mem.read(0x9000, &mut out).unwrap();
        assert_eq!(&out, b"world");
    }

    #[test]
    fn rejects_unready_or_out_of_range_queues() {
        let mem = GuestMemory::new(1 << 16).unwrap();
        let drv = TestDriver::new(0x1000, 0x2000, 0x3000, 8);
        let mut q = drv.queue();
        q.ready = false;
        assert!(q.pop(&mem).is_none());
        let mut q = drv.queue();
        q.used_ring = 1 << 20;
        assert!(q.pop(&mem).is_none());
    }
}
