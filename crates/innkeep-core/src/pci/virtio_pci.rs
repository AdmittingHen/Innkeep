// SPDX-License-Identifier: GPL-2.0-or-later
//! The virtio-pci transport, modern interface only (virtio 1.x, section 4.1),
//! with MSI-X interrupts and INTx as a fallback.
//!
//! BAR 0 (32 KiB) holds every register block:
//!
//! | Offset   | Block                                    |
//! |----------|------------------------------------------|
//! | `0x0000` | common configuration                     |
//! | `0x1000` | ISR status                               |
//! | `0x2000` | device-specific configuration            |
//! | `0x3000` | queue notifications (4 bytes per queue)  |
//! | `0x4000` | MSI-X table                              |
//! | `0x5000` | MSI-X pending-bit array                  |

use std::sync::Arc;

use super::config::{BarKind, ConfigSpace};
use super::PciDevice;
use crate::backend::IrqLine;
use crate::bus::DeviceAction;
use crate::memory::GuestMemory;
use crate::virtio::{Queue, VirtioDevice, F_VERSION_1};

const VENDOR_VIRTIO: u16 = 0x1AF4;
const DEVICE_ID_BASE: u16 = 0x1040;

const BAR_SIZE: u64 = 0x8000;
const COMMON: u64 = 0x0000;
const COMMON_LEN: u64 = 0x38;
const ISR: u64 = 0x1000;
const DEVICE_CFG: u64 = 0x2000;
const DEVICE_CFG_LEN: u64 = 0x1000;
const NOTIFY: u64 = 0x3000;
const NOTIFY_LEN: u64 = 0x1000;
const NOTIFY_MULTIPLIER: u32 = 4;
const MSIX_TABLE: u64 = 0x4000;
const MSIX_PBA: u64 = 0x5000;

const CAP_VENDOR: u8 = 0x09;
const CAP_MSIX: u8 = 0x11;
const CFG_COMMON: u8 = 1;
const CFG_NOTIFY: u8 = 2;
const CFG_ISR: u8 = 3;
const CFG_DEVICE: u8 = 4;

const NO_VECTOR: u16 = 0xFFFF;
const MSIX_ENABLE: u16 = 0x8000;
const MSIX_FUNCTION_MASK: u16 = 0x4000;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_DRIVER_OK: u8 = 4;
const ISR_QUEUE: u8 = 1;
const ISR_CONFIG: u8 = 2;

#[derive(Debug, Clone, Copy)]
struct MsixEntry {
    address: u64,
    data: u32,
    masked: bool,
    pending: bool,
}

impl Default for MsixEntry {
    fn default() -> Self {
        Self {
            address: 0,
            data: 0,
            masked: true,
            pending: false,
        }
    }
}

pub struct VirtioPci<D: VirtioDevice> {
    pub device: D,
    config: ConfigSpace,
    msix_cap: usize,
    mem: Arc<GuestMemory>,
    irq: Arc<dyn IrqLine>,
    intx: Option<u32>,
    intx_raised: bool,
    queues: Vec<Queue>,
    queue_vectors: Vec<u16>,
    config_vector: u16,
    msix: Vec<MsixEntry>,
    queue_sel: u16,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    status: u8,
    isr: u8,
    config_generation: u8,
}

fn vendor_cap(cfg_type: u8, offset: u64, length: u64, extra: Option<u32>) -> Vec<u8> {
    // After cap_vndr and cap_next: cap_len, cfg_type, bar, id, pad[2],
    // offset, length (and notify_off_multiplier for notify caps).
    let len = if extra.is_some() { 20u8 } else { 16u8 };
    let mut b = vec![len, cfg_type, 0, 0, 0, 0];
    b.extend_from_slice(&(offset as u32).to_le_bytes());
    b.extend_from_slice(&(length as u32).to_le_bytes());
    if let Some(e) = extra {
        b.extend_from_slice(&e.to_le_bytes());
    }
    b
}

