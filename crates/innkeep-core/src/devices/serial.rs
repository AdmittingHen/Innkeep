// SPDX-License-Identifier: GPL-2.0-or-later
//! A 16550A UART on COM1, enough for Linux's `console=ttyS0` and its 8250
//! driver: transmit and receive, FIFO detection, loopback (used by Linux to
//! probe the chip) and the transmit-empty and receive interrupts.
//!
//! Characters transmit instantly, so the transmit holding register is always
//! empty again by the time the guest looks.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

use crate::backend::IrqLine;
use crate::bus::{DeviceAction, PioDevice};

/// Standard COM1 base port; the UART uses 8 ports from here.
pub const COM1_PORT: u16 = 0x3F8;
/// COM1's interrupt line on the PC's interrupt controller.
pub const COM1_IRQ: u32 = 4;

const DATA: u16 = 0; // THR (write) / RBR (read); DLL when DLAB=1
const IER: u16 = 1; // DLM when DLAB=1
const IIR_FCR: u16 = 2;
const LCR: u16 = 3;
const MCR: u16 = 4;
const LSR: u16 = 5;
const MSR: u16 = 6;
const SCR: u16 = 7;

const IER_RX_AVAILABLE: u8 = 0x01;
const IER_THR_EMPTY: u8 = 0x02;

const IIR_NO_INTERRUPT: u8 = 0x01;
const IIR_THR_EMPTY: u8 = 0x02;
const IIR_RX_AVAILABLE: u8 = 0x04;
const IIR_FIFO_ENABLED: u8 = 0xC0;

const FCR_FIFO_ENABLE: u8 = 0x01;
const FCR_CLEAR_RX: u8 = 0x02;

const LCR_DLAB: u8 = 0x80;

const MCR_OUT2: u8 = 0x08; // gates the IRQ line on PC boards
const MCR_LOOPBACK: u8 = 0x10;

const LSR_DATA_READY: u8 = 0x01;
const LSR_THR_EMPTY: u8 = 0x20;
const LSR_TX_IDLE: u8 = 0x40;

pub struct Serial16550 {
    out: Box<dyn Write + Send>,
    input: VecDeque<u8>,
    irq: Option<(Arc<dyn IrqLine>, u32)>,
    irq_raised: bool,
    ier: u8,
    lcr: u8,
    mcr: u8,
    fcr: u8,
    scr: u8,
    divisor: u16,
    /// A transmit-empty interrupt is waiting to be seen (cleared when the
    /// guest reads IIR and finds it, or writes THR).
    thr_interrupt: bool,
}

impl Serial16550 {
    pub fn new(out: Box<dyn Write + Send>) -> Self {
        Self {
            out,
            input: VecDeque::new(),
            irq: None,
            irq_raised: false,
            ier: 0,
            lcr: 0x03, // 8N1
            mcr: 0,
            fcr: 0,
            scr: 0,
            divisor: 12, // 9600 baud
            thr_interrupt: false,
        }
    }

    /// Connects the UART to interrupt line `irq`.
    pub fn with_irq(mut self, line: Arc<dyn IrqLine>, irq: u32) -> Self {
        self.irq = Some((line, irq));
        self
    }

    /// Queues bytes for the guest to read.
    pub fn push_input(&mut self, bytes: &[u8]) {
        self.input.extend(bytes);
        self.update_irq();
    }

    fn dlab(&self) -> bool {
        self.lcr & LCR_DLAB != 0
    }

    fn rx_interrupt(&self) -> bool {
        self.ier & IER_RX_AVAILABLE != 0 && !self.input.is_empty()
    }

    fn pending_iir(&self) -> u8 {
        if self.rx_interrupt() {
            IIR_RX_AVAILABLE
        } else if self.thr_interrupt && self.ier & IER_THR_EMPTY != 0 {
            IIR_THR_EMPTY
        } else {
            IIR_NO_INTERRUPT
        }
    }

    fn update_irq(&mut self) {
        let Some((line, irq)) = &self.irq else { return };
        let want = self.pending_iir() != IIR_NO_INTERRUPT && self.mcr & MCR_OUT2 != 0;
        if want != self.irq_raised {
            line.set_level(*irq, want);
            self.irq_raised = want;
        }
    }

