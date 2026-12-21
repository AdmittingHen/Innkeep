// SPDX-License-Identifier: GPL-2.0-or-later
//! virtio-net (virtio 1.x, section 5.1) with a pluggable host backend.
//!
//! Queue 0 receives (host to guest), queue 1 transmits (guest to host).
//! Every frame carries a 12-byte `virtio_net_hdr`; no offloads are offered
//! yet, so the header is all zeros apart from `num_buffers`.

use std::io;

use super::{read_config_bytes, Queue, VirtioDevice, F_VERSION_1, TYPE_NET};
use crate::memory::GuestMemory;

const F_MAC: u64 = 1 << 5;

const RX_QUEUE: usize = 0;
const TX_QUEUE: usize = 1;
const QUEUE_SIZE: u16 = 256;
/// `struct virtio_net_hdr_v1`, used when VERSION_1 is negotiated.
pub const NET_HDR_LEN: usize = 12;
/// Largest frame accepted from the guest (header + jumbo-free Ethernet).
const MAX_TX: usize = NET_HDR_LEN + 65_550;

/// Where guest frames go. Received frames are pushed in through
/// [`VirtioNet::receive`] by whoever reads the host side.
pub trait NetBackend: Send {
    fn send(&mut self, frame: &[u8]) -> io::Result<()>;
}

pub struct VirtioNet {
    mac: [u8; 6],
    backend: Box<dyn NetBackend>,
    /// Frames dropped because the guest had no receive buffers posted.
    pub rx_dropped: u64,
}

impl VirtioNet {
    pub fn new(mac: [u8; 6], backend: Box<dyn NetBackend>) -> Self {
        Self {
            mac,
            backend,
            rx_dropped: 0,
        }
    }

    /// Delivers a frame from the host to the guest. Returns whether a buffer
    /// was used (so the guest should be interrupted).
    pub fn receive(&mut self, queues: &mut [Queue], mem: &GuestMemory, frame: &[u8]) -> bool {
        let Some(queue) = queues.get_mut(RX_QUEUE) else {
            return false;
        };
        let Some(chain) = queue.pop(mem) else {
            self.rx_dropped += 1;
            return false;
        };
        let mut packet = vec![0u8; NET_HDR_LEN + frame.len()];
        // num_buffers = 1 (the frame fits in this one chain).
        packet[10..12].copy_from_slice(&1u16.to_le_bytes());
        packet[NET_HDR_LEN..].copy_from_slice(frame);
        let written = chain.write_all(mem, &packet);
        queue.add_used(mem, chain.head, written as u32);
        true
    }

    fn transmit(&mut self, queue: &mut Queue, mem: &GuestMemory) -> bool {
        let mut used = false;
        while let Some(chain) = queue.pop(mem) {
            if let Some(data) = chain.read_all(mem, MAX_TX) {
                if data.len() > NET_HDR_LEN {
                    // A failed send is a dropped packet, as on a real wire.
                    let _ = self.backend.send(&data[NET_HDR_LEN..]);
                }
            }
            queue.add_used(mem, chain.head, 0);
            used = true;
        }
        used
    }
}

impl VirtioDevice for VirtioNet {
    fn device_type(&self) -> u32 {
        TYPE_NET
    }

    fn features(&self) -> u64 {
        F_VERSION_1 | F_MAC
    }

    fn queue_max_sizes(&self) -> Vec<u16> {
        vec![QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&self.mac, offset, data);
    }

    fn process_queue(&mut self, index: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        match index {
            TX_QUEUE => queues
                .get_mut(TX_QUEUE)
                .is_some_and(|q| self.transmit(q, mem)),
            // New receive buffers: frames that arrive later will use them.
            _ => false,
        }
    }
}

/// A locally administered MAC address derived from `seed`.
pub fn mac_from_seed(seed: u32) -> [u8; 6] {
    let b = seed.to_be_bytes();
    [0x52, 0x54, 0x00, b[1], b[2], b[3]]
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::super::queue::tests::TestDriver;
    use super::*;

    struct Capture(Arc<Mutex<Vec<Vec<u8>>>>);
    impl NetBackend for Capture {
        fn send(&mut self, frame: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().push(frame.to_vec());
            Ok(())
        }
    }

    #[test]
    fn transmits_and_receives_frames() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut net = VirtioNet::new(mac_from_seed(7), Box::new(Capture(sent.clone())));
        let mem = GuestMemory::new(1 << 20).unwrap();
        let mut rx = TestDriver::new(0x1000, 0x2000, 0x3000, 16);
        let mut tx = TestDriver::new(0x4000, 0x5000, 0x6000, 16);
        let mut queues = vec![rx.queue(), tx.queue()];

        // Guest sends a frame split over header + payload buffers.
        mem.write(0x10000, &[0u8; NET_HDR_LEN]).unwrap();
        mem.write(0x11000, b"FRAME").unwrap();
        tx.post(
            &mem,
            &[(0x10000, NET_HDR_LEN as u32, false), (0x11000, 5, false)],
        );
        assert!(net.process_queue(TX_QUEUE, &mut queues, &mem));
        assert_eq!(sent.lock().unwrap().as_slice(), &[b"FRAME".to_vec()]);

        // No receive buffers yet: dropped.
        assert!(!net.receive(&mut queues, &mem, b"IN"));
        assert_eq!(net.rx_dropped, 1);

        rx.post(&mem, &[(0x20000, 2048, true)]);
        assert!(net.receive(&mut queues, &mem, b"INBOUND"));
        let mut got = vec![0u8; NET_HDR_LEN + 7];
        mem.read(0x20000, &mut got).unwrap();
        assert_eq!(&got[NET_HDR_LEN..], b"INBOUND");
        assert_eq!(u16::from_le_bytes([got[10], got[11]]), 1);
        assert_eq!(rx.used_entry(&mem, 0).1 as usize, NET_HDR_LEN + 7);
    }

    #[test]
    fn config_exposes_mac() {
        let net = VirtioNet::new([1, 2, 3, 4, 5, 6], Box::new(Capture(Default::default())));
        let mut b = [0u8; 6];
        net.read_config(0, &mut b);
        assert_eq!(b, [1, 2, 3, 4, 5, 6]);
    }
}
