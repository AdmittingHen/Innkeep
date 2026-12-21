// SPDX-License-Identifier: GPL-2.0-or-later
//! A type-0 PCI configuration space (256 bytes) with BAR sizing and a
//! capability list.

const REG_COMMAND: usize = 0x04;
const REG_STATUS: usize = 0x06;
const REG_BAR0: usize = 0x10;
const REG_CAP_PTR: usize = 0x34;
const REG_INT_LINE: usize = 0x3C;
const REG_INT_PIN: usize = 0x3D;
const STATUS_CAP_LIST: u16 = 0x10;
const COMMAND_MEMORY: u16 = 0x02;
const FIRST_CAP: usize = 0x40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarKind {
    /// 32-bit, non-prefetchable memory.
    Memory32,
    /// 32-bit prefetchable memory (e.g. a framebuffer).
    Prefetchable32,
}

#[derive(Debug, Clone, Copy)]
struct Bar {
    size: u64,
    addr: u64,
    /// Low flag bits reported with the address (bit 3: prefetchable).
    flags: u32,
    /// The guest wrote all ones and is reading back the size mask.
    sizing: bool,
}

pub struct ConfigSpace {
    bytes: [u8; 256],
    /// Bits the guest may change.
    writable: [u8; 256],
    bars: [Option<Bar>; 6],
    next_cap: usize,
    last_cap: Option<usize>,
}

impl ConfigSpace {
    /// `class` is the 24-bit class code (class, subclass, prog-if).
    pub fn new(vendor: u16, device: u16, class: u32, revision: u8) -> Self {
        let mut c = Self {
            bytes: [0; 256],
            writable: [0; 256],
            bars: [None; 6],
            next_cap: FIRST_CAP,
            last_cap: None,
        };
        c.bytes[0..2].copy_from_slice(&vendor.to_le_bytes());
        c.bytes[2..4].copy_from_slice(&device.to_le_bytes());
        c.bytes[8] = revision;
        c.bytes[9..12].copy_from_slice(&class.to_le_bytes()[..3]);
        // Command: I/O, memory, bus master, INTx disable are guest-writable.
        c.writable[REG_COMMAND] = 0x07;
        c.writable[REG_COMMAND + 1] = 0x04;
        c.writable[REG_INT_LINE] = 0xFF;
        c
    }

    pub fn set_subsystem(&mut self, vendor: u16, id: u16) {
        self.bytes[0x2C..0x2E].copy_from_slice(&vendor.to_le_bytes());
        self.bytes[0x2E..0x30].copy_from_slice(&id.to_le_bytes());
    }

    /// INTA# routed to `irq`.
    pub fn set_interrupt(&mut self, irq: u8) {
        self.bytes[REG_INT_LINE] = irq;
        self.bytes[REG_INT_PIN] = 1;
    }

    /// Adds a BAR of `size` bytes (a power of two) at `addr`.
    pub fn add_bar(&mut self, index: usize, kind: BarKind, size: u64, addr: u64) {
        assert!(size.is_power_of_two() && size >= 16 && addr % size == 0);
        let flags = match kind {
            BarKind::Memory32 => 0,
            BarKind::Prefetchable32 => 0x8,
        };
        self.bars[index] = Some(Bar {
            size,
            addr,
            flags,
            sizing: false,
        });
    }

    /// Appends a capability; `body` starts after the ID and next-pointer
    /// bytes. Returns the capability's offset.
    pub fn add_capability(&mut self, id: u8, body: &[u8]) -> usize {
        let off = self.next_cap;
        let len = (2 + body.len() + 3) & !3;
        assert!(off + len <= 256, "configuration space full");
        self.bytes[off] = id;
        self.bytes[off + 2..off + 2 + body.len()].copy_from_slice(body);
        match self.last_cap {
            Some(prev) => self.bytes[prev + 1] = off as u8,
            None => {
                self.bytes[REG_CAP_PTR] = off as u8;
                let status =
                    u16::from_le_bytes([self.bytes[REG_STATUS], self.bytes[REG_STATUS + 1]])
                        | STATUS_CAP_LIST;
                self.bytes[REG_STATUS..REG_STATUS + 2].copy_from_slice(&status.to_le_bytes());
            }
        }
        self.last_cap = Some(off);
        self.next_cap = off + len;
        off
    }

    /// Lets the guest write `mask` bits of the byte at `offset`.
    pub fn set_writable(&mut self, offset: usize, mask: u8) {
        self.writable[offset] = mask;
    }

    pub fn byte(&self, offset: usize) -> u8 {
        self.bytes[offset]
    }

    pub fn word(&self, offset: usize) -> u16 {
        u16::from_le_bytes([self.bytes[offset], self.bytes[offset + 1]])
    }

    pub fn memory_enabled(&self) -> bool {
        self.word(REG_COMMAND) & COMMAND_MEMORY != 0
    }

