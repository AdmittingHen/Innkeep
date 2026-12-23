// SPDX-License-Identifier: GPL-2.0-or-later
//! The virtio-mmio transport, version 2 (virtio 1.x, section 4.2).

use std::sync::Arc;

use super::{Queue, VirtioDevice, F_VERSION_1};
use crate::backend::IrqLine;
use crate::bus::{DeviceAction, MmioDevice};
use crate::memory::GuestMemory;

/// Address space each device occupies.
pub const MMIO_REGION_SIZE: u64 = 0x1000;

const MAGIC: u32 = 0x7472_6976; // "virt"
const VERSION: u32 = 2;
const VENDOR_ID: u32 = 0x494E_4B50; // "INKP"

const REG_MAGIC: u64 = 0x000;
const REG_VERSION: u64 = 0x004;
const REG_DEVICE_ID: u64 = 0x008;
const REG_VENDOR_ID: u64 = 0x00C;
const REG_DEVICE_FEATURES: u64 = 0x010;
const REG_DEVICE_FEATURES_SEL: u64 = 0x014;
const REG_DRIVER_FEATURES: u64 = 0x020;
const REG_DRIVER_FEATURES_SEL: u64 = 0x024;
const REG_QUEUE_SEL: u64 = 0x030;
const REG_QUEUE_NUM_MAX: u64 = 0x034;
const REG_QUEUE_NUM: u64 = 0x038;
const REG_QUEUE_READY: u64 = 0x044;
const REG_QUEUE_NOTIFY: u64 = 0x050;
const REG_INTERRUPT_STATUS: u64 = 0x060;
const REG_INTERRUPT_ACK: u64 = 0x064;
const REG_STATUS: u64 = 0x070;
const REG_QUEUE_DESC_LOW: u64 = 0x080;
const REG_QUEUE_DESC_HIGH: u64 = 0x084;
const REG_QUEUE_DRIVER_LOW: u64 = 0x090;
const REG_QUEUE_DRIVER_HIGH: u64 = 0x094;
const REG_QUEUE_DEVICE_LOW: u64 = 0x0A0;
const REG_QUEUE_DEVICE_HIGH: u64 = 0x0A4;
const REG_CONFIG_GENERATION: u64 = 0x0FC;
const REG_CONFIG: u64 = 0x100;

const INTERRUPT_USED_BUFFER: u32 = 1;
const INTERRUPT_CONFIG: u32 = 2;
const STATUS_FEATURES_OK: u32 = 8;

/// The `virtio_mmio.device=` argument that tells Linux about a device.
pub fn cmdline_entry(base: u64, irq: u32) -> String {
    format!("virtio_mmio.device=4K@{base:#x}:{irq}")
}

pub struct VirtioMmio<D: VirtioDevice> {
    pub device: D,
    mem: Arc<GuestMemory>,
    irq: Option<(Arc<dyn IrqLine>, u32)>,
    queues: Vec<Queue>,
    queue_sel: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    status: u32,
    config_generation: u32,
    interrupt_status: u32,
    irq_raised: bool,
}

fn set_low(v: &mut u64, low: u32) {
    *v = (*v & !0xFFFF_FFFF) | u64::from(low);
}

fn set_high(v: &mut u64, high: u32) {
    *v = (*v & 0xFFFF_FFFF) | (u64::from(high) << 32);
}

impl<D: VirtioDevice> VirtioMmio<D> {
    pub fn new(device: D, mem: Arc<GuestMemory>) -> Self {
        let queues = device
            .queue_max_sizes()
            .into_iter()
            .map(Queue::new)
            .collect();
        Self {
            device,
            mem,
            irq: None,
            queues,
            queue_sel: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            status: 0,
            interrupt_status: 0,
            config_generation: 0,
            irq_raised: false,
        }
    }

    pub fn with_irq(mut self, line: Arc<dyn IrqLine>, irq: u32) -> Self {
        self.irq = Some((line, irq));
        self
    }

    /// Lets code outside the guest's notifications (e.g. a thread receiving
    /// network packets) work on the queues; interrupts the guest if `f`
    /// returns true.
    pub fn with_queues(
        &mut self,
        f: impl FnOnce(&mut D, &mut [Queue], &GuestMemory) -> bool,
    ) -> bool {
        let used = f(&mut self.device, &mut self.queues, &self.mem);
        if used || self.device.take_other_used() != 0 {
            self.signal_used();
        }
        used
    }

    /// Whether the driver has finished setting the device up.
    pub fn driver_ready(&self) -> bool {
        self.status & 4 != 0
    }

    /// The device changed its configuration space: tell the driver.
    pub fn config_changed(&mut self) {
        self.config_generation = self.config_generation.wrapping_add(1);
        self.interrupt_status |= INTERRUPT_CONFIG;
        self.update_irq();
    }

    fn signal_used(&mut self) {
        self.interrupt_status |= INTERRUPT_USED_BUFFER;
        self.update_irq();
    }