    fn transmit(&mut self, byte: u8) {
        if self.mcr & MCR_LOOPBACK != 0 {
            self.input.push_back(byte);
        } else {
            // Console output failing must not crash the guest.
            let _ = self.out.write_all(&[byte]);
            let _ = self.out.flush();
        }
        // Sent instantly, so the holding register is empty again.
        self.thr_interrupt = true;
    }

    fn modem_status(&self) -> u8 {
        if self.mcr & MCR_LOOPBACK != 0 {
            // Loopback wires DTR->DSR, RTS->CTS, OUT1->RI, OUT2->DCD.
            let m = self.mcr;
            ((m & 0x01) << 5) | ((m & 0x02) << 3) | ((m & 0x04) << 4) | ((m & 0x08) << 4)
        } else {
            0xB0 // CTS, DSR, DCD asserted: a cable is plugged in
        }
    }
}

impl PioDevice for Serial16550 {
    fn read(&mut self, offset: u16, _size: u8) -> u32 {
        let v = match offset {
            DATA if self.dlab() => self.divisor as u8,
            DATA => {
                let b = self.input.pop_front().unwrap_or(0);
                self.update_irq();
                b
            }
            IER if self.dlab() => (self.divisor >> 8) as u8,
            IER => self.ier,
            IIR_FCR => {
                let iir = self.pending_iir();
                if iir == IIR_THR_EMPTY {
                    // Reading IIR acknowledges a transmit-empty interrupt.
                    self.thr_interrupt = false;
                    self.update_irq();
                }
                let fifo = if self.fcr & FCR_FIFO_ENABLE != 0 {
                    IIR_FIFO_ENABLED
                } else {
                    0
                };
                iir | fifo
            }
            LCR => self.lcr,
            MCR => self.mcr,
            LSR => {
                let ready = if self.input.is_empty() {
                    0
                } else {
                    LSR_DATA_READY
                };
                LSR_THR_EMPTY | LSR_TX_IDLE | ready
            }
            MSR => self.modem_status(),
            SCR => self.scr,
            _ => 0xFF,
        };
        u32::from(v)
    }

    fn write(&mut self, offset: u16, _size: u8, value: u32) -> DeviceAction {
        let v = value as u8;
        match offset {
            DATA if self.dlab() => self.divisor = (self.divisor & 0xFF00) | u16::from(v),
            DATA => self.transmit(v),
            IER if self.dlab() => self.divisor = (self.divisor & 0x00FF) | (u16::from(v) << 8),
            IER => {
                let was = self.ier & IER_THR_EMPTY;
                self.ier = v & 0x0F;
                // Enabling the transmit-empty interrupt fires it at once,
                // because the holding register is empty.
                if was == 0 && self.ier & IER_THR_EMPTY != 0 {
                    self.thr_interrupt = true;
                }
            }
            IIR_FCR => {
                if v & FCR_CLEAR_RX != 0 {
                    self.input.clear();
                }
                self.fcr = v & 0xC9;
            }
            LCR => self.lcr = v,
            MCR => self.mcr = v & 0x1F,
            SCR => self.scr = v,
            _ => {}
        }
        self.update_irq();
        DeviceAction::Continue
    }
}

