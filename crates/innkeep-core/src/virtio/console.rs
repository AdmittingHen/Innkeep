// SPDX-License-Identifier: GPL-2.0-or-later
//! virtio-console with one named port (virtio 1.2, section 5.3, with the
//! multiport feature): a byte pipe between the host and a program in the
//! guest, which finds it as `/dev/virtio-ports/NAME` on Linux and
//! `\\.\Global\NAME` on Windows (virtio-win's vioserial driver). Innkeep's
//! guest agent talks to the host through it.

use std::collections::VecDeque;
use std::sync::mpsc::Sender;

use super::{read_config_bytes, Queue, VirtioDevice, F_VERSION_1};
use crate::memory::GuestMemory;

pub const TYPE_CONSOLE: u32 = 3;
const F_MULTIPORT: u64 = 1 << 1;
const QUEUE_SIZE: u16 = 128;

const PORT_RX: usize = 0; // to the guest
const PORT_TX: usize = 1; // from the guest
const CTRL_RX: usize = 2;
const CTRL_TX: usize = 3;

// Control events.
const DEVICE_READY: u16 = 0;
const DEVICE_ADD: u16 = 1;
const PORT_READY: u16 = 3;
const PORT_OPEN: u16 = 6;
const PORT_NAME: u16 = 7;

/// Most bytes queued for the guest before the oldest are dropped (the
/// guest program isn't reading).
const MAX_PENDING: usize = 4 << 20;

/// What the guest side of the port did.
#[derive(Debug, PartialEq, Eq)]
pub enum PortEvent {
    /// A program in the guest opened (true) or closed (false) the port.
    Open(bool),
    Data(Vec<u8>),
}

pub struct VirtioConsole {
    name: String,
    to_host: Sender<PortEvent>,
    pending: VecDeque<u8>,
    control: VecDeque<Vec<u8>>,
    guest_open: bool,
    other_used: u64,
}

fn control(id: u32, event: u16, value: u16) -> Vec<u8> {
    let mut m = id.to_le_bytes().to_vec();
    m.extend_from_slice(&event.to_le_bytes());
    m.extend_from_slice(&value.to_le_bytes());
    m
}

impl VirtioConsole {
    pub fn new(name: &str, to_host: Sender<PortEvent>) -> Self {
        Self {
            name: name.to_string(),
            to_host,
            pending: VecDeque::new(),
            control: VecDeque::new(),
            guest_open: false,
            other_used: 0,
        }
    }

    pub fn guest_open(&self) -> bool {
        self.guest_open
    }

    /// Queues bytes for the guest; call [`VirtioConsole::flush`] after.
    pub fn push(&mut self, data: &[u8]) {
        self.pending.extend(data);
        while self.pending.len() > MAX_PENDING {
            self.pending.pop_front();
        }
    }

    /// Moves queued bytes and control messages into the guest's buffers.
    /// Returns whether the port's receive queue got data; other queues
    /// used are reported through `take_other_used`.
    pub fn flush(&mut self, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        let mut ctrl_used = false;
        if let Some(q) = queues.get_mut(CTRL_RX) {
            while let Some(msg) = self.control.front() {
                let Some(chain) = q.pop(mem) else { break };
                let n = chain.write_all(mem, msg);
                q.add_used(mem, chain.head, n as u32);
                self.control.pop_front();
                ctrl_used = true;
            }
        }
        if ctrl_used {
            self.other_used |= 1 << CTRL_RX;
        }
        let mut used = false;
        if let Some(q) = queues.get_mut(PORT_RX) {
            while !self.pending.is_empty() {
                let Some(chain) = q.pop(mem) else { break };
                let room: usize = chain.writable().map(|d| d.len as usize).sum();
                let n = room.min(self.pending.len());
                let bytes: Vec<u8> = self.pending.drain(..n).collect();
                let written = chain.write_all(mem, &bytes);
                q.add_used(mem, chain.head, written as u32);
                used = true;
            }
        }
        used
    }

    fn handle_control(&mut self, msg: &[u8]) {
        if msg.len() < 8 {
            return;
        }
        let id = u32::from_le_bytes(msg[0..4].try_into().expect("4"));
        let event = u16::from_le_bytes(msg[4..6].try_into().expect("2"));
        let value = u16::from_le_bytes(msg[6..8].try_into().expect("2"));
        match event {
            DEVICE_READY if value == 1 => self.control.push_back(control(0, DEVICE_ADD, 1)),
            PORT_READY if id == 0 && value == 1 => {
                let mut name = control(0, PORT_NAME, 1);
                name.extend_from_slice(self.name.as_bytes());
                self.control.push_back(name);
                // The host end is always connected.
                self.control.push_back(control(0, PORT_OPEN, 1));
            }
            PORT_OPEN if id == 0 => {
                self.guest_open = value == 1;
                let _ = self.to_host.send(PortEvent::Open(self.guest_open));
            }
            _ => {}
        }
    }
}

impl VirtioDevice for VirtioConsole {
    fn device_type(&self) -> u32 {
        TYPE_CONSOLE
    }

