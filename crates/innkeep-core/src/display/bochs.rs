// SPDX-License-Identifier: GPL-2.0-or-later
//! The "bochs-display" PCI graphics adapter (PCI 1234:1111), as QEMU
//! implements it: a linear framebuffer plus the Bochs VBE "DISPI" mode
//! registers, without legacy VGA. Linux drives it with `bochs-drm`, and
//! OVMF's QemuVideoDxe supports it.
//!
//! - BAR 0: video memory (prefetchable), mapped straight into the guest.
//! - BAR 2: registers. 0x000 EDID (empty), 0x500 DISPI registers (16-bit
//!   each), 0x600 QEMU extended registers (size, framebuffer byte order).

use std::sync::Arc;

use super::{Display, Mode};
use crate::backend::MemoryMapper;
use crate::bus::DeviceAction;
use crate::pci::{BarKind, ConfigSpace, PciDevice};

const VENDOR: u16 = 0x1234;
const DEVICE: u16 = 0x1111;
const CLASS_DISPLAY_OTHER: u32 = 0x03_80_00;
const MMIO_BAR_SIZE: u64 = 0x1000;

const DISPI_BASE: u64 = 0x500;
const QEXT_BASE: u64 = 0x600;
const QEXT_SIZE: u32 = 8;
const LITTLE_ENDIAN: u32 = 0x1E1E_1E1E;

const ID: usize = 0;
const XRES: usize = 1;
const YRES: usize = 2;
const BPP: usize = 3;
const ENABLE: usize = 4;
const BANK: usize = 5;
const VIRT_WIDTH: usize = 6;
const VIRT_HEIGHT: usize = 7;
const X_OFFSET: usize = 8;
const Y_OFFSET: usize = 9;
const VIDEO_MEMORY_64K: usize = 10;
const REGS: usize = 11;

const ID_VALUE: u16 = 0xB0C5;
const ENABLED: u16 = 0x01;
const GETCAPS: u16 = 0x02;
const MAX_XRES: u16 = 2560;
const MAX_YRES: u16 = 1600;
const MAX_BPP: u16 = 32;

pub struct BochsDisplay {
    config: ConfigSpace,
    display: Display,
    mapper: Option<Arc<dyn MemoryMapper>>,
    mapped_at: Option<u64>,
    regs: [u16; REGS],
}

impl BochsDisplay {
    /// `vram_addr` and `mmio_addr` are where BARs 0 and 2 start until the
    /// guest moves them. Without a `mapper` the framebuffer isn't visible to
    /// the guest (tests only).
    pub fn new(
        display: Display,
        mapper: Option<Arc<dyn MemoryMapper>>,
        vram_addr: u64,
        mmio_addr: u64,
    ) -> Self {
        let vram = display.vram.size() as u64;
        let mut config = ConfigSpace::new(VENDOR, DEVICE, CLASS_DISPLAY_OTHER, 2);
        config.set_subsystem(0x1AF4, 0x1100);
        config.add_bar(0, BarKind::Prefetchable32, vram, vram_addr);
        config.add_bar(2, BarKind::Memory32, MMIO_BAR_SIZE, mmio_addr);
        let mut regs = [0u16; REGS];
        regs[ID] = ID_VALUE;
        regs[BPP] = 32;
        regs[VIDEO_MEMORY_64K] = (vram >> 16) as u16;
        Self {
            config,
            display,
            mapper,
            mapped_at: None,
            regs,
        }
    }

    /// Keeps the framebuffer mapped where BAR 0 points.
    fn sync_mapping(&mut self) {
        let Some(mapper) = &self.mapper else { return };
        let addr = self.config.bar_address(0);
        let want = (self.config.memory_enabled() && addr != 0).then_some(addr);
        if want == self.mapped_at {
            return;
        }
        let result = match want {
            Some(a) => mapper.map(&self.display.vram, a),
            None => mapper.unmap(&self.display.vram),
        };
        if result.is_ok() {
            self.mapped_at = want;
        }
    }

    fn update_mode(&mut self) {
        let r = &self.regs;
        let bpp = u32::from(r[BPP]).max(8);
        let width = u32::from(r[XRES]);
        let virt_width = u32::from(r[VIRT_WIDTH]).max(width);
        let stride = virt_width * bpp / 8;
        self.display.set_mode(Mode {
            enabled: r[ENABLE] & ENABLED != 0,
            width,
            height: u32::from(r[YRES]),
            bits_per_pixel: bpp,
            stride,
            offset: u64::from(r[Y_OFFSET]) * u64::from(stride)
                + u64::from(r[X_OFFSET]) * u64::from(bpp / 8),
        });
    }

    fn read_dispi(&self, index: usize) -> u16 {
        let caps = self.regs[ENABLE] & GETCAPS != 0;
        match index {
            XRES if caps => MAX_XRES,
            YRES if caps => MAX_YRES,
            BPP if caps => MAX_BPP,
            i if i < REGS => self.regs[i],
            _ => 0,
        }
    }