/// A clonable in-memory sink, useful for tests and for capturing guest output.
#[derive(Clone, Default)]
pub struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contents(&self) -> Vec<u8> {
        self.0.lock().expect("buffer lock poisoned").clone()
    }

    pub fn to_string_lossy(&self) -> String {
        String::from_utf8_lossy(&self.contents()).into_owned()
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("buffer lock poisoned")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingIrq(Mutex<Vec<(u32, bool)>>);
    impl IrqLine for RecordingIrq {
        fn set_level(&self, irq: u32, high: bool) {
            self.0.lock().unwrap().push((irq, high));
        }
    }

    #[test]
    fn transmits_and_reports_empty_thr() {
        let buf = SharedBuffer::new();
        let mut uart = Serial16550::new(Box::new(buf.clone()));
        assert_eq!(uart.read(LSR, 1) as u8 & LSR_THR_EMPTY, LSR_THR_EMPTY);
        for b in b"hi" {
            uart.write(DATA, 1, u32::from(*b));
        }
        assert_eq!(buf.to_string_lossy(), "hi");
    }

    #[test]
    fn divisor_latch_does_not_transmit() {
        let buf = SharedBuffer::new();
        let mut uart = Serial16550::new(Box::new(buf.clone()));
        uart.write(LCR, 1, 0x83);
        uart.write(DATA, 1, 0x01);
        uart.write(IER, 1, 0x00);
        assert_eq!(uart.read(DATA, 1), 1);
        uart.write(LCR, 1, 0x03);
        assert!(buf.contents().is_empty());
    }

    #[test]
    fn receives_queued_input() {
        let mut uart = Serial16550::new(Box::new(std::io::sink()));
        uart.push_input(b"k");
        assert_eq!(uart.read(LSR, 1) as u8 & LSR_DATA_READY, LSR_DATA_READY);
        assert_eq!(uart.read(DATA, 1), u32::from(b'k'));
        assert_eq!(uart.read(LSR, 1) as u8 & LSR_DATA_READY, 0);
    }

    #[test]
    fn loopback_passes_linux_probe() {
        // Linux's 8250 autoconfig writes MCR=0x1A and expects MSR&0xF0 == 0x90.
        let buf = SharedBuffer::new();
        let mut uart = Serial16550::new(Box::new(buf.clone()));
        uart.write(MCR, 1, 0x1A);
        assert_eq!(uart.read(MSR, 1) & 0xF0, 0x90);
        uart.write(DATA, 1, u32::from(b'x'));
        assert_eq!(uart.read(DATA, 1), u32::from(b'x'));
        assert!(
            buf.contents().is_empty(),
            "loopback must not reach the host"
        );
    }

    #[test]
    fn fifo_enable_is_reported_in_iir() {
        let mut uart = Serial16550::new(Box::new(std::io::sink()));
        uart.write(IIR_FCR, 1, 0x07);
        assert_eq!(uart.read(IIR_FCR, 1) as u8 & 0xC0, 0xC0);
    }

    #[test]
    fn thr_empty_interrupt_follows_8250_rules() {
        let irq = Arc::new(RecordingIrq::default());
        let mut uart = Serial16550::new(Box::new(std::io::sink())).with_irq(irq.clone(), COM1_IRQ);
        uart.write(MCR, 1, u32::from(MCR_OUT2));
        // Enabling THRE interrupts raises the line immediately.
        uart.write(IER, 1, u32::from(IER_THR_EMPTY));
        assert_eq!(irq.0.lock().unwrap().last(), Some(&(COM1_IRQ, true)));
        // Reading IIR identifies and acknowledges it, lowering the line.
        assert_eq!(uart.read(IIR_FCR, 1) as u8, IIR_THR_EMPTY);
        assert_eq!(irq.0.lock().unwrap().last(), Some(&(COM1_IRQ, false)));
        assert_eq!(uart.read(IIR_FCR, 1) as u8, IIR_NO_INTERRUPT);
        // Sending a byte empties the register again: new interrupt.
        uart.write(DATA, 1, u32::from(b'a'));
        assert_eq!(irq.0.lock().unwrap().last(), Some(&(COM1_IRQ, true)));
    }

    #[test]
    fn irq_is_gated_by_out2() {
        let irq = Arc::new(RecordingIrq::default());
        let mut uart = Serial16550::new(Box::new(std::io::sink())).with_irq(irq.clone(), COM1_IRQ);
        uart.write(IER, 1, u32::from(IER_RX_AVAILABLE));
        uart.push_input(b"z");
        assert!(irq.0.lock().unwrap().is_empty());
        uart.write(MCR, 1, u32::from(MCR_OUT2));
        assert_eq!(irq.0.lock().unwrap().last(), Some(&(COM1_IRQ, true)));
        assert_eq!(uart.read(IIR_FCR, 1) as u8, IIR_RX_AVAILABLE);
        uart.read(DATA, 1);
        assert_eq!(irq.0.lock().unwrap().last(), Some(&(COM1_IRQ, false)));
    }
}