impl<D: VirtioDevice> VirtioPci<D> {
    /// `bar_addr` is where BAR 0 starts; `intx` is the IOAPIC pin for INTA#.
    pub fn new(
        device: D,
        mem: Arc<GuestMemory>,
        irq: Arc<dyn IrqLine>,
        bar_addr: u64,
        intx: Option<u32>,
    ) -> Self {
        let kind = device.device_type();
        let class = match kind {
            crate::virtio::TYPE_NET => 0x02_00_00,   // Ethernet controller
            crate::virtio::TYPE_BLOCK => 0x01_00_00, // SCSI-class storage, as QEMU reports
            // Display controller: firmware puts its console on displays.
            crate::display::gpu::TYPE_GPU => 0x03_80_00,
            crate::virtio::console::TYPE_CONSOLE => 0x07_80_00, // communication controller
            _ => 0xFF_00_00,
        };
        let mut config = ConfigSpace::new(VENDOR_VIRTIO, DEVICE_ID_BASE + kind as u16, class, 1);
        config.set_subsystem(VENDOR_VIRTIO, 0x1100);
        if let Some(pin) = intx {
            config.set_interrupt(pin as u8);
        }
        config.add_bar(0, BarKind::Memory32, BAR_SIZE, bar_addr);
        config.add_capability(
            CAP_VENDOR,
            &vendor_cap(CFG_COMMON, COMMON, COMMON_LEN, None),
        );
        config.add_capability(
            CAP_VENDOR,
            &vendor_cap(CFG_NOTIFY, NOTIFY, NOTIFY_LEN, Some(NOTIFY_MULTIPLIER)),
        );
        config.add_capability(CAP_VENDOR, &vendor_cap(CFG_ISR, ISR, 1, None));
        config.add_capability(
            CAP_VENDOR,
            &vendor_cap(CFG_DEVICE, DEVICE_CFG, DEVICE_CFG_LEN, None),
        );

        let queues: Vec<Queue> = device
            .queue_max_sizes()
            .into_iter()
            .map(Queue::new)
            .collect();
        let vectors = queues.len() + 1;
        let mut msix_body = Vec::new();
        msix_body.extend_from_slice(&((vectors - 1) as u16).to_le_bytes());
        msix_body.extend_from_slice(&(MSIX_TABLE as u32).to_le_bytes()); // BIR 0
        msix_body.extend_from_slice(&(MSIX_PBA as u32).to_le_bytes());
        let msix_cap = config.add_capability(CAP_MSIX, &msix_body);
        // Enable and function-mask bits of message control are writable.
        config.set_writable(msix_cap + 3, 0xC0);

        Self {
            queue_vectors: vec![NO_VECTOR; queues.len()],
            queues,
            device,
            config,
            msix_cap,
            mem,
            irq,
            intx,
            intx_raised: false,
            config_vector: NO_VECTOR,
            msix: vec![MsixEntry::default(); vectors],
            queue_sel: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            status: 0,
            isr: 0,
            config_generation: 0,
        }
    }

    /// Lets code outside the guest's notifications (e.g. a thread receiving
    /// network packets) work on the queues. Interrupts the guest for queue
    /// `queue` if `f` returns true.
    pub fn with_queues(
        &mut self,
        queue: usize,
        f: impl FnOnce(&mut D, &mut [Queue], &GuestMemory) -> bool,
    ) -> bool {
        let used = f(&mut self.device, &mut self.queues, &self.mem);
        if used {
            self.interrupt_queue(queue);
        }
        self.interrupt_others();
        used
    }

    fn interrupt_others(&mut self) {
        let mut mask = self.device.take_other_used();
        while mask != 0 {
            let q = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if q < self.queues.len() {
                self.interrupt_queue(q);
            }
        }
    }

    pub fn driver_ready(&self) -> bool {
        self.status & STATUS_DRIVER_OK != 0
    }

    fn msix_control(&self) -> u16 {
        self.config.word(self.msix_cap + 2)
    }

    fn msix_enabled(&self) -> bool {
        self.msix_control() & MSIX_ENABLE != 0
    }

