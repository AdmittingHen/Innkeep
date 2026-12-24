// SPDX-License-Identifier: GPL-2.0-or-later
//! Virtual displays and what front ends (VNC, screenshots, the future
//! desktop app) read from them.

pub mod bochs;
pub mod gpu;
pub mod ppm;
#[cfg(target_os = "linux")]
pub mod virgl;

pub use bochs::BochsDisplay;
pub use gpu::VirtioGpu;

use std::sync::{Arc, Mutex};

use crate::memory::GuestMemory;

/// The guest's current video mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mode {
    pub enabled: bool,
    pub width: u32,
    pub height: u32,
    pub bits_per_pixel: u32,
    /// Bytes from one row to the next.
    pub stride: u32,
    /// Byte offset of the top-left visible pixel in video memory.
    pub offset: u64,
}

/// One captured frame: `width * height` pixels as 0x00RRGGBB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

/// A display shared between the device (guest side) and front ends.
#[derive(Clone)]
pub struct Display {
    pub vram: Arc<GuestMemory>,
    mode: Arc<Mutex<Mode>>,
    /// The size a front end would like (its window's), for display
    /// devices that can follow it (virtio-gpu).
    requested: Arc<Mutex<Option<(u32, u32)>>>,
    resize_hook: Arc<Mutex<Option<ResizeHook>>>,
}

type ResizeHook = Arc<dyn Fn() + Send + Sync>;

impl Display {
    /// A display with `vram_bytes` of video memory.
    pub fn new(vram_bytes: usize) -> crate::Result<Self> {
        Ok(Self {
            vram: Arc::new(GuestMemory::new(vram_bytes)?),
            mode: Arc::new(Mutex::new(Mode::default())),
            requested: Arc::new(Mutex::new(None)),
            resize_hook: Arc::new(Mutex::new(None)),
        })
    }

    /// A display whose picture is in `vram` (for example guest RAM, for a
    /// framebuffer the guest keeps in its own memory, like ramfb's).
    pub fn with_vram(vram: Arc<GuestMemory>) -> Self {
        Self {
            vram,
            mode: Arc::new(Mutex::new(Mode::default())),
            requested: Arc::new(Mutex::new(None)),
            resize_hook: Arc::new(Mutex::new(None)),
        }
    }

    /// Asks the display device to switch the guest to `width` x `height`
    /// (if it can: see [`Display::can_resize`]).
    pub fn request_size(&self, width: u32, height: u32) {
        *self.requested.lock().expect("display lock") = Some((width, height));
        let hook = self.resize_hook.lock().expect("display lock").clone();
        if let Some(h) = hook {
            h();
        }
    }

    pub fn requested_size(&self) -> Option<(u32, u32)> {
        *self.requested.lock().expect("display lock")
    }

    /// Whether the guest's display follows [`Display::request_size`].
    pub fn can_resize(&self) -> bool {
        self.resize_hook.lock().expect("display lock").is_some()
    }

    /// Called (from any thread) when a front end requests a size.
    pub fn set_resize_hook(&self, hook: ResizeHook) {
        *self.resize_hook.lock().expect("display lock") = Some(hook);
    }

    pub fn mode(&self) -> Mode {
        *self.mode.lock().expect("display lock")
    }

    pub fn set_mode(&self, mode: Mode) {
        *self.mode.lock().expect("display lock") = mode;
    }

    /// Captures the visible picture, or `None` while the guest hasn't
    /// turned the display on.
    pub fn snapshot(&self) -> Option<Frame> {
        let m = self.mode();
        if !m.enabled || m.width == 0 || m.height == 0 {
            return None;
        }
        let bytes_pp = (m.bits_per_pixel / 8) as usize;
        let row_bytes = m.width as usize * bytes_pp;
        let mut row = vec![0u8; row_bytes];
        let mut pixels = Vec::with_capacity((m.width * m.height) as usize);
        for y in 0..u64::from(m.height) {
            let addr = m.offset + y * u64::from(m.stride);
            if self.vram.read(addr, &mut row).is_err() {
                row.fill(0);
            }
            match m.bits_per_pixel {
                32 => pixels.extend(
                    row.chunks_exact(4)
                        .map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0])),
                ),
                24 => pixels.extend(
                    row.chunks_exact(3)
                        .map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0])),
                ),
                16 => pixels.extend(row.chunks_exact(2).map(|p| {
                    let v = u32::from(u16::from_le_bytes([p[0], p[1]]));
                    let r = ((v >> 11) & 0x1F) * 255 / 31;
                    let g = ((v >> 5) & 0x3F) * 255 / 63;
                    let b = (v & 0x1F) * 255 / 31;
                    (r << 16) | (g << 8) | b
                })),
                _ => pixels.extend(std::iter::repeat(0).take(m.width as usize)),
            }
        }
        Some(Frame {
            width: m.width,
            height: m.height,
            pixels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_converts_formats() {
        let d = Display::new(1 << 20).unwrap();
        assert!(d.snapshot().is_none());
        d.vram
            .write(0, &[0x11, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0xFF])
            .unwrap();
        d.set_mode(Mode {
            enabled: true,
            width: 2,
            height: 1,
            bits_per_pixel: 32,
            stride: 8,
            offset: 0,
        });
        assert_eq!(d.snapshot().unwrap().pixels, vec![0x33_2211, 0x66_5544]);
        // RGB565 pure red.
        d.vram.write(0x100, &0xF800u16.to_le_bytes()).unwrap();
        d.set_mode(Mode {
            enabled: true,
            width: 1,
            height: 1,
            bits_per_pixel: 16,
            stride: 2,
            offset: 0x100,
        });
        assert_eq!(d.snapshot().unwrap().pixels, vec![0xFF_0000]);
    }
}
