// SPDX-License-Identifier: GPL-2.0-or-later
//! A USB network adapter: CDC-NCM (Network Control Model), which Windows 10
//! and 11 (UsbNcm.sys), Linux (cdc_ncm) and macOS drive with drivers they
//! ship, so a guest gets a network without installing anything. Frames go
//! to the same backends as virtio-net (user networking or a tap).
//!
//! Frames are batched in NTBs (NCM Transfer Blocks), 16-bit format only:
//! an NTH16 header, the datagrams, and an NDP16 table pointing at them.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::{Descriptors, Kick, Setup, Speed, Transfer, UsbDevice, GET_INTERFACE, SET_INTERFACE};
use crate::virtio::NetBackend;

const NOTIFY_IN: u8 = 1; // interrupt IN 0x81
const BULK: u8 = 2; // bulk IN 0x82, bulk OUT 0x02

/// Largest NTB either way, and the datagrams in one.
const NTB_MAX: u32 = 16384;
const MAX_DATAGRAM: usize = 1514;
/// Frames waiting for the guest; more are dropped, as on a real wire.
const RX_QUEUE: usize = 512;

const NTH16_SIG: u32 = 0x484D_434E; // "NCMH"
const NDP16_SIG: u32 = 0x304D_434E; // "NCM0" (no CRC)
const NDP16_SIG_CRC: u32 = 0x314D_434E; // "NCM1"

/// Frames from the host side, and a way to wake the controller for them.
#[derive(Clone, Default)]
pub struct UsbNetRx {
    queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    kick: Arc<Mutex<Option<Kick>>>,
}

impl UsbNetRx {
    /// Delivers a frame from the host to the guest (dropped if the guest
    /// is behind).
    pub fn receive(&self, frame: &[u8]) {
        if frame.is_empty() || frame.len() > MAX_DATAGRAM {
            return;
        }
        {
            let mut q = self.queue.lock().expect("usb net rx");
            if q.len() >= RX_QUEUE {
                return;
            }
            q.push_back(frame.to_vec());
        }
        if let Some(kick) = self.kick.lock().expect("usb net kick").as_ref() {
            kick();
        }
    }
}

pub struct UsbNet {
    desc: Descriptors,
    backend: Box<dyn NetBackend>,
    rx: UsbNetRx,
    /// The data interface's alternate setting: 1 means running.
    data_alt: u8,
    /// Notifications still to send (connection speed, then link up).
    notify: VecDeque<Vec<u8>>,
    ntb_in_max: u32,
    seq: u16,
    /// Frames the guest sent and received, for messages.
    pub sent: u64,
    pub received: u64,
}

impl UsbNet {
    pub fn new(mac: [u8; 6], backend: Box<dyn NetBackend>) -> (Self, UsbNetRx) {
        let rx = UsbNetRx::default();
        let mut config = Vec::new();
        // An interface association groups the two interfaces into one
        // function, so Windows matches USB\Class_02&SubClass_0D.
        config.extend_from_slice(&[8, 0x0B, 0, 2, 0x02, 0x0D, 0x00, 0]);
        config.extend(Descriptors::interface(0, 1, 0x02, 0x0D, 0x00));
        config.extend_from_slice(&[5, 0x24, 0x00, 0x10, 0x01]); // header, CDC 1.10
        config.extend_from_slice(&[5, 0x24, 0x06, 0, 1]); // union: 0 controls 1
        let mut eth = vec![13, 0x24, 0x0F, 4]; // Ethernet networking, MAC in string 4
        eth.extend_from_slice(&0u32.to_le_bytes()); // no statistics
        eth.extend_from_slice(&(MAX_DATAGRAM as u16).to_le_bytes());
        eth.extend_from_slice(&[0, 0, 0]); // no multicast filters, no power filters
        config.extend(eth);
        config.extend_from_slice(&[6, 0x24, 0x1A, 0x00, 0x01, 0x00]); // NCM 1.00
        config.extend(Descriptors::endpoint(0x80 | NOTIFY_IN, 3, 16, 8));
        // Data interface: alternate 0 has no endpoints (stopped), 1 has
        // the bulk pair.
        config.extend_from_slice(&[9, 4, 1, 0, 0, 0x0A, 0x00, 0x01, 0]);
        config.extend_from_slice(&[9, 4, 1, 1, 2, 0x0A, 0x00, 0x01, 0]);
        config.extend(Descriptors::endpoint(0x80 | BULK, 2, 512, 0));
        config.extend(Descriptors::endpoint(BULK, 2, 512, 0));
        let mac_string: String = mac.iter().map(|b| format!("{b:02X}")).collect();
        let dev = Self {
            desc: Descriptors {
                // Class EF/02/01: a composite device described by an
                // interface association.
                device: {
                    let mut d = Descriptors::device_descriptor(0x1d6b, 0x0109, 0xEF, 64);
                    d[5] = 0x02;
                    d[6] = 0x01;
                    d
                },
                config: Descriptors::config_descriptor(&[config], 2, 0x80, 50),
                strings: vec![
                    "Innkeep".into(),
                    "Innkeep USB Ethernet (CDC-NCM)".into(),
                    "INNKEEP-NCM-1".into(),
                    mac_string,
                ],
                configuration: 0,
            },
            backend,
            rx: rx.clone(),
            data_alt: 0,
            notify: VecDeque::new(),
            ntb_in_max: NTB_MAX,
            seq: 0,
            sent: 0,
            received: 0,
        };
        (dev, rx)
    }

