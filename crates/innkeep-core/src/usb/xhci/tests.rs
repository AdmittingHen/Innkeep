// SPDX-License-Identifier: GPL-2.0-or-later
//! Drives the controller the way an OS driver does: rings, contexts,
//! enumeration of a tablet and a disk, NAKed interrupt transfers.

use super::*;
use crate::input::InputSink;
use crate::usb::hid::Tablet;
use crate::usb::storage::MassStorage;

struct NoIrq;
impl IrqLine for NoIrq {
    fn set_level(&self, _irq: u32, _high: bool) {}
}

const DCBAA: u64 = 0x1000;
const CMD_RING: u64 = 0x2000;
const EVENT_RING: u64 = 0x3000;
const ERST: u64 = 0x4000;
const INPUT: u64 = 0x5000;
const OUTPUT: u64 = 0x6000;
const BUF: u64 = 0x10000;

struct Driver {
    mem: Arc<GuestMemory>,
    hc: Xhci,
    cmd: u64,
    ev: u64,
    ev_cycle: bool,
    rings: std::collections::HashMap<usize, u64>,
}

impl Driver {
    fn new() -> Self {
        let mem = Arc::new(GuestMemory::new(1 << 20).unwrap());
        let hc = Xhci::new(Arc::clone(&mem), Arc::new(NoIrq), 0, None);
        Self {
            mem,
            hc,
            cmd: CMD_RING,
            ev: EVENT_RING,
            ev_cycle: true,
            rings: Default::default(),
        }
    }

    fn w(&mut self, off: u64, v: u32) {
        self.hc.bar_write(0, off, &v.to_le_bytes());
    }

    fn r(&mut self, off: u64) -> u32 {
        let mut b = [0u8; 4];
        self.hc.bar_read(0, off, &mut b);
        u32::from_le_bytes(b)
    }

    fn start(&mut self) {
        let ver = self.r(0);
        assert_eq!(ver & 0xFF, CAP_LENGTH as u32);
        self.w(OP + 0x38, 8);
        self.w(OP + 0x30, DCBAA as u32);
        self.w(OP + 0x18, CMD_RING as u32 | 1);
        self.mem.write(ERST, &EVENT_RING.to_le_bytes()).unwrap();
        self.mem.write(ERST + 8, &32u32.to_le_bytes()).unwrap();
        self.w(RUNTIME + 0x28, 1);
        self.w(RUNTIME + 0x38, EVENT_RING as u32);
        self.w(RUNTIME + 0x30, ERST as u32);
        self.w(RUNTIME + 0x34, 0);
        self.w(RUNTIME + 0x20, 2);
        self.w(OP, CMD_RUN | CMD_INTE);
        assert_eq!(self.r(OP + 4) & STS_HALTED, 0);
    }

    fn trb(&self, addr: u64, param: u64, status: u32, control: u32) {
        let t = Trb {
            param,
            status,
            control,
        };
        self.mem.write(addr, &t.bytes()).unwrap();
    }

    fn event(&mut self) -> Option<Trb> {
        let t = Trb::read(&self.mem, self.ev).unwrap();
        if t.cycle() != self.ev_cycle {
            return None;
        }
        self.ev += 16;
        if self.ev == EVENT_RING + 32 * 16 {
            self.ev = EVENT_RING;
            self.ev_cycle = !self.ev_cycle;
        }
        let deq = self.ev as u32 | 8;
        self.w(RUNTIME + 0x38, deq);
        Some(t)
    }