    fn send_vector(&mut self, vector: u16) {
        let function_masked = self.msix_control() & MSIX_FUNCTION_MASK != 0;
        if let Some(e) = self.msix.get_mut(usize::from(vector)) {
            if e.masked || function_masked {
                e.pending = true;
            } else {
                self.irq.signal_msi(e.address, e.data);
            }
        }
    }

    fn interrupt_queue(&mut self, queue: usize) {
        if self.msix_enabled() {
            let vector = self.queue_vectors.get(queue).copied().unwrap_or(NO_VECTOR);
            if vector != NO_VECTOR {
                self.send_vector(vector);
            }
        } else {
            self.isr |= ISR_QUEUE;
            self.update_intx();
        }
    }

    /// The device changed its configuration space: tell the driver.
    pub fn config_changed(&mut self) {
        self.config_generation = self.config_generation.wrapping_add(1);
        if self.msix_enabled() {
            if self.config_vector != NO_VECTOR {
                self.send_vector(self.config_vector);
            }
        } else {
            self.isr |= ISR_CONFIG;
            self.update_intx();
        }
    }

    fn update_intx(&mut self) {
        let Some(pin) = self.intx else { return };
        let want = self.isr != 0 && !self.config.intx_disabled() && !self.msix_enabled();
        if want != self.intx_raised {
            self.irq.set_level(pin, want);
            self.intx_raised = want;
        }
    }

    /// Delivers interrupts that were held back while masked.
    fn flush_pending(&mut self) {
        if self.msix_control() & MSIX_FUNCTION_MASK != 0 || !self.msix_enabled() {
            return;
        }
        for i in 0..self.msix.len() {
            let e = self.msix[i];
            if e.pending && !e.masked {
                self.msix[i].pending = false;
                self.irq.signal_msi(e.address, e.data);
            }
        }
    }

    /// Device reset, as when the driver writes 0 to the status register
    /// (and on a machine reset).
    pub fn reset(&mut self) {
        self.device.reset();
        for q in &mut self.queues {
            q.reset();
        }
        self.queue_vectors.fill(NO_VECTOR);
        self.config_vector = NO_VECTOR;
        self.queue_sel = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.status = 0;
        self.isr = 0;
        self.update_intx();
    }

    fn selected(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(usize::from(self.queue_sel))
    }

    fn common_read(&mut self, offset: u64) -> u64 {
        let q = usize::from(self.queue_sel);
        match offset {
            0x00 => u64::from(self.device_features_sel),
            0x04 => {
                let f = self.device.features() | F_VERSION_1;
                match self.device_features_sel {
                    0 => f & 0xFFFF_FFFF,
                    1 => f >> 32,
                    _ => 0,
                }
            }
            0x08 => u64::from(self.driver_features_sel),
            0x0C => match self.driver_features_sel {
                0 => self.driver_features & 0xFFFF_FFFF,
                1 => self.driver_features >> 32,
                _ => 0,
            },
            0x10 => u64::from(self.config_vector),
            0x12 => self.queues.len() as u64,
            0x14 => u64::from(self.status),
            0x15 => u64::from(self.config_generation),
            0x16 => u64::from(self.queue_sel),
            0x18 => self.queues.get(q).map_or(0, |x| u64::from(x.size)),
            0x1A => self
                .queue_vectors
                .get(q)
                .map_or(u64::from(NO_VECTOR), |v| u64::from(*v)),
            0x1C => self.queues.get(q).map_or(0, |x| u64::from(x.ready)),
            0x1E => q as u64, // queue_notify_off: one slot per queue
            0x20 => self.queues.get(q).map_or(0, |x| x.desc_table),
            0x24 => self.queues.get(q).map_or(0, |x| x.desc_table >> 32),
            0x28 => self.queues.get(q).map_or(0, |x| x.avail_ring),
            0x2C => self.queues.get(q).map_or(0, |x| x.avail_ring >> 32),
            0x30 => self.queues.get(q).map_or(0, |x| x.used_ring),
            0x34 => self.queues.get(q).map_or(0, |x| x.used_ring >> 32),
            _ => 0,
        }
    }