    fn update_irq(&mut self) {
        let want = self.interrupt_status != 0;
        if let Some((line, irq)) = &self.irq {
            if want != self.irq_raised {
                line.set_level(*irq, want);
                self.irq_raised = want;
            }
        }
    }

    fn selected_queue(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    /// Device reset, as when the driver writes 0 to the status register
    /// (and on a machine reset).
    pub fn reset(&mut self) {
        self.device.reset();
        for q in &mut self.queues {
            q.reset();
        }
        self.queue_sel = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.status = 0;
        self.interrupt_status = 0;
        self.update_irq();
    }

    fn read_register(&mut self, offset: u64) -> u32 {
        match offset {
            REG_MAGIC => MAGIC,
            REG_VERSION => VERSION,
            REG_DEVICE_ID => self.device.device_type(),
            REG_VENDOR_ID => VENDOR_ID,
            REG_DEVICE_FEATURES => {
                let f = self.device.features() | F_VERSION_1;
                match self.device_features_sel {
                    0 => f as u32,
                    1 => (f >> 32) as u32,
                    _ => 0,
                }
            }
            REG_QUEUE_NUM_MAX => self.selected_queue().map_or(0, |q| u32::from(q.max_size)),
            REG_QUEUE_READY => self.selected_queue().map_or(0, |q| u32::from(q.ready)),
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => self.status,
            REG_CONFIG_GENERATION => self.config_generation,
            // SHMLenLow/High, SHMBaseLow/High: no shared memory regions,
            // which the spec says reads as all ones.
            0x0B0..=0x0BC => u32::MAX,
            _ => 0,
        }
    }

    fn write_register(&mut self, offset: u64, v: u32) {
        match offset {
            REG_DEVICE_FEATURES_SEL => self.device_features_sel = v,
            REG_DRIVER_FEATURES_SEL => self.driver_features_sel = v,
            REG_DRIVER_FEATURES => match self.driver_features_sel {
                0 => set_low(&mut self.driver_features, v),
                1 => set_high(&mut self.driver_features, v),
                _ => {}
            },
            REG_QUEUE_SEL => self.queue_sel = v,
            REG_QUEUE_NUM => {
                // Like QEMU, ignore sizes that aren't a power of two up to
                // the maximum (edk2's virtio-mmio library writes 0 here and
                // relies on that), keeping the maximum.
                if let Some(q) = self.selected_queue() {
                    if v.is_power_of_two() && v <= u32::from(q.max_size) {
                        q.size = v as u16;
                    }
                }
            }
            REG_QUEUE_READY => {
                if let Some(q) = self.selected_queue() {
                    q.ready = v == 1;
                }
            }
            REG_QUEUE_DESC_LOW => self.queue_addr(|q| &mut q.desc_table, v, false),
            REG_QUEUE_DESC_HIGH => self.queue_addr(|q| &mut q.desc_table, v, true),
            REG_QUEUE_DRIVER_LOW => self.queue_addr(|q| &mut q.avail_ring, v, false),
            REG_QUEUE_DRIVER_HIGH => self.queue_addr(|q| &mut q.avail_ring, v, true),
            REG_QUEUE_DEVICE_LOW => self.queue_addr(|q| &mut q.used_ring, v, false),
            REG_QUEUE_DEVICE_HIGH => self.queue_addr(|q| &mut q.used_ring, v, true),
            REG_QUEUE_NOTIFY => {
                let index = v as usize;
                if index < self.queues.len() {
                    let used = self
                        .device
                        .process_queue(index, &mut self.queues, &self.mem);
                    if used || self.device.take_other_used() != 0 {
                        self.signal_used();
                    }
                }
            }
            REG_INTERRUPT_ACK => {
                self.interrupt_status &= !v;
                self.update_irq();
            }
            REG_STATUS => {
                if v == 0 {
                    self.reset();
                } else {
                    let mut v = v;
                    // Refuse FEATURES_OK unless the driver speaks virtio 1.x.
                    if v & STATUS_FEATURES_OK != 0 && self.driver_features & F_VERSION_1 == 0 {
                        v &= !STATUS_FEATURES_OK;
                    }
                    self.status = v;
                }
            }
            _ => {}
        }
    }

    fn queue_addr(&mut self, field: impl Fn(&mut Queue) -> &mut u64, v: u32, high: bool) {
        if let Some(q) = self.selected_queue() {
            let f = field(q);
            if high {
                set_high(f, v);
            } else {
                set_low(f, v);
            }
        }
    }
}

impl<D: VirtioDevice> MmioDevice for VirtioMmio<D> {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if offset >= REG_CONFIG {
            self.device.read_config(offset - REG_CONFIG, data);
        } else if data.len() == 4 && offset % 4 == 0 {
            let v = self.read_register(offset);
            data.copy_from_slice(&v.to_le_bytes());
        } else {
            data.fill(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        if offset >= REG_CONFIG {
            self.device.write_config(offset - REG_CONFIG, data);
        } else if data.len() == 4 && offset % 4 == 0 {
            let v = u32::from_le_bytes(data.try_into().expect("4 bytes"));
            self.write_register(offset, v);
        }
        DeviceAction::Continue
    }
}