    fn write_dispi(&mut self, index: usize, value: u16) {
        match index {
            ID | VIDEO_MEMORY_64K => {}
            XRES => self.regs[XRES] = value.min(MAX_XRES),
            YRES => self.regs[YRES] = value.min(MAX_YRES),
            BPP => {
                if matches!(value, 8 | 15 | 16 | 24 | 32) {
                    self.regs[BPP] = value;
                }
            }
            ENABLE => {
                self.regs[ENABLE] = value;
                if value & ENABLED != 0 {
                    // Enabling resets the virtual size and panning, as on QEMU.
                    self.regs[VIRT_WIDTH] = self.regs[XRES];
                    self.regs[VIRT_HEIGHT] = self.regs[YRES];
                    self.regs[X_OFFSET] = 0;
                    self.regs[Y_OFFSET] = 0;
                }
            }
            BANK | VIRT_WIDTH | VIRT_HEIGHT | X_OFFSET | Y_OFFSET => self.regs[index] = value,
            _ => {}
        }
        self.update_mode();
    }
}

impl PciDevice for BochsDisplay {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }

    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn config_written(&mut self, _offset: usize) {
        self.sync_mapping();
    }

    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        data.fill(0);
        match bar {
            0 => {
                // Only reached if the framebuffer isn't mapped (no mapper).
                let _ = self.display.vram.read(offset, data);
            }
            2 => {
                let v: u32 = match offset {
                    o if (DISPI_BASE..DISPI_BASE + 2 * REGS as u64).contains(&o) => {
                        u32::from(self.read_dispi(((o - DISPI_BASE) / 2) as usize))
                    }
                    QEXT_BASE => QEXT_SIZE,
                    o if o == QEXT_BASE + 4 => LITTLE_ENDIAN,
                    _ => 0,
                };
                let b = v.to_le_bytes();
                let n = data.len().min(4);
                data[..n].copy_from_slice(&b[..n]);
            }
            _ => {}
        }
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) -> DeviceAction {
        match bar {
            0 => {
                let _ = self.display.vram.write(offset, data);
            }
            2 if (DISPI_BASE..DISPI_BASE + 2 * REGS as u64).contains(&offset) => {
                let mut b = [0u8; 2];
                let n = data.len().min(2);
                b[..n].copy_from_slice(&data[..n]);
                self.write_dispi(((offset - DISPI_BASE) / 2) as usize, u16::from_le_bytes(b));
            }
            _ => {}
        }
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::GuestMemory;

    #[derive(Default)]
    struct RecordingMapper(Mutex<Vec<Option<u64>>>);
    impl MemoryMapper for RecordingMapper {
        fn map(&self, _m: &Arc<GuestMemory>, addr: u64) -> crate::Result<()> {
            self.0.lock().unwrap().push(Some(addr));
            Ok(())
        }
        fn unmap(&self, _m: &Arc<GuestMemory>) -> crate::Result<()> {
            self.0.lock().unwrap().push(None);
            Ok(())
        }
    }

    fn reg16(dev: &mut BochsDisplay, index: usize) -> u16 {
        let mut b = [0u8; 2];
        dev.bar_read(2, DISPI_BASE + 2 * index as u64, &mut b);
        u16::from_le_bytes(b)
    }

    fn set16(dev: &mut BochsDisplay, index: usize, v: u16) {
        dev.bar_write(2, DISPI_BASE + 2 * index as u64, &v.to_le_bytes());
    }

    #[test]
    fn identifies_and_sets_a_mode() {
        let display = Display::new(16 << 20).unwrap();
        let mut dev = BochsDisplay::new(display.clone(), None, 0xE000_0000, 0xC010_0000);
        assert_eq!(dev.config().read_dword(0), 0x1111_1234);
        assert_eq!(reg16(&mut dev, ID), ID_VALUE);
        assert_eq!(reg16(&mut dev, VIDEO_MEMORY_64K), 256);
        let mut q = [0u8; 4];
        dev.bar_read(2, QEXT_BASE + 4, &mut q);
        assert_eq!(u32::from_le_bytes(q), LITTLE_ENDIAN);

        set16(&mut dev, ENABLE, GETCAPS);
        assert_eq!(reg16(&mut dev, XRES), MAX_XRES);
        set16(&mut dev, ENABLE, 0);
        set16(&mut dev, XRES, 1024);
        set16(&mut dev, YRES, 768);
        set16(&mut dev, BPP, 32);
        set16(&mut dev, ENABLE, ENABLED | 0x40);
        let m = display.mode();
        assert!(m.enabled);
        assert_eq!((m.width, m.height, m.stride), (1024, 768, 4096));

        // Panning moves the visible start.
        set16(&mut dev, Y_OFFSET, 10);
        assert_eq!(display.mode().offset, 40_960);
    }

    #[test]
    fn framebuffer_follows_bar0() {
        let display = Display::new(16 << 20).unwrap();
        let mapper = Arc::new(RecordingMapper::default());
        let mut dev = BochsDisplay::new(
            display,
            Some(mapper.clone() as Arc<dyn MemoryMapper>),
            0xE000_0000,
            0xC010_0000,
        );
        // Not mapped until memory decoding is on.
        dev.config_written(0x10);
        assert!(mapper.0.lock().unwrap().is_empty());
        dev.config_mut().write(0x04, &[0x02, 0x00]);
        dev.config_written(0x04);
        assert_eq!(mapper.0.lock().unwrap().as_slice(), &[Some(0xE000_0000)]);
        // The guest moves BAR 0.
        dev.config_mut().write(0x10, &0xD000_0000u32.to_le_bytes());
        dev.config_written(0x10);
        assert_eq!(mapper.0.lock().unwrap().last(), Some(&Some(0xD000_0000)));
        // Turning memory decoding off unmaps it.
        dev.config_mut().write(0x04, &[0x00, 0x00]);
        dev.config_written(0x04);
        assert_eq!(mapper.0.lock().unwrap().last(), Some(&None));
    }
}