    pub fn intx_disabled(&self) -> bool {
        self.word(REG_COMMAND) & 0x400 != 0
    }

    fn bar_index(offset: usize) -> Option<usize> {
        (REG_BAR0..REG_BAR0 + 24)
            .contains(&offset)
            .then(|| (offset - REG_BAR0) / 4)
    }

    pub fn read_dword(&self, offset: usize) -> u32 {
        let offset = offset & !3;
        if let Some(i) = Self::bar_index(offset) {
            return match self.bars[i] {
                None => 0,
                Some(b) if b.sizing => !(b.size as u32 - 1) | b.flags,
                Some(b) => b.addr as u32 | b.flags,
            };
        }
        u32::from_le_bytes(self.bytes[offset..offset + 4].try_into().expect("4 bytes"))
    }

    pub fn write(&mut self, offset: usize, data: &[u8]) {
        if let Some(i) = Self::bar_index(offset & !3) {
            if let Some(bar) = self.bars[i].as_mut() {
                // Merge the bytes written into the current 32-bit value.
                let mut v = (bar.addr as u32).to_le_bytes();
                let start = offset & 3;
                for (k, b) in data.iter().enumerate() {
                    if let Some(slot) = v.get_mut(start + k) {
                        *slot = *b;
                    }
                }
                let v = u32::from_le_bytes(v);
                if v == 0xFFFF_FFFF {
                    bar.sizing = true;
                } else {
                    bar.sizing = false;
                    bar.addr = u64::from(v) & !(bar.size - 1);
                }
            }
            return;
        }
        for (k, b) in data.iter().enumerate() {
            let o = offset + k;
            if o < 256 {
                let m = self.writable[o];
                self.bytes[o] = (self.bytes[o] & !m) | (b & m);
            }
        }
    }

    /// Writes bytes directly, ignoring the writable mask (device side).
    pub fn set_bytes(&mut self, offset: usize, data: &[u8]) {
        self.bytes[offset..offset + data.len()].copy_from_slice(data);
    }

    /// Where BAR `index` currently points (0 if absent or unassigned).
    pub fn bar_address(&self, index: usize) -> u64 {
        self.bars
            .get(index)
            .copied()
            .flatten()
            .map_or(0, |b| b.addr)
    }

    /// The BAR covering guest address `addr`, and the offset into it.
    pub fn bar_containing(&self, addr: u64) -> Option<(usize, u64)> {
        if !self.memory_enabled() {
            return None;
        }
        self.bars.iter().enumerate().find_map(|(i, b)| {
            let b = (*b)?;
            (b.addr != 0 && addr >= b.addr && addr - b.addr < b.size).then(|| (i, addr - b.addr))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_sizing_and_moving() {
        let mut c = ConfigSpace::new(0x1AF4, 0x1042, 0x01_80_00, 1);
        c.add_bar(0, BarKind::Memory32, 0x8000, 0xC010_0000);
        assert_eq!(c.read_dword(0x10), 0xC010_0000);
        c.write(0x10, &0xFFFF_FFFFu32.to_le_bytes());
        assert_eq!(c.read_dword(0x10), 0xFFFF_8000);
        c.write(0x10, &0xC020_0000u32.to_le_bytes());
        assert_eq!(c.read_dword(0x10), 0xC020_0000);
        // Not decoded until memory space is enabled.
        assert_eq!(c.bar_containing(0xC020_0010), None);
        c.write(0x04, &[0x06, 0x00]);
        assert_eq!(c.bar_containing(0xC020_0010), Some((0, 0x10)));
        assert_eq!(c.bar_containing(0xC020_8000), None);
        assert_eq!(c.bar_address(0), 0xC020_0000);
    }

    #[test]
    fn prefetchable_bar_reports_flag() {
        let mut c = ConfigSpace::new(0x1234, 0x1111, 0x03_00_00, 2);
        c.add_bar(0, BarKind::Prefetchable32, 16 << 20, 0xE000_0000);
        assert_eq!(c.read_dword(0x10), 0xE000_0008);
        c.write(0x10, &0xFFFF_FFFFu32.to_le_bytes());
        assert_eq!(c.read_dword(0x10), 0xFF00_0008);
    }

    #[test]
    fn capabilities_chain_and_read_only_fields() {
        let mut c = ConfigSpace::new(0x1AF4, 0x1042, 0x01_80_00, 1);
        let a = c.add_capability(0x09, &[0xAA; 14]);
        let b = c.add_capability(0x11, &[0xBB; 10]);
        assert_eq!(a, 0x40);
        assert_eq!(c.byte(0x34), 0x40);
        assert_eq!(c.byte(a + 1) as usize, b);
        assert_eq!(c.byte(b + 1), 0);
        assert_ne!(c.word(0x06) & 0x10, 0);
        // Vendor ID can't be overwritten.
        c.write(0, &[0, 0]);
        assert_eq!(c.word(0), 0x1AF4);
    }
}
