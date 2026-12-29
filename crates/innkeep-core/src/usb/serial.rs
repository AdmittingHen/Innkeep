// SPDX-License-Identifier: GPL-2.0-or-later
//! A USB serial port: CDC-ACM, which Windows 10 and 11 (usbser.sys), Linux
//! (cdc_acm, `/dev/ttyACM*`) and macOS drive with drivers they ship. It
//! carries the guest agent's channel where the guest has no virtio-console
//! driver (Windows on Arm without virtio-win): bytes and open/close
//! (the guest raising and dropping DTR) reach the host as the same
//! [`PortEvent`]s a virtio-console port gives.

use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use super::{Descriptors, Kick, Setup, Speed, Transfer, UsbDevice};
use crate::virtio::PortEvent;

const NOTIFY_IN: u8 = 1; // interrupt IN 0x81
const BULK: u8 = 2; // bulk IN 0x82, bulk OUT 0x02
/// Bytes waiting for the guest; more are dropped.
const TX_LIMIT: usize = 4 << 20;

/// The host's side: bytes to the guest.
#[derive(Clone, Default)]
pub struct SerialTx {
    queue: Arc<Mutex<VecDeque<u8>>>,
    kick: Arc<Mutex<Option<Kick>>>,
    open: Arc<std::sync::atomic::AtomicBool>,
}

impl SerialTx {
    /// Queues bytes for the guest. False (and nothing queued) while no
    /// program in the guest has the port open.
    pub fn send(&self, data: &[u8]) -> bool {
        if !self.open.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        {
            let mut q = self.queue.lock().expect("usb serial tx");
            if q.len() + data.len() > TX_LIMIT {
                return false;
            }
            q.extend(data);
        }
        if let Some(k) = self.kick.lock().expect("usb serial kick").as_ref() {
            k();
        }
        true
    }
}

pub struct UsbSerial {
    desc: Descriptors,
    tx: SerialTx,
    to_host: Sender<PortEvent>,
    line_coding: [u8; 7],
}

impl UsbSerial {
    /// A serial port named `name` (its USB product string).
    pub fn new(name: &str, to_host: Sender<PortEvent>) -> (Self, SerialTx) {
        let tx = SerialTx::default();
        let mut config = Vec::new();
        // Interface association: the two interfaces are one function.
        config.extend_from_slice(&[8, 0x0B, 0, 2, 0x02, 0x02, 0x01, 0]);
        config.extend(Descriptors::interface(0, 1, 0x02, 0x02, 0x01));
        config.extend_from_slice(&[5, 0x24, 0x00, 0x10, 0x01]); // header, CDC 1.10
        config.extend_from_slice(&[5, 0x24, 0x01, 0x00, 1]); // call management: data on 1
        config.extend_from_slice(&[4, 0x24, 0x02, 0x02]); // ACM: line coding, control lines
        config.extend_from_slice(&[5, 0x24, 0x06, 0, 1]); // union: 0 controls 1
        config.extend(Descriptors::endpoint(0x80 | NOTIFY_IN, 3, 16, 8));
        config.extend(Descriptors::interface(1, 2, 0x0A, 0x00, 0x00));
        config.extend(Descriptors::endpoint(0x80 | BULK, 2, 512, 0));
        config.extend(Descriptors::endpoint(BULK, 2, 512, 0));
        let dev = Self {
            desc: Descriptors {
                device: {
                    let mut d = Descriptors::device_descriptor(0x1d6b, 0x0104, 0xEF, 64);
                    d[5] = 0x02;
                    d[6] = 0x01;
                    d
                },
                config: Descriptors::config_descriptor(&[config], 2, 0x80, 50),
                strings: vec!["Innkeep".into(), name.into(), "INNKEEP-ACM-1".into()],
                configuration: 0,
            },
            tx: tx.clone(),
            to_host,
            // 115200 8N1.
            line_coding: [0x00, 0xC2, 0x01, 0x00, 0, 0, 8],
        };
        (dev, tx)
    }

    fn set_open(&mut self, open: bool) {
        let was = self.tx.open.swap(open, std::sync::atomic::Ordering::AcqRel);
        if was != open {
            if !open {
                self.tx.queue.lock().expect("usb serial tx").clear();
            }
            let _ = self.to_host.send(PortEvent::Open(open));
        }
    }
}

