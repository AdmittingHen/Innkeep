// SPDX-License-Identifier: GPL-2.0-or-later
//! An ARM PL011 UART: the serial console (ttyAMA0). Characters go out at
//! once (the transmit FIFO is always empty); input comes from the host.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

use innkeep_core::backend::IrqLine;
use innkeep_core::bus::{DeviceAction, MmioDevice};

const FR_RXFE: u32 = 1 << 4;
const FR_TXFE: u32 = 1 << 7;
const INT_RX: u32 = 1 << 4;
const INT_TX: u32 = 1 << 5;
const INT_RT: u32 = 1 << 6;
const ID: [u8; 8] = [0x11, 0x10, 0x14, 0x00, 0x0D, 0xF0, 0x05, 0xB1];

pub struct State {
    rx: VecDeque<u8>,
    imsc: u32,
    cr: u32,
    lcr: u32,
    ibrd: u32,
    fbrd: u32,
    ifls: u32,
    irq: Arc<dyn IrqLine>,
    line: u32,
    asserted: bool,
    out: Box<dyn Write + Send>,
}

impl State {
    fn ris(&self) -> u32 {
        let rx = if self.rx.is_empty() {
            0
        } else {
            INT_RX | INT_RT
        };
        rx | INT_TX
    }

    fn update(&mut self) {
        let level = self.ris() & self.imsc != 0;
        if level != self.asserted {
            self.asserted = level;
            self.irq.set_level(self.line, level);
        }
    }

    /// Bytes typed on the host.
    pub fn input(&mut self, bytes: &[u8]) {
        self.rx.extend(bytes);
        self.update();
    }
}

#[derive(Clone)]
pub struct Pl011(pub Arc<Mutex<State>>);

impl Pl011 {
    pub fn new(irq: Arc<dyn IrqLine>, line: u32, out: Box<dyn Write + Send>) -> Self {
        Self(Arc::new(Mutex::new(State {
            rx: VecDeque::new(),
            imsc: 0,
            cr: 0x300,
            lcr: 0,
            ibrd: 0,
            fbrd: 0,
            ifls: 0x12,
            irq,
            line,
            asserted: false,
            out,
        })))
    }

    pub fn input(&self, bytes: &[u8]) {
        self.0.lock().expect("uart lock").input(bytes);
    }
}

impl MmioDevice for Pl011 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let mut s = self.0.lock().expect("uart lock");
        let v = match offset & !3 {
            0x000 => {
                let b = s.rx.pop_front().map_or(0, u32::from);
                s.update();
                b
            }
            0x018 => {
                if s.rx.is_empty() {
                    FR_RXFE | FR_TXFE
                } else {
                    FR_TXFE
                }
            }
            0x024 => s.ibrd,
            0x028 => s.fbrd,
            0x02C => s.lcr,
            0x030 => s.cr,
            0x034 => s.ifls,
            0x038 => s.imsc,
            0x03C => s.ris(),
            0x040 => s.ris() & s.imsc,
            o @ 0xFE0..=0xFFC => u32::from(ID[((o - 0xFE0) / 4) as usize]),
            _ => 0,
        };
        let b = v.to_le_bytes();
        for (k, d) in data.iter_mut().enumerate() {
            *d = b.get(k).copied().unwrap_or(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        let mut b = [0u8; 4];
        b[..data.len().min(4)].copy_from_slice(&data[..data.len().min(4)]);
        let v = u32::from_le_bytes(b);
        let mut s = self.0.lock().expect("uart lock");
        match offset & !3 {
            0x000 => {
                let _ = s.out.write_all(&[v as u8]);
                let _ = s.out.flush();
            }
            0x024 => s.ibrd = v,
            0x028 => s.fbrd = v,
            0x02C => s.lcr = v,
            0x030 => s.cr = v,
            0x034 => s.ifls = v,
            0x038 => {
                s.imsc = v & 0x7FF;
                s.update();
            }
            _ => {} // ICR: transmit is always ready, receive follows the FIFO
        }
        DeviceAction::Continue
    }
}
