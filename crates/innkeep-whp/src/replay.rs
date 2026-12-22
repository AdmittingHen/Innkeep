// SPDX-License-Identifier: GPL-2.0-or-later
//! Answering an instruction emulator's device accesses one exit at a time.
//!
//! WinHvEmulation.dll decodes the instruction behind a port or MMIO exit
//! and calls back for each device access, expecting the answer right
//! away. Innkeep's devices answer through the VMM's run loop instead
//! (`VcpuExit::MmioRead`, then `set_mmio_read_data`). So the backend runs
//! the emulator, logs each access, and stops at the first read it can't
//! answer yet; once the VMM has supplied the value it runs the emulator
//! again from the start, replaying the logged answers, until the
//! instruction completes. Writes are passed to the VMM exactly once.

/// One device access by an emulated instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    IoIn { port: u16, size: u8 },
    IoOut { port: u16, size: u8, value: u32 },
    MmioRead { addr: u64, size: u8 },
    MmioWrite { addr: u64, size: u8, value: u64 },
}

impl Access {
    fn is_read(&self) -> bool {
        matches!(self, Access::IoIn { .. } | Access::MmioRead { .. })
    }
}

#[derive(Default, Debug)]
pub struct Replay {
    /// Accesses in order, with the value each read returned (writes: 0;
    /// `None`: the read still waits for the VMM).
    log: Vec<(Access, Option<u64>)>,
    cursor: usize,
    /// How many log entries were handed to the VMM as exits.
    emitted: usize,
}

impl Replay {
    /// Starts an emulation attempt (replaying from the first access).
    pub fn begin(&mut self) {
        self.cursor = 0;
    }

    /// An access from the emulator. Returns the value to give it, or
    /// `None` when the emulation must stop until the VMM answers.
    pub fn access(&mut self, a: Access) -> Option<u64> {
        let i = self.cursor;
        self.cursor += 1;
        if let Some((_, v)) = self.log.get(i) {
            return *v;
        }
        let read = a.is_read();
        self.log.push((a, if read { None } else { Some(0) }));
        if read {
            None
        } else {
            Some(0)
        }
    }

    /// The next access to hand to the VMM, if any.
    pub fn next_exit(&mut self) -> Option<Access> {
        let (a, _) = self.log.get(self.emitted)?;
        self.emitted += 1;
        Some(a.clone())
    }

    /// The VMM's answer to the read handed out last.
    pub fn answer(&mut self, value: u64) {
        if let Some((_, v @ None)) = self.log.last_mut() {
            *v = Some(value);
        }
    }

    /// A read is waiting for the VMM.
    pub fn waiting(&self) -> bool {
        matches!(self.log.last(), Some((_, None)))
    }

    /// Every access was handed out (the log can be dropped once the
    /// instruction is complete).
    pub fn drained(&self) -> bool {
        self.emitted == self.log.len()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_go_out_once_and_reads_wait() {
        let mut r = Replay::default();
        // First attempt: a write, then a read that stops the emulation.
        r.begin();
        assert_eq!(
            r.access(Access::IoOut {
                port: 0x3F8,
                size: 1,
                value: 65
            }),
            Some(0)
        );
        assert_eq!(
            r.access(Access::IoIn {
                port: 0x3FD,
                size: 1
            }),
            None
        );
        assert!(r.waiting());
        assert_eq!(
            r.next_exit(),
            Some(Access::IoOut {
                port: 0x3F8,
                size: 1,
                value: 65
            })
        );
        assert_eq!(
            r.next_exit(),
            Some(Access::IoIn {
                port: 0x3FD,
                size: 1
            })
        );
        assert_eq!(r.next_exit(), None);
        r.answer(0x60);
        // Second attempt replays: the write isn't handed out again, the
        // read gets its answer, and a new write follows.
        r.begin();
        assert_eq!(
            r.access(Access::IoOut {
                port: 0x3F8,
                size: 1,
                value: 65
            }),
            Some(0)
        );
        assert_eq!(
            r.access(Access::IoIn {
                port: 0x3FD,
                size: 1
            }),
            Some(0x60)
        );
        assert_eq!(
            r.access(Access::MmioWrite {
                addr: 0x1000,
                size: 4,
                value: 7
            }),
            Some(0)
        );
        assert!(!r.waiting());
        assert!(!r.drained());
        assert_eq!(
            r.next_exit(),
            Some(Access::MmioWrite {
                addr: 0x1000,
                size: 4,
                value: 7
            })
        );
        assert!(r.drained());
        r.clear();
        assert_eq!(r.next_exit(), None);
    }
}