    fn common_write(&mut self, offset: u64, data: &[u8]) {
        let mut b = [0u8; 8];
        b[..data.len().min(8)].copy_from_slice(&data[..data.len().min(8)]);
        let v = u64::from_le_bytes(b);
        let set_addr = |field: &mut u64, high: bool, wide: bool| {
            if wide {
                *field = v;
            } else if high {
                *field = (*field & 0xFFFF_FFFF) | (v << 32);
            } else {
                *field = (*field & !0xFFFF_FFFF) | (v & 0xFFFF_FFFF);
            }
        };
        let wide = data.len() == 8;
        let nvec = self.msix.len() as u16;
        let valid_vector = |v: u16| if v < nvec { v } else { NO_VECTOR };
        match offset {
            0x00 => self.device_features_sel = v as u32,
            0x08 => self.driver_features_sel = v as u32,
            0x0C => match self.driver_features_sel {
                0 => {
                    self.driver_features = (self.driver_features & !0xFFFF_FFFF) | (v & 0xFFFF_FFFF)
                }
                1 => self.driver_features = (self.driver_features & 0xFFFF_FFFF) | (v << 32),
                _ => {}
            },
            0x10 => self.config_vector = valid_vector(v as u16),
            0x14 => {
                let mut s = v as u8;
                if s == 0 {
                    self.reset();
                } else {
                    if s & STATUS_FEATURES_OK != 0 && self.driver_features & F_VERSION_1 == 0 {
                        s &= !STATUS_FEATURES_OK;
                    }
                    self.status = s;
                }
            }
            0x16 => self.queue_sel = v as u16,
            0x18 => {
                if let Some(q) = self.selected() {
                    q.size = v as u16;
                }
            }
            0x1A => {
                let vector = valid_vector(v as u16);
                if let Some(slot) = self.queue_vectors.get_mut(usize::from(self.queue_sel)) {
                    *slot = vector;
                }
            }
            0x1C => {
                if let Some(q) = self.selected() {
                    q.ready = v & 1 == 1;
                }
            }
            0x20 | 0x24 => {
                if let Some(q) = self.selected() {
                    set_addr(&mut q.desc_table, offset == 0x24, wide);
                }
            }
            0x28 | 0x2C => {
                if let Some(q) = self.selected() {
                    set_addr(&mut q.avail_ring, offset == 0x2C, wide);
                }
            }
            0x30 | 0x34 => {
                if let Some(q) = self.selected() {
                    set_addr(&mut q.used_ring, offset == 0x34, wide);
                }
            }
            _ => {}
        }
    }

