// SPDX-License-Identifier: GPL-2.0-or-later
//! An xHCI (USB 3) host controller: eight root ports (1-4 USB 3, 5-8
//! USB 2), up to 32 devices, one interrupter. Every current OS drives it
//! with its built-in driver.
//!
//! Transfers run when the guest rings a doorbell, on the vCPU that rang
//! it. A device with nothing to send yet answers NAK; its transfer stays
//! on the ring and is retried when the device kicks the controller.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use super::{Kick, Setup, Speed, Transfer, UsbDevice};
use crate::backend::IrqLine;
use crate::bus::DeviceAction;
use crate::memory::GuestMemory;
use crate::pci::{BarKind, ConfigSpace, PciDevice};

pub const BAR_SIZE: u64 = 0x10000;
pub const PORTS: usize = 12;
/// Ports 1-4 speak USB 3, 5-12 USB 2 (a keyboard, a tablet, a network
/// adapter, CD and stick drives...).
pub const USB3_PORTS: usize = 4;
const MAX_SLOTS: usize = 32;

const CAP_LENGTH: u64 = 0x40;
const OP: u64 = CAP_LENGTH;
const PORT_REGS: u64 = OP + 0x400;
const RUNTIME: u64 = 0x1000;
const DOORBELLS: u64 = 0x2000;
const EXT_CAPS: u64 = 0x800;

// USBCMD / USBSTS.
const CMD_RUN: u32 = 1 << 0;
const CMD_RESET: u32 = 1 << 1;
const CMD_INTE: u32 = 1 << 2;
const STS_HALTED: u32 = 1 << 0;
const STS_EINT: u32 = 1 << 3;
const STS_PCD: u32 = 1 << 4;

// PORTSC.
const PORT_CCS: u32 = 1 << 0;
const PORT_PED: u32 = 1 << 1;
const PORT_PR: u32 = 1 << 4;
const PORT_PLS_SHIFT: u32 = 5;
const PORT_PLS_MASK: u32 = 0xF << PORT_PLS_SHIFT;
const PORT_PP: u32 = 1 << 9;
const PORT_SPEED_SHIFT: u32 = 10;
const PORT_LWS: u32 = 1 << 16;
const PORT_CSC: u32 = 1 << 17;
const PORT_PEC: u32 = 1 << 18;
const PORT_WRC: u32 = 1 << 19;
const PORT_OCC: u32 = 1 << 20;
const PORT_PRC: u32 = 1 << 21;
const PORT_PLC: u32 = 1 << 22;
const PORT_CEC: u32 = 1 << 23;
const PORT_WAKE_MASK: u32 = 0x7 << 25;
const PORT_WPR: u32 = 1 << 31;
const PORT_CHANGE_BITS: u32 =
    PORT_CSC | PORT_PEC | PORT_WRC | PORT_OCC | PORT_PRC | PORT_PLC | PORT_CEC;
const PLS_U0: u32 = 0;
const PLS_U3: u32 = 3;
const PLS_RX_DETECT: u32 = 5;
const PLS_POLLING: u32 = 7;
const PLS_RESUME: u32 = 15;

// TRB types.
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_ISOCH: u32 = 5;
const TRB_LINK: u32 = 6;
const TRB_EVENT_DATA: u32 = 7;
const CMD_ENABLE_SLOT: u32 = 9;
const CMD_DISABLE_SLOT: u32 = 10;
const CMD_ADDRESS_DEVICE: u32 = 11;
const CMD_CONFIGURE_EP: u32 = 12;
const CMD_EVALUATE_CTX: u32 = 13;
const CMD_RESET_EP: u32 = 14;
const CMD_STOP_EP: u32 = 15;
const CMD_SET_TR_DEQUEUE: u32 = 16;
const CMD_RESET_DEVICE: u32 = 17;
const CMD_NOOP: u32 = 23;
const EV_TRANSFER: u32 = 32;
const EV_COMMAND_COMPLETE: u32 = 33;
const EV_PORT_STATUS: u32 = 34;

// TRB control bits.
const TRB_CYCLE: u32 = 1 << 0;
const TRB_TOGGLE: u32 = 1 << 1; // link TRBs
const TRB_ISP: u32 = 1 << 2;
const TRB_CHAIN: u32 = 1 << 4;
const TRB_IOC: u32 = 1 << 5;
const TRB_IDT: u32 = 1 << 6;
#[cfg(test)]
const TRB_DIR_IN: u32 = 1 << 16;
const TRB_ED: u32 = 1 << 2; // in events

// Completion codes.
const CC_SUCCESS: u32 = 1;
const CC_TRB_ERROR: u32 = 5;
const CC_STALL: u32 = 6;
const CC_NO_SLOTS: u32 = 9;
const CC_SLOT_NOT_ENABLED: u32 = 11;
const CC_EP_NOT_ENABLED: u32 = 12;
const CC_SHORT_PACKET: u32 = 13;
const CC_PARAMETER: u32 = 17;
const CC_CONTEXT_STATE: u32 = 19;

// Endpoint states.
const EP_DISABLED: u32 = 0;
const EP_RUNNING: u32 = 1;
const EP_HALTED: u32 = 2;
const EP_STOPPED: u32 = 3;

// Slot states.
const SLOT_DEFAULT: u32 = 1;
const SLOT_ADDRESSED: u32 = 2;
const SLOT_CONFIGURED: u32 = 3;

/// The most TRBs we look at for one transfer descriptor.
const MAX_TD_TRBS: usize = 512;

#[derive(Clone, Copy, Debug, Default)]
struct Trb {
    param: u64,
    status: u32,
    control: u32,
}

impl Trb {
    fn kind(&self) -> u32 {
        (self.control >> 10) & 0x3F
    }

    fn cycle(&self) -> bool {
        self.control & TRB_CYCLE != 0
    }

