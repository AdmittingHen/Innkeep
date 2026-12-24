// SPDX-License-Identifier: GPL-2.0-or-later
//! MSI-X for PCI devices: the capability, the vector table and the
//! pending-bit array, with masking. A device keeps an [`Msix`], routes
//! accesses to its table and PBA through it, and calls [`Msix::signal`].

use crate::backend::IrqLine;
use crate::pci::ConfigSpace;

const CAP_MSIX: u8 = 0x11;
const ENABLE: u16 = 0x8000;
const FUNCTION_MASK: u16 = 0x4000;

#[derive(Debug, Clone, Copy)]
struct Entry {
    address: u64,
    data: u32,
    masked: bool,
    pending: bool,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            address: 0,
            data: 0,
            masked: true,
            pending: false,
        }
    }
}

pub struct Msix {
    cap: usize,
    entries: Vec<Entry>,
}

impl Msix {
    /// Adds the capability for `vectors` vectors, with the table at
    /// `table` and the PBA at `pba` in BAR `bar`.
    pub fn new(config: &mut ConfigSpace, vectors: usize, bar: u8, table: u64, pba: u64) -> Self {
        let mut body = Vec::new();
        body.extend_from_slice(&((vectors - 1) as u16).to_le_bytes());
        body.extend_from_slice(&(table as u32 | u32::from(bar)).to_le_bytes());
        body.extend_from_slice(&(pba as u32 | u32::from(bar)).to_le_bytes());
        let cap = config.add_capability(CAP_MSIX, &body);
        // Enable and function-mask bits of message control are writable.
        config.set_writable(cap + 3, 0xC0);
        Self {
            cap,
            entries: vec![Entry::default(); vectors],
        }
    }

    fn control(&self, config: &ConfigSpace) -> u16 {
        config.word(self.cap + 2)
    }

    pub fn enabled(&self, config: &ConfigSpace) -> bool {
        self.control(config) & ENABLE != 0
    }

    /// Sends `vector` (or keeps it pending while masked).
    pub fn signal(&mut self, config: &ConfigSpace, irq: &dyn IrqLine, vector: usize) {
        let function_masked = self.control(config) & FUNCTION_MASK != 0;
        if let Some(e) = self.entries.get_mut(vector) {
            if e.masked || function_masked {
                e.pending = true;
            } else {
                irq.signal_msi(e.address, e.data);
            }
        }
    }

    /// Delivers vectors that were held back while masked (call after the
    /// guest writes the table or configuration space).
    pub fn flush(&mut self, config: &ConfigSpace, irq: &dyn IrqLine) {
        if self.control(config) & FUNCTION_MASK != 0 || !self.enabled(config) {
            return;
        }
        for e in &mut self.entries {
            if e.pending && !e.masked {
                e.pending = false;
                irq.signal_msi(e.address, e.data);
            }
        }
    }

    pub fn read_table(&self, offset: u64, data: &mut [u8]) {
        let field = offset % 16;
        let v: u32 = match self.entries.get((offset / 16) as usize) {
            None => 0,
            Some(e) => match field & !3 {
                0 => e.address as u32,
                4 => (e.address >> 32) as u32,
                8 => e.data,
                _ => u32::from(e.masked),
            },
        };
        let bytes = v.to_le_bytes();
        let start = (field & 3) as usize;
        for (i, d) in data.iter_mut().enumerate() {
            *d = bytes.get(start + i).copied().unwrap_or(0);
        }
    }

    pub fn write_table(&mut self, offset: u64, data: &[u8]) {
        let field = offset % 16;
        let mut b = [0u8; 8];
        let n = data.len().min(8);
        b[..n].copy_from_slice(&data[..n]);
        let v = u64::from_le_bytes(b);
        let Some(e) = self.entries.get_mut((offset / 16) as usize) else {
            return;
        };
        match (field, data.len()) {
            (0, 8) => e.address = v,
            (0, _) => e.address = (e.address & !0xFFFF_FFFF) | (v & 0xFFFF_FFFF),
            (4, _) => e.address = (e.address & 0xFFFF_FFFF) | ((v & 0xFFFF_FFFF) << 32),
            (8, 8) => {
                e.data = v as u32;
                e.masked = (v >> 32) & 1 == 1;
            }
            (8, _) => e.data = v as u32,
            (12, _) => e.masked = v & 1 == 1,
            _ => {}
        }
    }

    pub fn read_pba(&self, offset: u64, data: &mut [u8]) {
        let bits = self
            .entries
            .iter()
            .enumerate()
            .take(64)
            .fold(0u64, |acc, (i, e)| acc | (u64::from(e.pending) << i));
        let bytes = bits.to_le_bytes();
        for (i, d) in data.iter_mut().enumerate() {
            *d = bytes.get(offset as usize + i).copied().unwrap_or(0);
        }
    }

    /// Forgets the vectors (device reset).
    pub fn reset(&mut self) {
        self.entries.fill(Entry::default());
    }
}