    fn msix_read(&self, offset: u64, data: &mut [u8]) {
        let entry = (offset / 16) as usize;
        let field = offset % 16;
        let v: u32 = match self.msix.get(entry) {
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

    fn msix_write(&mut self, offset: u64, data: &[u8]) {
        let entry = (offset / 16) as usize;
        let field = offset % 16;
        let mut b = [0u8; 8];
        b[..data.len().min(8)].copy_from_slice(&data[..data.len().min(8)]);
        let v = u64::from_le_bytes(b);
        let Some(e) = self.msix.get_mut(entry) else {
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
        self.flush_pending();
    }
}

impl<D: VirtioDevice + 'static> PciDevice for VirtioPci<D> {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }

    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn config_written(&mut self, _offset: usize) {
        self.update_intx();
        self.flush_pending();
    }

    fn bar_read(&mut self, _bar: usize, offset: u64, data: &mut [u8]) {
        data.fill(0);
        match offset {
            o if o < COMMON + COMMON_LEN => {
                let v = self.common_read(o).to_le_bytes();
                let n = data.len().min(8);
                data[..n].copy_from_slice(&v[..n]);
            }
            ISR => {
                // Reading ISR acknowledges the interrupt.
                data[0] = self.isr;
                self.isr = 0;
                self.update_intx();
            }
            o if (DEVICE_CFG..DEVICE_CFG + DEVICE_CFG_LEN).contains(&o) => {
                self.device.read_config(o - DEVICE_CFG, data);
            }
            o if (MSIX_TABLE..MSIX_PBA).contains(&o) => self.msix_read(o - MSIX_TABLE, data),
            o if (MSIX_PBA..MSIX_PBA + 8).contains(&o) => {
                let bits = self
                    .msix
                    .iter()
                    .enumerate()
                    .fold(0u64, |acc, (i, e)| acc | (u64::from(e.pending) << i));
                let bytes = bits.to_le_bytes();
                let start = (o - MSIX_PBA) as usize;
                for (i, d) in data.iter_mut().enumerate() {
                    *d = bytes.get(start + i).copied().unwrap_or(0);
                }
            }
            _ => {}
        }
    }

    fn bar_write(&mut self, _bar: usize, offset: u64, data: &[u8]) -> DeviceAction {
        match offset {
            o if o < COMMON + COMMON_LEN => self.common_write(o, data),
            o if (DEVICE_CFG..DEVICE_CFG + DEVICE_CFG_LEN).contains(&o) => {
                self.device.write_config(o - DEVICE_CFG, data);
            }
            o if (NOTIFY..NOTIFY + NOTIFY_LEN).contains(&o) => {
                let queue = ((o - NOTIFY) / u64::from(NOTIFY_MULTIPLIER)) as usize;
                if queue < self.queues.len() {
                    let used = self
                        .device
                        .process_queue(queue, &mut self.queues, &self.mem);
                    if used {
                        self.interrupt_queue(queue);
                    }
                    self.interrupt_others();
                }
            }
            o if (MSIX_TABLE..MSIX_PBA).contains(&o) => self.msix_write(o - MSIX_TABLE, data),
            _ => {}
        }
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::virtio::queue::tests::TestDriver;
    use crate::virtio::{NetBackend, VirtioNet};

    #[derive(Default)]
    struct Irqs {
        msis: Mutex<Vec<(u64, u32)>>,
        lines: Mutex<Vec<(u32, bool)>>,
    }
    impl IrqLine for Irqs {
        fn set_level(&self, irq: u32, high: bool) {
            self.lines.lock().unwrap().push((irq, high));
        }
        fn signal_msi(&self, address: u64, data: u32) {
            self.msis.lock().unwrap().push((address, data));
        }
    }

    struct Sink;
    impl NetBackend for Sink {
        fn send(&mut self, _frame: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn w32(dev: &mut VirtioPci<VirtioNet>, off: u64, v: u32) {
        dev.bar_write(0, off, &v.to_le_bytes());
    }

    fn setup_tx(dev: &mut VirtioPci<VirtioNet>, drv: &TestDriver) {
        w32(dev, 0x0C, 0); // driver_features low
        w32(dev, 0x08, 1);
        w32(dev, 0x0C, 1); // VERSION_1
        dev.bar_write(0, 0x16, &1u16.to_le_bytes()); // select TX queue
        dev.bar_write(0, 0x18, &drv.size.to_le_bytes());
        dev.bar_write(0, 0x20, &drv.desc.to_le_bytes());
        dev.bar_write(0, 0x28, &drv.avail.to_le_bytes());
        dev.bar_write(0, 0x30, &drv.used.to_le_bytes());
        dev.bar_write(0, 0x1C, &1u16.to_le_bytes());
        dev.bar_write(0, 0x14, &[STATUS_FEATURES_OK | STATUS_DRIVER_OK | 3]);
    }

    fn net_device() -> (VirtioPci<VirtioNet>, Arc<Irqs>, Arc<GuestMemory>) {
        let mem = Arc::new(GuestMemory::new(1 << 20).unwrap());
        let irqs = Arc::new(Irqs::default());
        let net = VirtioNet::new([2, 0, 0, 0, 0, 1], Box::new(Sink));
        let mut dev = VirtioPci::new(net, mem.clone(), irqs.clone(), 0xC010_0000, Some(16));
        dev.config_mut().write(0x04, &[0x06, 0x00]); // memory + bus master
        (dev, irqs, mem)
    }

    #[test]
    fn identifies_as_virtio_net_with_capabilities() {
        let (mut dev, _, _) = net_device();
        assert_eq!(dev.config().read_dword(0), 0x1041_1AF4);
        assert_eq!(dev.config().read_dword(0x10), 0xC010_0000);
        // Walk the capability list: 4 virtio caps then MSI-X.
        let mut ids = vec![];
        let mut p = usize::from(dev.config().byte(0x34));
        while p != 0 {
            ids.push((dev.config().byte(p), dev.config().byte(p + 3)));
            p = usize::from(dev.config().byte(p + 1));
        }
        assert_eq!(
            ids,
            vec![
                (9, CFG_COMMON),
                (9, CFG_NOTIFY),
                (9, CFG_ISR),
                (9, CFG_DEVICE),
                (0x11, 0)
            ]
        );
        let mut mac = [0u8; 6];
        dev.bar_read(0, DEVICE_CFG, &mut mac);
        assert_eq!(mac, [2, 0, 0, 0, 0, 1]);
        let mut n = [0u8; 2];
        dev.bar_read(0, 0x12, &mut n);
        assert_eq!(u16::from_le_bytes(n), 2);
    }

    #[test]
    fn intx_interrupt_until_isr_read() {
        let (mut dev, irqs, mem) = net_device();
        let mut drv = TestDriver::new(0x1000, 0x2000, 0x3000, 16);
        setup_tx(&mut dev, &drv);
        drv.post(&mem, &[(0x10000, 20, false)]);
        dev.bar_write(0, NOTIFY + 4, &1u16.to_le_bytes()); // notify queue 1
        assert_eq!(drv.used_idx(&mem), 1);
        assert_eq!(irqs.lines.lock().unwrap().last(), Some(&(16, true)));
        let mut isr = [0u8];
        dev.bar_read(0, ISR, &mut isr);
        assert_eq!(isr[0], ISR_QUEUE);
        assert_eq!(irqs.lines.lock().unwrap().last(), Some(&(16, false)));
    }

    #[test]
    fn msix_delivers_to_programmed_vector_and_holds_while_masked() {
        let (mut dev, irqs, mem) = net_device();
        let mut drv = TestDriver::new(0x1000, 0x2000, 0x3000, 16);
        setup_tx(&mut dev, &drv);
        // Enable MSI-X, give queue 1 vector 2.
        let cap = dev.msix_cap;
        dev.config_mut().write(cap + 3, &[0x80]);
        dev.config_written(cap + 3);
        dev.bar_write(0, 0x16, &1u16.to_le_bytes());
        dev.bar_write(0, 0x1A, &2u16.to_le_bytes());
        let mut v = [0u8; 2];
        dev.bar_read(0, 0x1A, &mut v);
        assert_eq!(u16::from_le_bytes(v), 2);
        // Program entry 2 but leave it masked.
        dev.bar_write(0, MSIX_TABLE + 32, &0xFEE0_0000u32.to_le_bytes());
        dev.bar_write(0, MSIX_TABLE + 40, &0x41u32.to_le_bytes());

        drv.post(&mem, &[(0x10000, 20, false)]);
        dev.bar_write(0, NOTIFY + 4, &1u16.to_le_bytes());
        assert!(
            irqs.msis.lock().unwrap().is_empty(),
            "masked vector must not fire"
        );
        let mut pba = [0u8; 8];
        dev.bar_read(0, MSIX_PBA, &mut pba);
        assert_eq!(pba[0], 0b100);
        // Unmasking delivers the pending interrupt.
        dev.bar_write(0, MSIX_TABLE + 44, &0u32.to_le_bytes());
        assert_eq!(irqs.msis.lock().unwrap().as_slice(), &[(0xFEE0_0000, 0x41)]);
        assert!(
            irqs.lines.lock().unwrap().is_empty(),
            "no INTx with MSI-X on"
        );
    }

    #[test]
    fn invalid_vectors_read_back_as_no_vector() {
        let (mut dev, _, _) = net_device();
        dev.bar_write(0, 0x1A, &99u16.to_le_bytes());
        let mut v = [0u8; 2];
        dev.bar_read(0, 0x1A, &mut v);
        assert_eq!(u16::from_le_bytes(v), NO_VECTOR);
    }
}