    /// The data interface started: tell the host the link speed and that
    /// the cable is in.
    fn link_up(&mut self) {
        self.notify.clear();
        let mut speed = vec![0xA1, 0x2A, 0, 0, 0, 0, 8, 0];
        speed.extend_from_slice(&1_000_000_000u32.to_le_bytes()); // down
        speed.extend_from_slice(&1_000_000_000u32.to_le_bytes()); // up
        self.notify.push_back(speed);
        self.notify.push_back(vec![0xA1, 0x00, 1, 0, 0, 0, 0, 0]); // connected
    }

    fn ntb_parameters() -> Vec<u8> {
        let mut p = Vec::with_capacity(28);
        p.extend_from_slice(&28u16.to_le_bytes()); // wLength
        p.extend_from_slice(&1u16.to_le_bytes()); // 16-bit NTBs only
        p.extend_from_slice(&NTB_MAX.to_le_bytes()); // dwNtbInMaxSize
        p.extend_from_slice(&4u16.to_le_bytes()); // wNdpInDivisor
        p.extend_from_slice(&0u16.to_le_bytes()); // wNdpInPayloadRemainder
        p.extend_from_slice(&4u16.to_le_bytes()); // wNdpInAlignment
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&NTB_MAX.to_le_bytes()); // dwNtbOutMaxSize
        p.extend_from_slice(&4u16.to_le_bytes()); // wNdpOutDivisor
        p.extend_from_slice(&0u16.to_le_bytes()); // wNdpOutPayloadRemainder
        p.extend_from_slice(&4u16.to_le_bytes()); // wNdpOutAlignment
        p.extend_from_slice(&0u16.to_le_bytes()); // no datagram limit
        p
    }

    /// Takes an NTB from the guest apart and sends its datagrams.
    fn take_ntb(&mut self, ntb: &[u8]) {
        let u16_at = |o: usize| {
            ntb.get(o..o + 2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]) as usize)
        };
        let u32_at = |o: usize| {
            ntb.get(o..o + 4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };
        if u32_at(0) != Some(NTH16_SIG) {
            return;
        }
        let Some(mut ndp) = u16_at(10) else { return };
        // NDPs chain; a few is plenty (and stops a loop).
        for _ in 0..16 {
            if ndp == 0 {
                break;
            }
            let sig = u32_at(ndp);
            if sig != Some(NDP16_SIG) && sig != Some(NDP16_SIG_CRC) {
                break;
            }
            let len = u16_at(ndp + 4).unwrap_or(0);
            let mut entry = ndp + 8;
            while entry + 4 <= ndp + len {
                let (Some(at), Some(n)) = (u16_at(entry), u16_at(entry + 2)) else {
                    break;
                };
                if at == 0 || n == 0 {
                    break;
                }
                if let Some(frame) = ntb.get(at..at + n) {
                    // With CRCs (NCM1) the last four bytes are the FCS.
                    let frame = if sig == Some(NDP16_SIG_CRC) && n > 4 {
                        &frame[..n - 4]
                    } else {
                        frame
                    };
                    // A failed send is a dropped packet, as on a real wire.
                    let _ = self.backend.send(frame);
                    self.sent += 1;
                }
                entry += 4;
            }
            ndp = u16_at(ndp + 6).unwrap_or(0);
        }
    }

    /// Packs waiting frames into an NTB of at most `room` bytes.
    fn build_ntb(&mut self, room: usize) -> Option<Vec<u8>> {
        let room = room.min(self.ntb_in_max as usize);
        let mut q = self.rx.queue.lock().expect("usb net rx");
        if q.is_empty() {
            return None;
        }
        let mut ntb = vec![0u8; 12];
        let mut entries: Vec<(u16, u16)> = Vec::new();
        while let Some(frame) = q.front() {
            let at = (ntb.len() + 3) & !3;
            let ndp_len = 8 + 4 * (entries.len() + 2);
            let end = (at + frame.len() + 3) & !3;
            if end + ndp_len > room {
                break;
            }
            ntb.resize(at, 0);
            ntb.extend_from_slice(frame);
            entries.push((at as u16, frame.len() as u16));
            q.pop_front();
        }
        drop(q);
        if entries.is_empty() {
            return None; // the host's buffer is too small for the next frame
        }
        let ndp = (ntb.len() + 3) & !3;
        ntb.resize(ndp, 0);
        ntb.extend_from_slice(&NDP16_SIG.to_le_bytes());
        ntb.extend_from_slice(&((8 + 4 * (entries.len() + 1)) as u16).to_le_bytes());
        ntb.extend_from_slice(&0u16.to_le_bytes()); // no next NDP
        for (at, n) in &entries {
            ntb.extend_from_slice(&at.to_le_bytes());
            ntb.extend_from_slice(&n.to_le_bytes());
        }
        ntb.extend_from_slice(&[0, 0, 0, 0]);
        let total = ntb.len() as u16;
        ntb[0..4].copy_from_slice(&NTH16_SIG.to_le_bytes());
        ntb[4..6].copy_from_slice(&12u16.to_le_bytes());
        ntb[6..8].copy_from_slice(&self.seq.to_le_bytes());
        ntb[8..10].copy_from_slice(&total.to_le_bytes());
        ntb[10..12].copy_from_slice(&(ndp as u16).to_le_bytes());
        self.seq = self.seq.wrapping_add(1);
        self.received += entries.len() as u64;
        Some(ntb)
    }
}