    fn features(&self) -> u64 {
        F_VERSION_1 | F_MULTIPORT
    }

    fn queue_max_sizes(&self) -> Vec<u16> {
        vec![QUEUE_SIZE; 4]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // cols, rows, max_nr_ports, emerg_wr.
        let mut c = [0u8; 12];
        c[4..8].copy_from_slice(&1u32.to_le_bytes());
        read_config_bytes(&c, offset, data);
    }

    fn process_queue(&mut self, index: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        let mut used = false;
        match index {
            PORT_TX | CTRL_TX => {
                let Some(q) = queues.get_mut(index) else {
                    return false;
                };
                let mut msgs = Vec::new();
                while let Some(chain) = q.pop(mem) {
                    if let Some(data) = chain.read_all(mem, 1 << 20) {
                        msgs.push(data);
                    }
                    q.add_used(mem, chain.head, 0);
                    used = true;
                }
                for m in msgs {
                    if index == PORT_TX {
                        let _ = self.to_host.send(PortEvent::Data(m));
                    } else {
                        self.handle_control(&m);
                    }
                }
                if self.flush(queues, mem) {
                    self.other_used |= 1 << PORT_RX;
                }
            }
            PORT_RX => used = self.flush(queues, mem),
            CTRL_RX => {
                self.flush(queues, mem);
                used = self.other_used & (1 << CTRL_RX) != 0;
                self.other_used &= !(1 << CTRL_RX);
            }
            _ => {}
        }
        used
    }

    fn reset(&mut self) {
        self.control.clear();
        if self.guest_open {
            let _ = self.to_host.send(PortEvent::Open(false));
        }
        self.guest_open = false;
    }

    fn take_other_used(&mut self) -> u64 {
        std::mem::take(&mut self.other_used)
    }
}

#[cfg(test)]
mod tests {
    use super::super::queue::tests::TestDriver;
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn handshake_names_the_port_and_carries_data() {
        let mem = GuestMemory::new(1 << 20).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut dev = VirtioConsole::new("org.innkeep.agent", tx);
        let mut drivers: Vec<TestDriver> = (0..4)
            .map(|i| {
                TestDriver::new(
                    0x1000 * (i + 1),
                    0x1000 * (i + 1) + 0x400,
                    0x1000 * (i + 1) + 0x800,
                    8,
                )
            })
            .collect();
        let mut queues: Vec<Queue> = drivers.iter().map(|d| d.queue()).collect();
        // The driver posts control buffers, then says it's ready.
        for i in 0..4 {
            drivers[CTRL_RX].post(&mem, &[(0x10000 + 0x100 * i, 0x100, true)]);
        }
        mem.write(0x20000, &control(0, DEVICE_READY, 1)).unwrap();
        drivers[CTRL_TX].post(&mem, &[(0x20000, 8, false)]);
        dev.process_queue(CTRL_TX, &mut queues, &mem);
        assert_eq!(dev.take_other_used(), 1 << CTRL_RX);
        let mut m = [0u8; 8];
        mem.read(0x10000, &mut m).unwrap();
        assert_eq!(m.to_vec(), control(0, DEVICE_ADD, 1));
        // Port ready: the device names it and opens the host end.
        mem.write(0x20000, &control(0, PORT_READY, 1)).unwrap();
        drivers[CTRL_TX].post(&mem, &[(0x20000, 8, false)]);
        dev.process_queue(CTRL_TX, &mut queues, &mem);
        let mut name = [0u8; 25];
        mem.read(0x10100, &mut name).unwrap();
        assert_eq!(&name[..8], &control(0, PORT_NAME, 1)[..]);
        assert_eq!(&name[8..], b"org.innkeep.agent");
        // The guest opens the port.
        mem.write(0x20000, &control(0, PORT_OPEN, 1)).unwrap();
        drivers[CTRL_TX].post(&mem, &[(0x20000, 8, false)]);
        dev.process_queue(CTRL_TX, &mut queues, &mem);
        assert_eq!(rx.try_recv().unwrap(), PortEvent::Open(true));
        assert!(dev.guest_open());
        // Guest to host.
        mem.write(0x30000, b"hello host").unwrap();
        drivers[PORT_TX].post(&mem, &[(0x30000, 10, false)]);
        dev.process_queue(PORT_TX, &mut queues, &mem);
        assert_eq!(
            rx.try_recv().unwrap(),
            PortEvent::Data(b"hello host".to_vec())
        );
        // Host to guest, before and after the guest posts a buffer.
        dev.push(b"hello guest");
        assert!(!dev.flush(&mut queues, &mem));
        drivers[PORT_RX].post(&mem, &[(0x40000, 64, true)]);
        assert!(dev.process_queue(PORT_RX, &mut queues, &mem));
        let mut b = [0u8; 11];
        mem.read(0x40000, &mut b).unwrap();
        assert_eq!(&b, b"hello guest");
        assert_eq!(drivers[PORT_RX].used_entry(&mem, 0).1, 11);
    }
}