    fn bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&self.param.to_le_bytes());
        b[8..12].copy_from_slice(&self.status.to_le_bytes());
        b[12..].copy_from_slice(&self.control.to_le_bytes());
        b
    }

    fn read(mem: &GuestMemory, addr: u64) -> Option<Self> {
        let mut b = [0u8; 16];
        mem.read(addr, &mut b).ok()?;
        Some(Self {
            param: u64::from_le_bytes(b[..8].try_into().expect("8")),
            status: u32::from_le_bytes(b[8..12].try_into().expect("4")),
            control: u32::from_le_bytes(b[12..].try_into().expect("4")),
        })
    }

    /// Transfer length of a Normal/Data/Isoch TRB.
    fn length(&self) -> usize {
        (self.status & 0x1_FFFF) as usize
    }
}

/// A ring the controller consumes (command or transfer ring).
#[derive(Clone, Copy, Debug, Default)]
struct Ring {
    dequeue: u64,
    cycle: bool,
}

impl Ring {
    /// The next transfer descriptor (TRBs up to one without the chain
    /// bit), with their addresses, and the ring position after it; `None`
    /// if the guest hasn't finished writing it.
    fn peek_td(&self, mem: &GuestMemory) -> Option<(Vec<(u64, Trb)>, Ring)> {
        let mut pos = *self;
        let mut trbs = Vec::new();
        for _ in 0..MAX_TD_TRBS * 2 {
            let trb = Trb::read(mem, pos.dequeue)?;
            if trb.cycle() != pos.cycle {
                return None;
            }
            if trb.kind() == TRB_LINK {
                if trb.control & TRB_TOGGLE != 0 {
                    pos.cycle = !pos.cycle;
                }
                pos.dequeue = trb.param & !0xF;
                continue;
            }
            trbs.push((pos.dequeue, trb));
            pos.dequeue += 16;
            if trb.control & TRB_CHAIN == 0 || trbs.len() >= MAX_TD_TRBS {
                return Some((trbs, pos));
            }
        }
        None
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Endpoint {
    state: u32,
    ring: Ring,
    /// The last transfer was NAKed: retry it on a kick.
    waiting: bool,
}

struct Slot {
    port: usize,
    endpoints: [Endpoint; 32],
}

struct Port {
    device: Option<Box<dyn UsbDevice>>,
    portsc: u32,
}

struct Interrupter {
    iman: u32,
    imod: u32,
    erstsz: u32,
    erstba: u64,
    erdp: u64,
    /// Event Handler Busy: set with an interrupt, cleared when the driver
    /// writes ERDP; no new interrupt while set.
    ehb: bool,
    /// Event ring segments (base, TRB count).
    segments: Vec<(u64, u32)>,
    segment: usize,
    index: u32,
    cycle: bool,
    /// Events waiting for room in the ring.
    backlog: Vec<Trb>,
}

impl Default for Interrupter {
    fn default() -> Self {
        Self {
            iman: 0,
            imod: 4000,
            erstsz: 0,
            erstba: 0,
            erdp: 0,
            ehb: false,
            segments: Vec::new(),
            segment: 0,
            index: 0,
            cycle: true,
            backlog: Vec::new(),
        }
    }
}

struct State {
    mem: Arc<GuestMemory>,
    irq: Arc<dyn IrqLine>,
    intx: Option<u32>,
    intx_disabled: bool,
    msi: Option<(u64, u32)>,
    asserted: bool,
    start: Instant,
    usbcmd: u32,
    usbsts: u32,
    dnctrl: u32,
    crcr: Ring,
    command_running: bool,
    dcbaap: u64,
    config: u32,
    ports: Vec<Port>,
    slots: Vec<Option<Slot>>,
    intr: Interrupter,
}

pub struct Xhci {
    config: ConfigSpace,
    msi_cap: usize,
    state: Arc<Mutex<State>>,
    kicks: Sender<usize>,
}

impl Xhci {
    pub fn new(
        mem: Arc<GuestMemory>,
        irq: Arc<dyn IrqLine>,
        bar_addr: u64,
        intx: Option<u32>,
    ) -> Self {
        // Red Hat's ID for the emulated xHCI that QEMU also uses; OSes bind
        // their generic xHCI driver by class code anyway.
        let mut config = ConfigSpace::new(0x1B36, 0x000D, 0x0C_03_30, 0x01);
        config.set_subsystem(0x1AF4, 0x1100);
        if let Some(i) = intx {
            config.set_interrupt(i as u8);
        }
        config.add_bar(0, BarKind::Memory32, BAR_SIZE, bar_addr);
        config.set_bytes(0x60, &[0x30, 0x20]); // SBRN (USB 3.0), FLADJ
        let msi_cap = config.add_capability(0x05, &[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        config.set_writable(msi_cap + 2, 0x01);
        for i in 4..14 {
            config.set_writable(msi_cap + i, 0xFF);
        }
        config.set_writable(msi_cap + 4, 0xFC);
        let state = Arc::new(Mutex::new(State {
            mem,
            irq,
            intx,
            intx_disabled: false,
            msi: None,
            asserted: false,
            start: Instant::now(),
            usbcmd: 0,
            usbsts: STS_HALTED,
            dnctrl: 0,
            crcr: Ring::default(),
            command_running: false,
            dcbaap: 0,
            config: 0,
            ports: (0..PORTS)
                .map(|_| Port {
                    device: None,
                    portsc: PORT_PP | (PLS_RX_DETECT << PORT_PLS_SHIFT),
                })
                .collect(),
            slots: (0..=MAX_SLOTS).map(|_| None).collect(),
            intr: Interrupter::default(),
        }));
        // Kicks come from device threads, maybe while this controller's
        // lock is held further up; a worker takes them so nobody waits on
        // a lock they hold.
        let (kicks, rx) = mpsc::channel::<usize>();
        let weak: Weak<Mutex<State>> = Arc::downgrade(&state);
        std::thread::Builder::new()
            .name("xhci".into())
            .spawn(move || {
                while let Ok(port) = rx.recv() {
                    let Some(s) = weak.upgrade() else { break };
                    s.lock().expect("xhci lock").retry_port(port);
                }
            })
            .expect("xhci thread");
        Self {
            config,
            msi_cap,
            state,
            kicks,
        }
    }

    /// Plugs `device` into the first free port of its kind; returns the
    /// port number (1-based), or `None` if all are taken.
    pub fn attach(&mut self, mut device: Box<dyn UsbDevice>) -> Option<usize> {
        let mut s = self.state.lock().expect("xhci lock");
        let range = if device.speed() == Speed::Super {
            0..USB3_PORTS
        } else {
            USB3_PORTS..PORTS
        };
        let index = range.into_iter().find(|&i| s.ports[i].device.is_none())?;
        let kicks = self.kicks.clone();
        let kick: Kick = Arc::new(move || {
            let _ = kicks.send(index);
        });
        device.set_kick(kick);
        s.ports[index].device = Some(device);
        s.connect(index);
        Some(index + 1)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("xhci lock")
    }
}

impl State {
    fn read_u32(&self, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        let _ = self.mem.read(addr, &mut b);
        u32::from_le_bytes(b)
    }

    fn write_u32(&self, addr: u64, v: u32) {
        let _ = self.mem.write(addr, &v.to_le_bytes());
    }

    fn read_u64(&self, addr: u64) -> u64 {
        let mut b = [0u8; 8];
        let _ = self.mem.read(addr, &mut b);
        u64::from_le_bytes(b)
    }

    fn running(&self) -> bool {
        self.usbcmd & CMD_RUN != 0
    }

    // ---- ports ----

    fn usb3(index: usize) -> bool {
        index < USB3_PORTS
    }

    /// Port `index` sees its device (after attach or a controller reset).
    fn connect(&mut self, index: usize) {
        let Some(dev) = &self.ports[index].device else {
            return;
        };
        let speed = dev.speed() as u32;
        let mut sc = PORT_PP | PORT_CCS | PORT_CSC | (speed << PORT_SPEED_SHIFT);
        sc |= if Self::usb3(index) {
            // USB 3 links train by themselves and come up enabled.
            PORT_PED | (PLS_U0 << PORT_PLS_SHIFT)
        } else {
            PLS_POLLING << PORT_PLS_SHIFT
        };
        self.ports[index].portsc = sc;
        self.port_changed(index);
    }

    fn port_changed(&mut self, index: usize) {
        self.usbsts |= STS_PCD;
        if self.running() {
            self.event(Trb {
                param: ((index as u64) + 1) << 24,
                status: CC_SUCCESS << 24,
                control: EV_PORT_STATUS << 10,
            });
        }
    }

    fn reset_port(&mut self, index: usize, warm: bool) {
        let port = &mut self.ports[index];
        let Some(dev) = port.device.as_mut() else {
            return;
        };
        dev.reset();
        port.portsc &= !(PORT_PR | PORT_WPR | PORT_PLS_MASK);
        port.portsc |= PORT_PED | PORT_PRC | (PLS_U0 << PORT_PLS_SHIFT);
        if warm {
            port.portsc |= PORT_WRC;
        }
        self.port_changed(index);
    }

    fn write_portsc(&mut self, index: usize, v: u32) {
        let old = self.ports[index].portsc;
        let mut sc = old & !(v & PORT_CHANGE_BITS); // write 1 to clear
        if v & PORT_PED != 0 {
            sc &= !PORT_PED; // write 1 to disable
        }
        sc = (sc & !PORT_WAKE_MASK) | (v & PORT_WAKE_MASK);
        self.ports[index].portsc = sc;
        if sc & PORT_CCS == 0 {
            return;
        }
        if v & (PORT_PR | PORT_WPR) != 0 {
            self.reset_port(index, v & PORT_WPR != 0);
            return;
        }
        if v & PORT_LWS != 0 {
            let pls = (v & PORT_PLS_MASK) >> PORT_PLS_SHIFT;
            let new = match pls {
                PLS_U0 | PLS_RESUME => PLS_U0,
                PLS_U3 => PLS_U3,
                other => other,
            };
            let was = (sc & PORT_PLS_MASK) >> PORT_PLS_SHIFT;
            let port = &mut self.ports[index];
            port.portsc = (port.portsc & !PORT_PLS_MASK) | (new << PORT_PLS_SHIFT);
            if was == PLS_U3 && new == PLS_U0 {
                port.portsc |= PORT_PLC;
                self.port_changed(index);
            }
        }
    }

    // ---- events and interrupts ----

    fn ring_full(&self) -> bool {
        let i = &self.intr;
        if i.segments.is_empty() {
            return true;
        }
        // The slot after the one we'd write must not be the guest's
        // dequeue pointer.
        let (mut seg, mut idx) = (i.segment, i.index + 1);
        if idx >= i.segments[seg].1 {
            seg = (seg + 1) % i.segments.len();
            idx = 0;
        }
        let next = i.segments[seg].0 + u64::from(idx) * 16;
        next == i.erdp & !0xF
    }

    fn event(&mut self, mut trb: Trb) {
        if self.ring_full() {
            if self.intr.backlog.len() < 4096 {
                self.intr.backlog.push(trb);
            }
            return;
        }
        let i = &mut self.intr;
        let (base, size) = i.segments[i.segment];
        trb.control = (trb.control & !TRB_CYCLE) | u32::from(i.cycle);
        let addr = base + u64::from(i.index) * 16;
        let _ = self.mem.write(addr, &trb.bytes());
        i.index += 1;
        if i.index >= size {
            i.index = 0;
            i.segment += 1;
            if i.segment >= i.segments.len() {
                i.segment = 0;
                i.cycle = !i.cycle;
            }
        }
        self.interrupt();
    }

    /// Asserts the interrupter unless the driver is still busy with the
    /// last interrupt.
    fn interrupt(&mut self) {
        if self.intr.ehb {
            return;
        }
        self.intr.ehb = true;
        self.usbsts |= STS_EINT;
        self.intr.iman |= 1;
        self.update_irq(true);
    }

    fn flush_backlog(&mut self) {
        let backlog = std::mem::take(&mut self.intr.backlog);
        for t in backlog {
            self.event(t);
        }
    }

    /// `edge`: an interrupt became pending (MSI fires on these).
    fn update_irq(&mut self, edge: bool) {
        let want = self.intr.iman & 3 == 3 && self.usbcmd & CMD_INTE != 0;
        if let Some((addr, data)) = self.msi {
            if want && edge {
                self.irq.signal_msi(addr, data);
                // With MSI, IP clears itself once the message is sent.
                self.intr.iman &= !1;
            }
        } else if let Some(line) = self.intx {
            let level = want && !self.intx_disabled;
            if level != self.asserted {
                self.irq.set_level(line, level);
                self.asserted = level;
            }
        }
    }

    fn read_segments(&mut self) {
        let n = self.intr.erstsz.clamp(1, 16);
        self.intr.segments = (0..n)
            .map(|k| {
                let e = self.intr.erstba + u64::from(k) * 16;
                (self.read_u64(e) & !0x3F, self.read_u32(e + 8) & 0xFFFF)
            })
            .filter(|&(_, size)| size > 0)
            .collect();
        self.intr.segment = 0;
        self.intr.index = 0;
        self.intr.cycle = true;
    }

    // ---- controller ----

    fn reset(&mut self) {
        for slot in self.slots.iter_mut() {
            *slot = None;
        }
        self.usbcmd = 0;
        self.usbsts = STS_HALTED;
        self.dnctrl = 0;
        self.crcr = Ring::default();
        self.command_running = false;
        self.dcbaap = 0;
        self.config = 0;
        self.intr = Interrupter::default();
        self.update_irq(false);
        for i in 0..PORTS {
            self.ports[i].portsc = PORT_PP | (PLS_RX_DETECT << PORT_PLS_SHIFT);
            if let Some(d) = self.ports[i].device.as_mut() {
                d.reset();
            }
            self.connect(i);
        }
    }

    fn write_usbcmd(&mut self, v: u32) {
        if v & CMD_RESET != 0 {
            self.reset();
            return;
        }
        self.usbcmd = v & 0x3F0D;
        if self.running() {
            self.usbsts &= !STS_HALTED;
        } else {
            self.usbsts |= STS_HALTED;
            self.command_running = false;
        }
        self.update_irq(false);
    }

    // ---- contexts ----

    fn device_context(&self, slot: usize) -> u64 {
        self.read_u64(self.dcbaap + slot as u64 * 8) & !0x3F
    }

    /// Writes the state of endpoint `dci` into the output device context.
    fn write_ep_context(&self, slot: usize, dci: usize) {
        let Some(s) = &self.slots[slot] else { return };
        let ep = s.endpoints[dci];
        let ctx = self.device_context(slot) + dci as u64 * 32;
        let dw0 = self.read_u32(ctx);
        self.write_u32(ctx, (dw0 & !7) | ep.state);
        let deq = ep.ring.dequeue | u64::from(ep.ring.cycle);
        self.write_u32(ctx + 8, deq as u32);
        self.write_u32(ctx + 12, (deq >> 32) as u32);
    }

    fn set_slot_state(&self, slot: usize, state: u32, address: u32) {
        let ctx = self.device_context(slot);
        self.write_u32(ctx + 12, (state << 27) | (address & 0xFF));
    }

    // ---- commands ----

    fn run_commands(&mut self) {
        if !self.running() {
            return;
        }
        self.command_running = true;
        for _ in 0..256 {
            let Some((trbs, next)) = self.crcr.peek_td(&self.mem) else {
                break;
            };
            self.crcr = next;
            for (addr, trb) in trbs {
                let (cc, slot) = self.command(&trb);
                self.event(Trb {
                    param: addr,
                    status: cc << 24,
                    control: (EV_COMMAND_COMPLETE << 10) | ((slot as u32) << 24),
                });
            }
        }
    }

    fn command(&mut self, trb: &Trb) -> (u32, usize) {
        let slot = (trb.control >> 24) as usize;
        let dci = ((trb.control >> 16) & 0x1F) as usize;
        let valid = (1..=MAX_SLOTS).contains(&slot) && self.slots[slot].is_some();
        let needs_slot = matches!(
            trb.kind(),
            CMD_DISABLE_SLOT
                | CMD_ADDRESS_DEVICE
                | CMD_CONFIGURE_EP
                | CMD_EVALUATE_CTX
                | CMD_RESET_EP
                | CMD_STOP_EP
                | CMD_SET_TR_DEQUEUE
                | CMD_RESET_DEVICE
        );
        if needs_slot && !valid {
            return (CC_SLOT_NOT_ENABLED, slot);
        }
        let cc = match trb.kind() {
            CMD_ENABLE_SLOT => {
                let max = (self.config & 0xFF).clamp(1, MAX_SLOTS as u32) as usize;
                return match (1..=max).find(|&i| self.slots[i].is_none()) {
                    Some(i) => {
                        self.slots[i] = Some(Slot {
                            port: 0,
                            endpoints: [Endpoint::default(); 32],
                        });
                        (CC_SUCCESS, i)
                    }
                    None => (CC_NO_SLOTS, 0),
                };
            }
            CMD_DISABLE_SLOT => {
                self.slots[slot] = None;
                CC_SUCCESS
            }
            CMD_ADDRESS_DEVICE => {
                self.address_device(slot, trb.param & !0xF, trb.control & (1 << 9) != 0)
            }
            CMD_CONFIGURE_EP => {
                self.configure_endpoints(slot, trb.param & !0xF, trb.control & (1 << 9) != 0)
            }
            CMD_EVALUATE_CTX => self.evaluate_context(slot, trb.param & !0xF),
            CMD_RESET_EP => self.endpoint_command(slot, dci, |ep| {
                if ep.state != EP_HALTED {
                    return Err(CC_CONTEXT_STATE);
                }
                ep.state = EP_STOPPED;
                Ok(())
            }),
            CMD_STOP_EP => self.endpoint_command(slot, dci, |ep| {
                ep.state = EP_STOPPED;
                ep.waiting = false;
                Ok(())
            }),
            CMD_SET_TR_DEQUEUE => {
                let p = trb.param;
                self.endpoint_command(slot, dci, |ep| {
                    if ep.state == EP_RUNNING {
                        return Err(CC_CONTEXT_STATE);
                    }
                    ep.ring = Ring {
                        dequeue: p & !0xF,
                        cycle: p & 1 != 0,
                    };
                    ep.state = EP_STOPPED;
                    ep.waiting = false;
                    Ok(())
                })
            }
            CMD_RESET_DEVICE => {
                let s = self.slots[slot].as_mut().expect("checked");
                for ep in s.endpoints.iter_mut().skip(2) {
                    *ep = Endpoint::default();
                }
                for dci in 2..32 {
                    self.write_ep_context(slot, dci);
                }
                self.set_slot_state(slot, SLOT_DEFAULT, 0);
                CC_SUCCESS
            }
            CMD_NOOP => CC_SUCCESS,
            _ => CC_TRB_ERROR,
        };
        (cc, slot)
    }

    fn endpoint_command(
        &mut self,
        slot: usize,
        dci: usize,
        f: impl FnOnce(&mut Endpoint) -> Result<(), u32>,
    ) -> u32 {
        if !(1..32).contains(&dci) {
            return CC_TRB_ERROR;
        }
        let s = self.slots[slot].as_mut().expect("checked");
        let ep = &mut s.endpoints[dci];
        if ep.state == EP_DISABLED {
            return CC_EP_NOT_ENABLED;
        }
        if let Err(cc) = f(ep) {
            return cc;
        }
        self.write_ep_context(slot, dci);
        CC_SUCCESS
    }

    fn address_device(&mut self, slot: usize, input: u64, block_set_address: bool) -> u32 {
        let slot_ctx = input + 32;
        let port = ((self.read_u32(slot_ctx + 4) >> 16) & 0xFF) as usize;
        if !(1..=PORTS).contains(&port) || self.ports[port - 1].device.is_none() {
            return CC_TRB_ERROR;
        }
        let out = self.device_context(slot);
        if out == 0 {
            return CC_PARAMETER;
        }
        // Copy the slot and EP0 contexts to the output context.
        let mut buf = [0u8; 64];
        let _ = self.mem.read(slot_ctx, &mut buf);
        let _ = self.mem.write(out, &buf);
        let ep0_deq = self.read_u64(input + 64 + 8);
        let s = self.slots[slot].as_mut().expect("checked");
        s.port = port;
        s.endpoints[1] = Endpoint {
            state: EP_RUNNING,
            ring: Ring {
                dequeue: ep0_deq & !0xF,
                cycle: ep0_deq & 1 != 0,
            },
            waiting: false,
        };
        self.write_ep_context(slot, 1);
        if block_set_address {
            self.set_slot_state(slot, SLOT_DEFAULT, 0);
        } else {
            self.set_slot_state(slot, SLOT_ADDRESSED, slot as u32);
        }
        CC_SUCCESS
    }

    fn configure_endpoints(&mut self, slot: usize, input: u64, deconfigure: bool) -> u32 {
        let out = self.device_context(slot);
        let (drop, add) = if deconfigure {
            (!3u32, 0)
        } else {
            (self.read_u32(input), self.read_u32(input + 4))
        };
        for dci in 2..32 {
            let s = self.slots[slot].as_mut().expect("checked");
            if drop & (1 << dci) != 0 {
                s.endpoints[dci] = Endpoint::default();
                let ctx = out + dci as u64 * 32;
                let dw0 = self.read_u32(ctx);
                self.write_u32(ctx, dw0 & !7);
            }
            if add & (1 << dci) != 0 {
                let src = input + 32 + dci as u64 * 32;
                let mut buf = [0u8; 32];
                let _ = self.mem.read(src, &mut buf);
                let _ = self.mem.write(out + dci as u64 * 32, &buf);
                let deq = u64::from_le_bytes(buf[8..16].try_into().expect("8"));
                let s = self.slots[slot].as_mut().expect("checked");
                s.endpoints[dci] = Endpoint {
                    state: EP_RUNNING,
                    ring: Ring {
                        dequeue: deq & !0xF,
                        cycle: deq & 1 != 0,
                    },
                    waiting: false,
                };
                self.write_ep_context(slot, dci);
            }
        }
        if add & 1 != 0 {
            // Slot context (context entries etc.), keeping our state words.
            let mut buf = [0u8; 12];
            let _ = self.mem.read(input + 32, &mut buf);
            let _ = self.mem.write(out, &buf);
        }
        let any = self.slots[slot].as_ref().expect("checked").endpoints[2..]
            .iter()
            .any(|e| e.state != EP_DISABLED);
        let state = if any { SLOT_CONFIGURED } else { SLOT_ADDRESSED };
        self.set_slot_state(slot, state, slot as u32);
        CC_SUCCESS
    }

    fn evaluate_context(&mut self, slot: usize, input: u64) -> u32 {
        let out = self.device_context(slot);
        let add = self.read_u32(input + 4);
        if add & 1 != 0 {
            // Max exit latency and interrupter target.
            let in1 = self.read_u32(input + 32 + 4);
            let o1 = self.read_u32(out + 4);
            self.write_u32(out + 4, (o1 & !0xFFFF) | (in1 & 0xFFFF));
            let in2 = self.read_u32(input + 32 + 8);
            let o2 = self.read_u32(out + 8);
            self.write_u32(out + 8, (o2 & 0x003F_FFFF) | (in2 & !0x003F_FFFF));
        }
        if add & 2 != 0 {
            // EP0 max packet size.
            let in1 = self.read_u32(input + 64 + 4);
            let o1 = self.read_u32(out + 32 + 4);
            self.write_u32(out + 32 + 4, (o1 & 0xFFFF) | (in1 & 0xFFFF_0000));
        }
        CC_SUCCESS
    }

    // ---- transfers ----

    fn doorbell(&mut self, slot: usize, target: u32) {
        let dci = (target & 0xFF) as usize;
        if !self.running() || !(1..32).contains(&dci) {
            return;
        }
        let Some(s) = self.slots.get_mut(slot).and_then(|s| s.as_mut()) else {
            return;
        };
        let ep = &mut s.endpoints[dci];
        match ep.state {
            EP_STOPPED => ep.state = EP_RUNNING,
            EP_RUNNING => {}
            _ => return,
        }
        self.run_endpoint(slot, dci);
    }

    fn retry_port(&mut self, index: usize) {
        if !self.running() {
            return;
        }
        for slot in 1..=MAX_SLOTS {
            let Some(s) = &self.slots[slot] else { continue };
            if s.port != index + 1 {
                continue;
            }
            for dci in 1..32 {
                let ep = self.slots[slot].as_ref().expect("present").endpoints[dci];
                if ep.waiting && ep.state == EP_RUNNING {
                    self.run_endpoint(slot, dci);
                }
            }
        }
    }

    /// Runs transfer descriptors on an endpoint until the ring is empty,
    /// the device NAKs, or the endpoint halts.
    fn run_endpoint(&mut self, slot: usize, dci: usize) {
        for _ in 0..1024 {
            let s = self.slots[slot].as_ref().expect("present");
            let ep = s.endpoints[dci];
            if ep.state != EP_RUNNING {
                return;
            }
            let port = s.port;
            let Some((first, after_first)) = ep.ring.peek_td(&self.mem) else {
                return;
            };
            // A control transfer is up to three TDs (setup, data, status):
            // take them together.
            let (tds, next) = if first[0].1.kind() == TRB_SETUP {
                let mut tds = vec![first];
                let mut pos = after_first;
                loop {
                    let Some((td, after)) = pos.peek_td(&self.mem) else {
                        return;
                    };
                    let kind = td[0].1.kind();
                    tds.push(td);
                    pos = after;
                    if kind == TRB_STATUS || kind == TRB_SETUP || tds.len() >= 3 {
                        break;
                    }
                }
                (tds, pos)
            } else {
                (vec![first], after_first)
            };
            let Some(dev) = port
                .checked_sub(1)
                .and_then(|p| self.ports[p].device.as_mut())
            else {
                return;
            };
            let outcome = if tds[0][0].1.kind() == TRB_SETUP {
                Self::control_transfer(&self.mem, dev.as_mut(), &tds)
            } else {
                Self::data_transfer(&self.mem, dev.as_mut(), dci, &tds[0])
            };
            let ep = &mut self.slots[slot].as_mut().expect("present").endpoints[dci];
            match outcome {
                Outcome::Nak => {
                    ep.waiting = true;
                    return;
                }
                Outcome::Done(events, halt) => {
                    ep.waiting = false;
                    ep.ring = next;
                    if halt {
                        ep.state = EP_HALTED;
                    }
                    for (ptr, cc, residual, ed) in events {
                        self.event(Trb {
                            param: ptr,
                            status: (cc << 24) | (residual & 0xFF_FFFF),
                            control: (EV_TRANSFER << 10)
                                | ((dci as u32) << 16)
                                | ((slot as u32) << 24)
                                | if ed { TRB_ED } else { 0 },
                        });
                    }
                    if halt {
                        self.write_ep_context(slot, dci);
                        return;
                    }
                }
            }
        }
    }

    fn gather(mem: &GuestMemory, trbs: &[&(u64, Trb)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (_, t) in trbs {
            if !matches!(t.kind(), TRB_NORMAL | TRB_DATA | TRB_ISOCH) {
                continue;
            }
            let len = t.length();
            if t.control & TRB_IDT != 0 {
                out.extend_from_slice(&t.param.to_le_bytes()[..len.min(8)]);
            } else {
                let start = out.len();
                out.resize(start + len, 0);
                let _ = mem.read(t.param, &mut out[start..]);
            }
        }
        out
    }

    fn scatter(mem: &GuestMemory, trbs: &[&(u64, Trb)], mut data: &[u8]) {
        for (_, t) in trbs {
            if !matches!(t.kind(), TRB_NORMAL | TRB_DATA | TRB_ISOCH) || data.is_empty() {
                continue;
            }
            let n = t.length().min(data.len());
            let _ = mem.write(t.param, &data[..n]);
            data = &data[n..];
        }
    }

    /// The transfer events for a TD that moved `actual` bytes with result
    /// `cc` (what QEMU's xHCI does, which every driver accepts).
    fn report(trbs: &[&(u64, Trb)], actual: usize, cc: u32, events: &mut Vec<Event>) {
        let mut left = actual;
        let mut short = false;
        let mut reported = false;
        let mut edtla = 0u32;
        for (addr, t) in trbs {
            let mut chunk = 0usize;
            let mut len = 0usize;
            match t.kind() {
                TRB_NORMAL | TRB_DATA | TRB_ISOCH => {
                    len = t.length();
                    chunk = len;
                    if chunk > left {
                        chunk = left;
                        if cc == CC_SUCCESS {
                            short = true;
                        }
                    }
                    left -= chunk;
                    edtla = edtla.wrapping_add(chunk as u32);
                }
                TRB_STATUS => {
                    reported = false;
                    short = false;
                }
                _ => {}
            }
            let ioc = t.control & TRB_IOC != 0;
            if !reported
                && (ioc || (short && t.control & TRB_ISP != 0) || (cc != CC_SUCCESS && left == 0))
            {
                let code = if cc != CC_SUCCESS {
                    cc
                } else if short {
                    CC_SHORT_PACKET
                } else {
                    CC_SUCCESS
                };
                if t.kind() == TRB_EVENT_DATA {
                    events.push((t.param, code, edtla & 0xFF_FFFF, true));
                    edtla = 0;
                } else {
                    events.push((*addr, code, (len - chunk) as u32, false));
                }
                // After a short packet the rest of the data stays quiet; an
                // event for a TRB with IOC (a setup stage, say: edk2 asks
                // for one) doesn't hide the data stage's own event.
                reported = short;
                if cc != CC_SUCCESS {
                    return;
                }
            }
        }
    }

    fn data_transfer(
        mem: &GuestMemory,
        dev: &mut dyn UsbDevice,
        dci: usize,
        td: &[(u64, Trb)],
    ) -> Outcome {
        let ep = (dci / 2) as u8;
        let dir_in = dci % 2 == 1;
        let trbs: Vec<&(u64, Trb)> = td.iter().collect();
        if trbs.iter().any(|(_, t)| t.kind() == TRB_ISOCH) {
            // Isochronous transfers aren't supported yet.
            let mut events = Vec::new();
            Self::report(&trbs, 0, CC_TRB_ERROR, &mut events);
            return Outcome::Done(events, false);
        }
        if !trbs.iter().any(|(_, t)| t.kind() == TRB_NORMAL) {
            // Only No-op / Event Data TRBs: nothing for the device.
            let mut events = Vec::new();
            Self::report(&trbs, 0, CC_SUCCESS, &mut events);
            return Outcome::Done(events, false);
        }
        let total: usize = trbs
            .iter()
            .filter(|(_, t)| matches!(t.kind(), TRB_NORMAL))
            .map(|(_, t)| t.length())
            .sum();
        let mut events = Vec::new();
        let result = if dir_in {
            let mut buf = vec![0u8; total];
            let r = dev.data_in(ep, &mut buf);
            if let Transfer::Done(n) = r {
                Self::scatter(mem, &trbs, &buf[..n.min(total)]);
            }
            r
        } else {
            let data = Self::gather(mem, &trbs);
            dev.data_out(ep, &data)
        };
        match result {
            Transfer::Nak => Outcome::Nak,
            Transfer::Done(n) => {
                Self::report(&trbs, n.min(total), CC_SUCCESS, &mut events);
                Outcome::Done(events, false)
            }
            Transfer::Stall => {
                Self::report(&trbs, 0, CC_STALL, &mut events);
                Outcome::Done(events, true)
            }
        }
    }

    fn control_transfer(
        mem: &GuestMemory,
        dev: &mut dyn UsbDevice,
        tds: &[Vec<(u64, Trb)>],
    ) -> Outcome {
        let all: Vec<&(u64, Trb)> = tds.iter().flatten().collect();
        let setup_trb = &all[0].1;
        let setup = Setup::from_bytes(setup_trb.param.to_le_bytes());
        let data_trbs: Vec<&(u64, Trb)> = all
            .iter()
            .copied()
            .skip(1)
            .take_while(|(_, t)| t.kind() != TRB_STATUS)
            .collect();
        let capacity: usize = data_trbs
            .iter()
            .filter(|(_, t)| matches!(t.kind(), TRB_NORMAL | TRB_DATA))
            .map(|(_, t)| t.length())
            .sum();
        let mut data = if setup.is_in() {
            Vec::new()
        } else {
            Self::gather(mem, &data_trbs)
        };
        let mut events = Vec::new();
        match dev.control(&setup, &mut data) {
            Ok(()) => {
                let actual = if setup.is_in() {
                    let n = data.len().min(capacity);
                    Self::scatter(mem, &data_trbs, &data[..n]);
                    n
                } else {
                    capacity
                };
                Self::report(&all, actual, CC_SUCCESS, &mut events);
                // The setup TRB itself reports only if it asks to.
                Outcome::Done(events, false)
            }
            Err(()) => {
                // Stall on the setup stage's TD.
                let first: Vec<&(u64, Trb)> = vec![all[0]];
                events.push((first[0].0, CC_STALL, 0, false));
                Outcome::Done(events, true)
            }
        }
    }
}

/// (TRB pointer, completion code, residual or length, event data).
type Event = (u64, u32, u32, bool);

enum Outcome {
    Nak,
    Done(Vec<Event>, bool),
}

// ---- registers ----

impl State {
    fn read_reg(&mut self, offset: u64) -> u32 {
        match offset {
            0x00 => 0x0100_0000 | CAP_LENGTH as u32, // HCIVERSION 1.0, CAPLENGTH
            0x04 => ((PORTS as u32) << 24) | (1 << 8) | MAX_SLOTS as u32,
            0x08 => 0x4 << 4, // ERST max 2^4, no scratchpads
            0x0C => 0,
            0x10 => (((EXT_CAPS / 4) as u32) << 16) | 1, // xECP, 64-bit addresses
            0x14 => DOORBELLS as u32,
            0x18 => RUNTIME as u32,
            0x1C => 0,
            o if (OP..OP + 0x400).contains(&o) => match o - OP {
                0x00 => self.usbcmd,
                0x04 => self.usbsts,
                0x08 => 1, // 4 KiB pages
                0x14 => self.dnctrl,
                0x18 => u32::from(self.command_running) << 3,
                0x1C => 0,
                0x30 => self.dcbaap as u32,
                0x34 => (self.dcbaap >> 32) as u32,
                0x38 => self.config,
                _ => 0,
            },
            o if (PORT_REGS..PORT_REGS + 0x10 * PORTS as u64).contains(&o) => {
                let index = ((o - PORT_REGS) / 0x10) as usize;
                match (o - PORT_REGS) % 0x10 {
                    0 => self.ports[index].portsc,
                    _ => 0,
                }
            }
            o if (EXT_CAPS..EXT_CAPS + 0x20).contains(&o) => {
                let usb3 = USB3_PORTS as u32;
                let usb2 = (PORTS - USB3_PORTS) as u32;
                match o - EXT_CAPS {
                    // Supported Protocol: USB 3.0 on ports 1-4, next cap 0x10 on.
                    0x00 => 0x0300_0000 | (4 << 8) | 2,
                    0x04 => 0x2042_5355, // "USB "
                    0x08 => (usb3 << 8) | 1,
                    0x0C => 0,
                    // USB 2.0 on ports 5-8, last cap.
                    0x10 => 0x0200_0000 | 2,
                    0x14 => 0x2042_5355,
                    0x18 => (usb2 << 8) | (usb3 + 1),
                    _ => 0,
                }
            }
            o if (RUNTIME..RUNTIME + 0x40).contains(&o) => match o - RUNTIME {
                0x00 => ((self.start.elapsed().as_micros() / 125) & 0x3FFF) as u32,
                0x20 => self.intr.iman,
                0x24 => self.intr.imod,
                0x28 => self.intr.erstsz,
                0x30 => self.intr.erstba as u32,
                0x34 => (self.intr.erstba >> 32) as u32,
                0x38 => self.intr.erdp as u32 | (u32::from(self.intr.ehb) << 3),
                0x3C => (self.intr.erdp >> 32) as u32,
                _ => 0,
            },
            _ => 0,
        }
    }

    fn write_reg(&mut self, offset: u64, v: u32) {
        let lo = |old: u64| (old & !0xFFFF_FFFF) | u64::from(v);
        let hi = |old: u64| (old & 0xFFFF_FFFF) | (u64::from(v) << 32);
        match offset {
            o if (OP..OP + 0x400).contains(&o) => match o - OP {
                0x00 => self.write_usbcmd(v),
                0x04 => {
                    self.usbsts &= !(v & (STS_EINT | STS_PCD | (1 << 2) | (1 << 10)));
                    self.update_irq(false);
                }
                0x14 => self.dnctrl = v & 0xFFFF,
                0x18 => {
                    if v & (1 << 1 | 1 << 2) != 0 {
                        // Stop/abort: we finish commands at once, so just
                        // report the ring stopped.
                        if self.command_running {
                            self.command_running = false;
                            self.event(Trb {
                                param: self.crcr.dequeue,
                                status: 24 << 24, // command ring stopped
                                control: EV_COMMAND_COMPLETE << 10,
                            });
                        }
                    } else if !self.command_running {
                        self.crcr = Ring {
                            dequeue: (self.crcr.dequeue & !0xFFFF_FFFF) | u64::from(v & !0x3F),
                            cycle: v & 1 != 0,
                        };
                    }
                }
                0x1C => {
                    if !self.command_running {
                        self.crcr.dequeue = hi(self.crcr.dequeue);
                    }
                }
                0x30 => self.dcbaap = lo(self.dcbaap) & !0x3F,
                0x34 => self.dcbaap = hi(self.dcbaap),
                0x38 => self.config = v & 0x3FF,
                _ => {}
            },
            o if (PORT_REGS..PORT_REGS + 0x10 * PORTS as u64).contains(&o) => {
                let index = ((o - PORT_REGS) / 0x10) as usize;
                if (o - PORT_REGS) % 0x10 == 0 {
                    self.write_portsc(index, v);
                }
            }
            o if (RUNTIME..RUNTIME + 0x40).contains(&o) => match o - RUNTIME {
                0x20 => {
                    let old = self.intr.iman;
                    let ip = old & 1 & !(v & 1); // write 1 clears IP
                    self.intr.iman = ip | (v & 2);
                    // Turning interrupts on with one pending delivers it.
                    self.update_irq(ip != 0 && v & 2 != 0 && old & 2 == 0);
                }
                0x24 => self.intr.imod = v,
                0x28 => self.intr.erstsz = v & 0xFFFF,
                0x30 => {
                    self.intr.erstba = lo(self.intr.erstba) & !0x3F;
                    self.read_segments();
                }
                0x34 => {
                    self.intr.erstba = hi(self.intr.erstba);
                    self.read_segments();
                }
                0x38 => {
                    // EHB (bit 3) is write-1-to-clear; the rest is the
                    // dequeue pointer.
                    self.intr.erdp = lo(self.intr.erdp) & !0xF;
                    if v & 8 != 0 {
                        self.intr.ehb = false;
                    }
                    self.after_erdp();
                }
                0x3C => {
                    self.intr.erdp = hi(self.intr.erdp);
                    self.after_erdp();
                }
                _ => {}
            },
            o if (DOORBELLS..DOORBELLS + 4 * (MAX_SLOTS as u64 + 1)).contains(&o) => {
                let slot = ((o - DOORBELLS) / 4) as usize;
                if slot == 0 {
                    self.run_commands();
                } else {
                    self.doorbell(slot, v);
                }
            }
            _ => {}
        }
    }

    fn after_erdp(&mut self) {
        self.flush_backlog();
        // More events than the guest took: interrupt again.
        let i = &self.intr;
        if let Some(&(base, _)) = i.segments.get(i.segment) {
            let enq = base + u64::from(i.index) * 16;
            if enq != i.erdp & !0xF {
                self.interrupt();
            }
        }
    }
}

impl PciDevice for Xhci {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }

    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if bar != 0 {
            return;
        }
        let mut s = self.lock();
        let base = offset & !3;
        let mut v = u64::from(s.read_reg(base));
        if offset - base + data.len() as u64 > 4 {
            v |= u64::from(s.read_reg(base + 4)) << 32;
        }
        let bytes = v.to_le_bytes();
        let start = (offset - base) as usize;
        let n = data.len().min(8 - start);
        data[..n].copy_from_slice(&bytes[start..start + n]);
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) -> DeviceAction {
        if bar != 0 {
            return DeviceAction::Continue;
        }
        let mut s = self.lock();
        let base = offset & !3;
        let start = (offset - base) as usize;
        let mut chunk = [0u8; 8];
        // Merge partial writes with the current value.
        let cur = u64::from(s.read_reg(base)) | (u64::from(s.read_reg(base + 4)) << 32);
        chunk.copy_from_slice(&cur.to_le_bytes());
        let n = data.len().min(8 - start);
        chunk[start..start + n].copy_from_slice(&data[..n]);
        let v = u64::from_le_bytes(chunk);
        if start == 0 && data.len() == 8 {
            // A 64-bit write: low half first, as drivers expect.
            s.write_reg(base, v as u32);
            s.write_reg(base + 4, (v >> 32) as u32);
        } else if start + n <= 4 {
            // Write-1-to-clear registers: only the bytes written count.
            let mut only = [0u8; 4];
            only[start..start + n].copy_from_slice(&data[..n]);
            let written = u32::from_le_bytes(only);
            let mask = match n {
                1 => 0xFFu32 << (start * 8),
                2 => 0xFFFFu32 << (start * 8),
                _ => u32::MAX,
            };
            let merged = (v as u32 & !mask) | (written & mask);
            s.write_reg(base, if n == 4 { written } else { merged });
        } else {
            s.write_reg(base + 4, (v >> 32) as u32);
        }
        DeviceAction::Continue
    }

    fn config_written(&mut self, _offset: usize) {
        let c = &self.config;
        let m = self.msi_cap;
        let enabled = c.byte(m + 2) & 1 != 0;
        let addr = u64::from(c.read_dword(m + 4)) | (u64::from(c.read_dword(m + 8)) << 32);
        let data = u32::from(c.word(m + 12));
        let intx_disabled = c.intx_disabled();
        let mut s = self.lock();
        s.msi = enabled.then_some((addr, data));
        s.intx_disabled = intx_disabled;
        if s.msi.is_some() && s.asserted {
            if let Some(line) = s.intx {
                s.irq.set_level(line, false);
            }
            s.asserted = false;
        }
        s.update_irq(false);
    }
}

#[cfg(test)]
mod tests;