    fn wait_event(&mut self) -> Trb {
        for _ in 0..200 {
            if let Some(t) = self.event() {
                return t;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("no event");
    }

    fn command(&mut self, param: u64, control: u32) -> (u32, usize) {
        self.trb(self.cmd, param, 0, control | 1);
        self.cmd += 16;
        self.w(DOORBELLS, 0);
        let e = self.wait_event();
        assert_eq!(e.kind(), EV_COMMAND_COMPLETE);
        (e.status >> 24, (e.control >> 24) as usize)
    }

    fn queue(&mut self, dci: usize, param: u64, status: u32, control: u32) -> u64 {
        let at = *self.rings.get(&dci).unwrap();
        self.trb(at, param, status, control | 1);
        self.rings.insert(dci, at + 16);
        at
    }

    fn reset_port(&mut self, port: usize) -> u32 {
        let off = PORT_REGS + 0x10 * (port as u64 - 1);
        let sc = self.r(off);
        assert_ne!(sc & PORT_CCS, 0, "port {port} connected");
        self.w(off, PORT_PR);
        let sc = self.r(off);
        assert_ne!(sc & PORT_PED, 0);
        assert_ne!(sc & PORT_PRC, 0);
        // Port status change events for the connect and the reset.
        while let Some(e) = self.event() {
            assert_eq!(e.kind(), EV_PORT_STATUS);
        }
        self.w(off, PORT_PP | PORT_CHANGE_BITS);
        assert_eq!(self.r(off) & PORT_CHANGE_BITS, 0);
        (sc >> PORT_SPEED_SHIFT) & 0xF
    }

    /// Enable Slot + Address Device; EP0 ring at `ring`.
    fn enumerate(&mut self, port: usize, ring: u64) -> usize {
        let (cc, slot) = self.command(0, CMD_ENABLE_SLOT << 10);
        assert_eq!(cc, CC_SUCCESS);
        let out = OUTPUT + slot as u64 * 0x400;
        self.mem
            .write(DCBAA + slot as u64 * 8, &out.to_le_bytes())
            .unwrap();
        self.mem.write(INPUT, &[0u8; 0x400]).unwrap();
        self.mem.write(INPUT + 4, &3u32.to_le_bytes()).unwrap();
        self.mem
            .write(INPUT + 32, &((1u32 << 27) | (3 << 20)).to_le_bytes())
            .unwrap();
        self.mem
            .write(INPUT + 36, &((port as u32) << 16).to_le_bytes())
            .unwrap();
        self.mem
            .write(
                INPUT + 64 + 4,
                &((64u32 << 16) | (4 << 3) | (3 << 1)).to_le_bytes(),
            )
            .unwrap();
        self.mem
            .write(INPUT + 64 + 8, &(ring | 1).to_le_bytes())
            .unwrap();
        self.rings.insert(1, ring);
        let (cc, s) = self.command(INPUT, (CMD_ADDRESS_DEVICE << 10) | ((slot as u32) << 24));
        assert_eq!((cc, s), (CC_SUCCESS, slot));
        let dw3 = u32::from_le_bytes({
            let mut b = [0u8; 4];
            self.mem.read(out + 12, &mut b).unwrap();
            b
        });
        assert_eq!(dw3 >> 27, SLOT_ADDRESSED);
        assert_eq!(dw3 & 0xFF, slot as u32);
        slot
    }

    /// A control IN transfer; returns the data and the events' codes.
    fn control_in(&mut self, slot: usize, setup: [u8; 8], len: u32) -> (Vec<u8>, Vec<(u32, u32)>) {
        self.mem.write(BUF, &vec![0u8; len as usize]).unwrap();
        self.queue(
            1,
            u64::from_le_bytes(setup),
            8,
            (TRB_SETUP << 10) | TRB_IDT | (3 << 16),
        );
        self.queue(1, BUF, len, (TRB_DATA << 10) | TRB_DIR_IN | TRB_ISP);
        self.queue(1, 0, 0, (TRB_STATUS << 10) | TRB_IOC);
        self.w(DOORBELLS + 4 * slot as u64, 1);
        let mut events = Vec::new();
        loop {
            let e = self.wait_event();
            assert_eq!(e.kind(), EV_TRANSFER);
            events.push((e.status >> 24, e.status & 0xFF_FFFF));
            let t = Trb::read(&self.mem, e.param).unwrap();
            if t.kind() == TRB_STATUS
                || e.status >> 24 != CC_SUCCESS && e.status >> 24 != CC_SHORT_PACKET
            {
                break;
            }
        }
        let mut data = vec![0u8; len as usize];
        self.mem.read(BUF, &mut data).unwrap();
        (data, events)
    }

    fn configure(&mut self, slot: usize, dci: usize, ep_type: u32, max_packet: u32, ring: u64) {
        self.mem.write(INPUT, &[0u8; 0x400]).unwrap();
        self.mem
            .write(INPUT + 4, &(1u32 | (1 << dci)).to_le_bytes())
            .unwrap();
        self.mem
            .write(
                INPUT + 32,
                &(((dci as u32) << 27) | (3 << 20)).to_le_bytes(),
            )
            .unwrap();
        let ctx = INPUT + 32 + dci as u64 * 32;
        self.mem
            .write(
                ctx + 4,
                &((max_packet << 16) | (ep_type << 3) | (3 << 1)).to_le_bytes(),
            )
            .unwrap();
        self.mem.write(ctx + 8, &(ring | 1).to_le_bytes()).unwrap();
        self.rings.insert(dci, ring);
        let (cc, _) = self.command(INPUT, (CMD_CONFIGURE_EP << 10) | ((slot as u32) << 24));
        assert_eq!(cc, CC_SUCCESS);
    }
}

#[test]
fn enumerates_a_tablet_and_waits_for_reports() {
    let mut d = Driver::new();
    let (tablet, feed) = Tablet::new();
    assert_eq!(d.hc.attach(Box::new(tablet)), Some(5));
    d.start();
    assert_eq!(d.reset_port(5), Speed::High as u32);
    let slot = d.enumerate(5, 0x7000);

    // GET_DESCRIPTOR(device), asking for more than there is: short packet
    // on the data stage, then success on the status stage.
    let (data, events) = d.control_in(slot, [0x80, 6, 0, 1, 0, 0, 64, 0], 64);
    assert_eq!(&data[..2], &[18, 1]);
    assert_eq!(events, vec![(CC_SHORT_PACKET, 64 - 18), (CC_SUCCESS, 0)]);
    // An unknown request stalls and halts EP0; Reset Endpoint recovers it.
    let (_, events) = d.control_in(slot, [0x80, 6, 0, 0x0F, 0, 0, 8, 0], 8);
    assert_eq!(events, vec![(CC_STALL, 0)]);
    assert_eq!(
        d.command(0, (CMD_RESET_EP << 10) | (1 << 16) | ((slot as u32) << 24))
            .0,
        CC_SUCCESS
    );
    let (data, _) = d.control_in(slot, [0x80, 6, 0, 2, 0, 0, 9, 0], 9);
    assert_eq!(data[1], 2); // configuration descriptor

    // Interrupt IN endpoint 1 (DCI 3): NAKs until the pointer moves.
    d.configure(slot, 3, 7, 8, 0x8000);
    let at = d.queue(3, BUF + 0x100, 8, (TRB_NORMAL << 10) | TRB_IOC | TRB_ISP);
    d.w(DOORBELLS + 4 * slot as u64, 3);
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(d.event().is_none());
    feed.pointer(0, 767, 1024, 768, 4);
    let e = d.wait_event();
    assert_eq!(e.param, at);
    assert_eq!((e.status >> 24, e.status & 0xFF_FFFF), (CC_SHORT_PACKET, 2));
    let mut report = [0u8; 6];
    d.mem.read(BUF + 0x100, &mut report).unwrap();
    assert_eq!(report, [4, 0, 0, 0xFF, 0x7F, 0]);

    // Stop Endpoint writes the dequeue pointer back.
    assert_eq!(
        d.command(0, (CMD_STOP_EP << 10) | (3 << 16) | ((slot as u32) << 24))
            .0,
        CC_SUCCESS
    );
    let mut deq = [0u8; 8];
    d.mem
        .read(OUTPUT + slot as u64 * 0x400 + 3 * 32 + 8, &mut deq)
        .unwrap();
    assert_eq!(u64::from_le_bytes(deq), 0x8010 | 1);
}

#[test]
fn reads_a_sector_from_a_usb_disk() {
    let path = std::env::temp_dir().join(format!("innkeep-xhci-disk-{}", std::process::id()));
    let mut img = vec![0u8; 16 * 512];
    img[512..516].copy_from_slice(b"BOOT");
    std::fs::write(&path, &img).unwrap();
    let mut d = Driver::new();
    assert_eq!(
        d.hc.attach(Box::new(MassStorage::open(&path, true).unwrap())),
        Some(5)
    );
    d.start();
    d.reset_port(5);
    let slot = d.enumerate(5, 0x7000);
    d.configure(slot, 3, 6, 512, 0x8000); // bulk IN
    d.configure(slot, 4, 2, 512, 0x9000); // bulk OUT

    let mut cbw = vec![0u8; 31];
    cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes());
    cbw[4] = 7;
    cbw[8..12].copy_from_slice(&512u32.to_le_bytes());
    cbw[12] = 0x80;
    cbw[14] = 10;
    cbw[15..25].copy_from_slice(&[0x28, 0, 0, 0, 0, 1, 0, 0, 1, 0]);
    d.mem.write(BUF, &cbw).unwrap();
    d.queue(4, BUF, 31, (TRB_NORMAL << 10) | TRB_IOC);
    d.w(DOORBELLS + 4 * slot as u64, 4);
    assert_eq!(d.wait_event().status >> 24, CC_SUCCESS);

    // Data in two chained TRBs, then the status block.
    d.queue(
        3,
        BUF + 0x1000,
        256,
        (TRB_NORMAL << 10) | TRB_CHAIN | TRB_ISP,
    );
    d.queue(3, BUF + 0x1100, 256, (TRB_NORMAL << 10) | TRB_IOC | TRB_ISP);
    d.queue(3, BUF + 0x2000, 13, (TRB_NORMAL << 10) | TRB_IOC | TRB_ISP);
    d.w(DOORBELLS + 4 * slot as u64, 3);
    assert_eq!(d.wait_event().status, CC_SUCCESS << 24);
    assert_eq!(d.wait_event().status, CC_SUCCESS << 24);
    let mut sector = [0u8; 4];
    d.mem.read(BUF + 0x1000, &mut sector).unwrap();
    assert_eq!(&sector, b"BOOT");
    let mut csw = [0u8; 13];
    d.mem.read(BUF + 0x2000, &mut csw).unwrap();
    assert_eq!(&csw[0..4], &0x5342_5355u32.to_le_bytes());
    assert_eq!((csw[4], csw[12]), (7, 0));
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn event_ring_wraps_and_backlogs() {
    let mut d = Driver::new();
    d.start();
    // 40 no-op commands through a 32-entry event ring, taking events as
    // they come: the ring wraps and the cycle bit flips.
    for _ in 0..40 {
        assert_eq!(d.command(0, CMD_NOOP << 10).0, CC_SUCCESS);
    }
    // Now let 40 pile up without taking them: 31 fit, the rest wait.
    let base = d.cmd;
    for k in 0..40u64 {
        d.trb(base + k * 16, 0, 0, (CMD_NOOP << 10) | 1);
    }
    d.cmd = base + 40 * 16;
    d.w(DOORBELLS, 0);
    let mut n = 0;
    while d.event().is_some() {
        n += 1;
    }
    assert_eq!(n, 40);
}

struct CountMsi(std::sync::atomic::AtomicUsize);
impl IrqLine for CountMsi {
    fn set_level(&self, _irq: u32, _high: bool) {}
    fn signal_msi(&self, _a: u64, _d: u32) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn msi_clears_pending_and_waits_for_the_handler() {
    use std::sync::atomic::Ordering::SeqCst;
    let msi = Arc::new(CountMsi(Default::default()));
    let mut d = Driver::new();
    d.hc = Xhci::new(Arc::clone(&d.mem), msi.clone(), 0, None);
    d.hc.lock().msi = Some((0xFEE0_0000, 0x41));
    d.start();
    let ring = |d: &mut Driver, n: u64| {
        for _ in 0..n {
            d.trb(d.cmd, 0, 0, (CMD_NOOP << 10) | 1);
            d.cmd += 16;
        }
        d.w(DOORBELLS, 0);
    };
    // Two events at once: one interrupt, and IP doesn't stay set.
    ring(&mut d, 2);
    assert_eq!(msi.0.load(SeqCst), 1);
    assert_eq!(d.r(RUNTIME + 0x20) & 1, 0);
    // More events while the handler is busy (EHB set): no interrupt yet.
    ring(&mut d, 1);
    assert_eq!(msi.0.load(SeqCst), 1);
    // This driver clears EHB with every event it takes: while events
    // remain, each clear interrupts again.
    d.event().unwrap();
    assert_eq!(msi.0.load(SeqCst), 2);
    d.event().unwrap();
    assert_eq!(msi.0.load(SeqCst), 3);
    d.event().unwrap();
    assert!(d.event().is_none());
    assert_eq!(msi.0.load(SeqCst), 3);
    // Nothing left: the next event interrupts at once.
    ring(&mut d, 1);
    assert_eq!(msi.0.load(SeqCst), 4);
}

/// edk2's xHCI driver asks for an event on every stage of a control
/// transfer and counts the bytes from the data stage's own event.
#[test]
fn every_control_stage_with_ioc_gets_its_event() {
    let mut d = Driver::new();
    let (tablet, _feed) = Tablet::new();
    assert_eq!(d.hc.attach(Box::new(tablet)), Some(5));
    d.start();
    d.reset_port(5);
    let slot = d.enumerate(5, 0x7000);
    d.mem.write(BUF, &[0u8; 18]).unwrap();
    let setup = d.queue(
        1,
        u64::from_le_bytes([0x80, 6, 0, 1, 0, 0, 18, 0]),
        8,
        (TRB_SETUP << 10) | TRB_IDT | TRB_IOC | (3 << 16),
    );
    let data = d.queue(
        1,
        BUF,
        18,
        (TRB_DATA << 10) | TRB_DIR_IN | TRB_ISP | TRB_IOC,
    );
    let status = d.queue(1, 0, 0, (TRB_STATUS << 10) | TRB_IOC);
    d.w(DOORBELLS + 4 * slot as u64, 1);
    let mut got = Vec::new();
    for _ in 0..3 {
        let e = d.wait_event();
        got.push((e.param, e.status >> 24, e.status & 0xFF_FFFF));
    }
    assert_eq!(
        got,
        vec![
            (setup, CC_SUCCESS, 0),
            (data, CC_SUCCESS, 0),
            (status, CC_SUCCESS, 0)
        ]
    );
}