impl UsbDevice for UsbSerial {
    fn speed(&self) -> Speed {
        Speed::High
    }

    fn name(&self) -> String {
        "USB serial port (CDC-ACM)".into()
    }

    fn reset(&mut self) {
        self.set_open(false);
    }

    fn set_kick(&mut self, kick: Kick) {
        *self.tx.kick.lock().expect("usb serial kick") = Some(kick);
    }

    fn control(&mut self, setup: &Setup, data: &mut Vec<u8>) -> Result<(), ()> {
        if let Some(r) = self.desc.standard(setup, data) {
            return r;
        }
        if setup.kind() != 1 {
            return Err(());
        }
        match setup.request {
            0x20 => {
                // SET_LINE_CODING: speed and framing mean nothing here.
                if data.len() >= 7 {
                    self.line_coding.copy_from_slice(&data[..7]);
                }
                Ok(())
            }
            0x21 => {
                data.clear();
                let n = self.line_coding.len().min(usize::from(setup.length));
                data.extend_from_slice(&self.line_coding[..n]);
                Ok(())
            }
            // SET_CONTROL_LINE_STATE: DTR is a program having the port open.
            0x22 => {
                self.set_open(setup.value & 1 != 0);
                Ok(())
            }
            0x23 => Ok(()), // SEND_BREAK
            _ => Err(()),
        }
    }

    fn data_in(&mut self, ep: u8, buf: &mut [u8]) -> Transfer {
        match ep {
            NOTIFY_IN => Transfer::Nak,
            BULK => {
                let mut q = self.tx.queue.lock().expect("usb serial tx");
                if q.is_empty() {
                    return Transfer::Nak;
                }
                let n = q.len().min(buf.len());
                for (b, v) in buf.iter_mut().zip(q.drain(..n)) {
                    *b = v;
                }
                Transfer::Done(n)
            }
            _ => Transfer::Stall,
        }
    }

    fn data_out(&mut self, ep: u8, data: &[u8]) -> Transfer {
        if ep != BULK {
            return Transfer::Stall;
        }
        if !data.is_empty() {
            // Data means someone has the port open, DTR or not (some
            // programs never raise it).
            self.set_open(true);
            let _ = self.to_host.send(PortEvent::Data(data.to_vec()));
        }
        Transfer::Done(data.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(request: u8, value: u16, length: u16) -> Setup {
        Setup {
            request_type: 0x21 | if request == 0x21 { 0x80 } else { 0 },
            request,
            value,
            index: 0,
            length,
        }
    }

    #[test]
    fn bytes_both_ways_and_dtr_opens() {
        let (to_host, events) = std::sync::mpsc::channel();
        let (mut dev, tx) = UsbSerial::new("Innkeep agent", to_host);
        // Nothing reaches a closed port.
        assert!(!tx.send(b"early"));
        let mut data = Vec::new();
        dev.control(&class(0x22, 3, 0), &mut data).unwrap();
        assert!(matches!(events.try_recv(), Ok(PortEvent::Open(true))));
        dev.control(&class(0x21, 0, 7), &mut data).unwrap();
        assert_eq!(data, [0x00, 0xC2, 0x01, 0x00, 0, 0, 8]);
        assert!(tx.send(b"hello"));
        let mut buf = [0u8; 3];
        assert_eq!(dev.data_in(BULK, &mut buf), Transfer::Done(3));
        assert_eq!(&buf, b"hel");
        assert_eq!(dev.data_in(BULK, &mut buf), Transfer::Done(2));
        assert_eq!(dev.data_in(BULK, &mut buf), Transfer::Nak);
        assert_eq!(dev.data_out(BULK, b"from guest"), Transfer::Done(10));
        assert!(matches!(events.try_recv(), Ok(PortEvent::Data(d)) if d == b"from guest"));
        dev.control(&class(0x22, 0, 0), &mut data).unwrap();
        assert!(matches!(events.try_recv(), Ok(PortEvent::Open(false))));
        assert!(!tx.send(b"late"));
    }
}