impl UsbDevice for UsbNet {
    fn speed(&self) -> Speed {
        Speed::High
    }

    fn name(&self) -> String {
        "USB network adapter (CDC-NCM)".into()
    }

    fn reset(&mut self) {
        self.data_alt = 0;
        self.notify.clear();
        self.ntb_in_max = NTB_MAX;
    }

    fn set_kick(&mut self, kick: Kick) {
        *self.rx.kick.lock().expect("usb net kick") = Some(kick);
    }

    fn control(&mut self, setup: &Setup, data: &mut Vec<u8>) -> Result<(), ()> {
        let reply = |data: &mut Vec<u8>, bytes: &[u8]| {
            data.clear();
            data.extend_from_slice(&bytes[..bytes.len().min(usize::from(setup.length))]);
            Ok(())
        };
        // The data interface's alternate settings are this device's.
        if setup.kind() == 0 && setup.recipient() == 1 && setup.index == 1 {
            match setup.request {
                SET_INTERFACE => {
                    self.data_alt = setup.value as u8;
                    if self.data_alt == 1 {
                        self.link_up();
                    } else {
                        self.notify.clear();
                    }
                    return Ok(());
                }
                GET_INTERFACE => return reply(data, &[self.data_alt]),
                _ => {}
            }
        }
        if let Some(r) = self.desc.standard(setup, data) {
            return r;
        }
        if setup.kind() != 1 {
            return Err(());
        }
        match setup.request {
            0x80 => reply(data, &Self::ntb_parameters()), // GET_NTB_PARAMETERS
            0x83 => reply(data, &[0, 0]),                 // GET_NTB_FORMAT: 16-bit
            0x84 => {
                // SET_NTB_FORMAT: only 16-bit.
                if setup.value == 0 {
                    Ok(())
                } else {
                    Err(())
                }
            }
            0x85 => reply(data, &self.ntb_in_max.to_le_bytes()), // GET_NTB_INPUT_SIZE
            0x86 => {
                // SET_NTB_INPUT_SIZE (dwNtbInMaxSize, maybe a datagram count).
                if data.len() >= 4 {
                    let n = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                    self.ntb_in_max = n.clamp(2048, NTB_MAX);
                }
                Ok(())
            }
            0x87 => reply(data, &(MAX_DATAGRAM as u16).to_le_bytes()), // GET_MAX_DATAGRAM_SIZE
            0x88 => Ok(()),                                            // SET_MAX_DATAGRAM_SIZE
            0x89 => reply(data, &[0, 0]),                              // GET_CRC_MODE: none
            0x8A => Ok(()),                                            // SET_CRC_MODE
            // Packet and multicast filters: everything gets through anyway.
            0x40..=0x43 => Ok(()),
            _ => Err(()),
        }
    }

    fn data_in(&mut self, ep: u8, buf: &mut [u8]) -> Transfer {
        match ep {
            NOTIFY_IN => match self.notify.pop_front() {
                Some(n) => {
                    let len = n.len().min(buf.len());
                    buf[..len].copy_from_slice(&n[..len]);
                    Transfer::Done(len)
                }
                None => Transfer::Nak,
            },
            BULK if self.data_alt == 1 => match self.build_ntb(buf.len()) {
                Some(ntb) => {
                    buf[..ntb.len()].copy_from_slice(&ntb);
                    Transfer::Done(ntb.len())
                }
                None => Transfer::Nak,
            },
            BULK => Transfer::Nak,
            _ => Transfer::Stall,
        }
    }

    fn data_out(&mut self, ep: u8, data: &[u8]) -> Transfer {
        if ep != BULK {
            return Transfer::Stall;
        }
        if self.data_alt == 1 {
            self.take_ntb(data);
        }
        Transfer::Done(data.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sink(Arc<Mutex<Vec<Vec<u8>>>>);
    impl NetBackend for Sink {
        fn send(&mut self, frame: &[u8]) -> std::io::Result<()> {
            self.0.lock().unwrap().push(frame.to_vec());
            Ok(())
        }
    }

    fn setup(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> Setup {
        Setup {
            request_type,
            request,
            value,
            index,
            length,
        }
    }

    #[test]
    fn frames_both_ways() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let (mut dev, rx) = UsbNet::new([2, 0, 0, 0, 0, 1], Box::new(Sink(sent.clone())));
        let mut data = Vec::new();
        // Parameters, then start the data interface.
        dev.control(&setup(0xA1, 0x80, 0, 0, 28), &mut data)
            .unwrap();
        assert_eq!(data.len(), 28);
        assert_eq!(dev.data_in(BULK, &mut [0; 64]), Transfer::Nak);
        dev.control(&setup(0x01, SET_INTERFACE, 1, 1, 0), &mut data)
            .unwrap();
        // Speed, then link up.
        let mut n = [0u8; 16];
        assert_eq!(dev.data_in(NOTIFY_IN, &mut n), Transfer::Done(16));
        assert_eq!(n[1], 0x2A);
        assert_eq!(dev.data_in(NOTIFY_IN, &mut n), Transfer::Done(8));
        assert_eq!((n[1], n[2]), (0x00, 1));
        assert_eq!(dev.data_in(NOTIFY_IN, &mut n), Transfer::Nak);

        // Host to guest: two frames in one NTB.
        rx.receive(&[0xAA; 60]);
        rx.receive(&[0xBB; 61]);
        let mut buf = vec![0u8; 16384];
        let Transfer::Done(len) = dev.data_in(BULK, &mut buf) else {
            panic!("no NTB")
        };
        let ntb = &buf[..len];
        assert_eq!(&ntb[0..4], b"NCMH");
        assert_eq!(u16::from_le_bytes([ntb[8], ntb[9]]) as usize, len);
        let ndp = u16::from_le_bytes([ntb[10], ntb[11]]) as usize;
        assert_eq!(&ntb[ndp..ndp + 4], b"NCM0");
        let e = |i: usize| {
            let o = ndp + 8 + 4 * i;
            (
                u16::from_le_bytes([ntb[o], ntb[o + 1]]) as usize,
                u16::from_le_bytes([ntb[o + 2], ntb[o + 3]]) as usize,
            )
        };
        let (a, al) = e(0);
        let (b, bl) = e(1);
        assert_eq!((al, bl, e(2)), (60, 61, (0, 0)));
        assert!(ntb[a..a + 60].iter().all(|&x| x == 0xAA));
        assert!(ntb[b..b + 61].iter().all(|&x| x == 0xBB));
        assert_eq!(a % 4, 0);
        assert_eq!(b % 4, 0);

        // Guest to host: the same NTB comes back out as two frames.
        assert_eq!(dev.data_out(BULK, ntb), Transfer::Done(len));
        let got = sent.lock().unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], vec![0xAA; 60]);
        assert_eq!(got[1], vec![0xBB; 61]);
    }
}
