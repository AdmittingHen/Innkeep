// SPDX-License-Identifier: GPL-2.0-or-later
//! virtio-gpu, 2D (virtio 1.2, section 5.7): one scanout whose size
//! follows the VM's window, with a hardware cursor.
//!
//! The guest draws into resources in its own memory; on each flush the
//! visible part is copied into the [`Display`]'s buffer (with the cursor
//! drawn on top), where the window, VNC and screenshots read it. When the
//! window changes size, the device tells the guest a new preferred mode
//! (a display-change event), and Linux desktops (X11 or Wayland) and
//! Windows' virtio-win driver switch to it.

use std::collections::HashMap;

use super::{Display, Mode};
use crate::memory::GuestMemory;
use crate::virtio::{read_config_bytes, Queue, VirtioDevice, F_VERSION_1};

pub const TYPE_GPU: u32 = 16;
const QUEUE_SIZE: u16 = 256;
const CONTROL_QUEUE: usize = 0;
const CURSOR_QUEUE: usize = 1;

/// Mode offered before a window asks for something else.
pub const DEFAULT_SIZE: (u32, u32) = (1280, 800);

// Commands.
const GET_DISPLAY_INFO: u32 = 0x0100;
const RESOURCE_CREATE_2D: u32 = 0x0101;
const RESOURCE_UNREF: u32 = 0x0102;
const SET_SCANOUT: u32 = 0x0103;
const RESOURCE_FLUSH: u32 = 0x0104;
const TRANSFER_TO_HOST_2D: u32 = 0x0105;
const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const RESOURCE_DETACH_BACKING: u32 = 0x0107;
const GET_CAPSET_INFO: u32 = 0x0108;
const GET_CAPSET: u32 = 0x0109;
const CTX_CREATE: u32 = 0x0200;
const CTX_DESTROY: u32 = 0x0201;
const CTX_ATTACH_RESOURCE: u32 = 0x0202;
const CTX_DETACH_RESOURCE: u32 = 0x0203;
const RESOURCE_CREATE_3D: u32 = 0x0204;
const TRANSFER_TO_HOST_3D: u32 = 0x0205;
const TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const SUBMIT_3D: u32 = 0x0207;
const UPDATE_CURSOR: u32 = 0x0300;
const MOVE_CURSOR: u32 = 0x0301;

// Responses.
const OK_NODATA: u32 = 0x1100;
const OK_DISPLAY_INFO: u32 = 0x1101;
const OK_CAPSET_INFO: u32 = 0x1102;
const OK_CAPSET: u32 = 0x1103;
/// VIRTIO_GPU_F_VIRGL: 3D commands.
const F_VIRGL: u64 = 1 << 0;
const ERR_UNSPEC: u32 = 0x1200;
const ERR_OUT_OF_MEMORY: u32 = 0x1201;
const ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const ERR_INVALID_PARAMETER: u32 = 0x1205;

const FLAG_FENCE: u32 = 1;
const EVENT_DISPLAY: u32 = 1;

/// Largest resource accepted (a 8192 x 8192 picture).
const MAX_RESOURCE_BYTES: u64 = 256 << 20;

const HEADER: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
struct Rect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

struct Resource {
    width: u32,
    height: u32,
    /// The guest's byte order is red-first (else blue-first, the
    /// display's own).
    rgb: bool,
    backing: Vec<(u64, u32)>,
    /// Host copy, 4 bytes per pixel, blue first. For 3D resources it is
    /// read back from the GPU, and only once shown.
    pixels: Vec<u8>,
    /// Lives in the 3D renderer (only on Linux hosts so far).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    is_3d: bool,
}

struct Cursor {
    resource: u32,
    hot: (u32, u32),
    pos: (i32, i32),
}

pub struct VirtioGpu {
    display: Display,
    resources: HashMap<u32, Resource>,
    /// Resource shown on the scanout, and the part of it shown.
    scanout: Option<(u32, Rect)>,
    cursor: Option<Cursor>,
    events: u32,
    /// The size told to the guest.
    preferred: (u32, u32),
    #[cfg(target_os = "linux")]
    virgl: Option<super::virgl::Virgl>,
    /// 3D capability sets: (id, max version, max size).
    capsets: Vec<(u32, u32, u32)>,
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)
        .map(|x| u32::from_le_bytes(x.try_into().expect("4")))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at + 8)
        .map(|x| u64::from_le_bytes(x.try_into().expect("8")))
}

fn rect_at(b: &[u8], at: usize) -> Option<Rect> {
    Some(Rect {
        x: u32_at(b, at)?,
        y: u32_at(b, at + 4)?,
        w: u32_at(b, at + 8)?,
        h: u32_at(b, at + 12)?,
    })
}

impl VirtioGpu {
    pub fn new(display: Display) -> Self {
        let preferred = display.requested_size().unwrap_or(DEFAULT_SIZE);
        Self {
            display,
            resources: HashMap::new(),
            scanout: None,
            cursor: None,
            events: 0,
            preferred,
            #[cfg(target_os = "linux")]
            virgl: None,
            capsets: Vec::new(),
        }
    }

    /// A GPU with 3D through virglrenderer.
    #[cfg(target_os = "linux")]
    pub fn with_virgl(display: Display, virgl: super::virgl::Virgl) -> Self {
        let mut gpu = Self::new(display);
        gpu.capsets = virgl.capsets();
        gpu.virgl = Some(virgl);
        gpu
    }

    #[cfg(target_os = "linux")]
    fn virgl(&self) -> Result<&super::virgl::Virgl, u32> {
        self.virgl.as_ref().ok_or(ERR_UNSPEC)
    }

    /// Fenced commands finish when the GPU has done their work.
    fn finish(&self, _ctx: u32) {
        #[cfg(target_os = "linux")]
        if let Some(v) = &self.virgl {
            v.finish(_ctx);
        }
    }

    /// Picks up a size request from the display; returns whether the
    /// guest must be told (a configuration change).
    pub fn take_resize(&mut self) -> bool {
        match self.display.requested_size() {
            Some(s) if s != self.preferred && s.0 >= 320 && s.1 >= 200 => {
                self.preferred = s;
                self.events |= EVENT_DISPLAY;
                true
            }
            _ => false,
        }
    }

    fn display_info(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(16 * 24);
        for i in 0..16 {
            let (w, h, en) = if i == 0 {
                (self.preferred.0, self.preferred.1, 1)
            } else {
                (0, 0, 0)
            };
            for v in [0u32, 0, w, h, en, 0] {
                b.extend_from_slice(&v.to_le_bytes());
            }
        }
        b
    }

    /// Handles one control command; returns (response type, payload).
    fn command(&mut self, req: &[u8], mem: &GuestMemory) -> (u32, Vec<u8>) {
        let Some(kind) = u32_at(req, 0) else {
            return (ERR_UNSPEC, Vec::new());
        };
        let body = &req[HEADER.min(req.len())..];
        let ctx = u32_at(req, 16).unwrap_or(0);
        let r = match kind {
            GET_DISPLAY_INFO => return (OK_DISPLAY_INFO, self.display_info()),
            GET_CAPSET_INFO => {
                let index = u32_at(body, 0).unwrap_or(u32::MAX) as usize;
                let mut info = vec![0u8; 16];
                if let Some(&(id, ver, size)) = self.capsets.get(index) {
                    info[0..4].copy_from_slice(&id.to_le_bytes());
                    info[4..8].copy_from_slice(&ver.to_le_bytes());
                    info[8..12].copy_from_slice(&size.to_le_bytes());
                }
                return (OK_CAPSET_INFO, info);
            }
            GET_CAPSET => {
                let (id, ver) = (u32_at(body, 0).unwrap_or(0), u32_at(body, 4).unwrap_or(0));
                return match self.capset(id, ver) {
                    Some(data) => (OK_CAPSET, data),
                    None => (ERR_INVALID_PARAMETER, Vec::new()),
                };
            }
            CTX_CREATE
            | CTX_DESTROY
            | CTX_ATTACH_RESOURCE
            | CTX_DETACH_RESOURCE
            | RESOURCE_CREATE_3D
            | TRANSFER_TO_HOST_3D
            | TRANSFER_FROM_HOST_3D
            | SUBMIT_3D => self.command_3d(kind, ctx, body),
            RESOURCE_CREATE_2D => self.create_2d(body),
            RESOURCE_UNREF => u32_at(body, 0)
                .map(|id| {
                    if self.scanout.is_some_and(|(r, _)| r == id) {
                        self.scanout = None;
                    }
                    let res = self.resources.remove(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
                    #[cfg(target_os = "linux")]
                    if res.is_3d {
                        self.virgl()?.resource_unref(id);
                    }
                    let _ = res;
                    Ok(())
                })
                .unwrap_or(Err(ERR_INVALID_PARAMETER)),
            SET_SCANOUT => self.set_scanout(body),
            RESOURCE_FLUSH => self.flush(body),
            TRANSFER_TO_HOST_2D => self.transfer(body, mem),
            RESOURCE_ATTACH_BACKING => self.attach(body, mem),
            RESOURCE_DETACH_BACKING => {
                let id = u32_at(body, 0).unwrap_or(0);
                match self.resources.get_mut(&id) {
                    Some(r) => {
                        r.backing.clear();
                        #[cfg(target_os = "linux")]
                        if r.is_3d {
                            if let Some(v) = &self.virgl {
                                v.detach_backing(id);
                            }
                        }
                        Ok(())
                    }
                    None => Err(ERR_INVALID_RESOURCE_ID),
                }
            }
            _ => Err(ERR_UNSPEC),
        };
        match r {
            Ok(()) => (OK_NODATA, Vec::new()),
            Err(e) => (e, Vec::new()),
        }
    }

    fn create_2d(&mut self, b: &[u8]) -> Result<(), u32> {
        let (id, format, w, h) = (
            u32_at(b, 0).ok_or(ERR_INVALID_PARAMETER)?,
            u32_at(b, 4).ok_or(ERR_INVALID_PARAMETER)?,
            u32_at(b, 8).ok_or(ERR_INVALID_PARAMETER)?,
            u32_at(b, 12).ok_or(ERR_INVALID_PARAMETER)?,
        );
        if id == 0 || w == 0 || h == 0 {
            return Err(ERR_INVALID_PARAMETER);
        }
        // B8G8R8A8, B8G8R8X8, A8R8G8B8, X8R8G8B8 are blue-first in memory
        // (as words, 0xAARRGGBB); R8G8B8A8, X8B8G8R8, A8B8G8R8, R8G8B8X8
        // are red-first.
        let rgb = match format {
            1 | 2 => false,
            3 | 4 => false,
            67 | 68 | 121 | 134 => true,
            _ => return Err(ERR_INVALID_PARAMETER),
        };
        let bytes = u64::from(w) * u64::from(h) * 4;
        if bytes > MAX_RESOURCE_BYTES {
            return Err(ERR_OUT_OF_MEMORY);
        }
        self.resources.insert(
            id,
            Resource {
                width: w,
                height: h,
                rgb,
                backing: Vec::new(),
                pixels: vec![0; bytes as usize],
                is_3d: false,
            },
        );
        Ok(())
    }

    fn capset(&self, id: u32, version: u32) -> Option<Vec<u8>> {
        let &(_, max_ver, size) = self.capsets.iter().find(|c| c.0 == id)?;
        if version > max_ver {
            return None;
        }
        #[cfg(target_os = "linux")]
        return self.virgl.as_ref().map(|v| v.fill_caps(id, version, size));
        #[cfg(not(target_os = "linux"))]
        {
            let _ = size;
            None
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn command_3d(&mut self, _kind: u32, _ctx: u32, _b: &[u8]) -> Result<(), u32> {
        Err(ERR_UNSPEC)
    }

    #[cfg(target_os = "linux")]
    fn command_3d(&mut self, kind: u32, ctx: u32, b: &[u8]) -> Result<(), u32> {
        use super::virgl::{CreateArgs, TransferArgs, VirglBox};
        let v = self.virgl()?;
        let arg = |i: usize| u32_at(b, i * 4).ok_or(ERR_INVALID_PARAMETER);
        match kind {
            CTX_CREATE => {
                let nlen = (arg(0)? as usize).min(64);
                let name = b.get(8..8 + nlen).unwrap_or_default().to_vec();
                if v.context_create(ctx, name) != 0 {
                    return Err(ERR_UNSPEC);
                }
            }
            CTX_DESTROY => v.context_destroy(ctx),
            CTX_ATTACH_RESOURCE | CTX_DETACH_RESOURCE => {
                let id = arg(0)?;
                // Only 3D resources live in the renderer.
                if self.resources.get(&id).is_some_and(|r| r.is_3d) {
                    v.attach_resource(ctx, id, kind == CTX_ATTACH_RESOURCE);
                }
            }
            RESOURCE_CREATE_3D => {
                let a = CreateArgs {
                    handle: arg(0)?,
                    target: arg(1)?,
                    format: arg(2)?,
                    bind: arg(3)?,
                    width: arg(4)?,
                    height: arg(5)?,
                    depth: arg(6)?,
                    array_size: arg(7)?,
                    last_level: arg(8)?,
                    nr_samples: arg(9)?,
                    flags: arg(10)?,
                };
                if a.handle == 0 || self.resources.contains_key(&a.handle) {
                    return Err(ERR_INVALID_RESOURCE_ID);
                }
                if v.resource_create(a) != 0 {
                    return Err(ERR_UNSPEC);
                }
                let rgb = matches!(a.format, 67 | 68 | 121 | 134);
                self.resources.insert(
                    a.handle,
                    Resource {
                        width: a.width,
                        height: a.height,
                        rgb,
                        backing: Vec::new(),
                        pixels: Vec::new(),
                        is_3d: true,
                    },
                );
            }
            TRANSFER_TO_HOST_3D | TRANSFER_FROM_HOST_3D => {
                let area = VirglBox {
                    x: arg(0)?,
                    y: arg(1)?,
                    z: arg(2)?,
                    w: arg(3)?,
                    h: arg(4)?,
                    d: arg(5)?,
                };
                let t = TransferArgs {
                    area,
                    offset: u64_at(b, 24).ok_or(ERR_INVALID_PARAMETER)?,
                    handle: arg(8)?,
                    level: arg(9)?,
                    stride: arg(10)?,
                    layer_stride: arg(11)?,
                    ctx,
                };
                if !self.resources.get(&t.handle).is_some_and(|r| r.is_3d) {
                    return Err(ERR_INVALID_RESOURCE_ID);
                }
                if v.transfer(t, kind == TRANSFER_TO_HOST_3D) != 0 {
                    return Err(ERR_INVALID_PARAMETER);
                }
            }
            SUBMIT_3D => {
                let size = arg(0)? as usize;
                let cmds = b.get(8..8 + size).ok_or(ERR_INVALID_PARAMETER)?.to_vec();
                if v.submit(ctx, cmds) != 0 {
                    return Err(ERR_INVALID_PARAMETER);
                }
            }
            _ => return Err(ERR_UNSPEC),
        }
        Ok(())
    }

    /// Reads (part of) a 3D resource back into its host copy.
    fn read_back(&mut self, id: u32, area: Option<Rect>) {
        #[cfg(target_os = "linux")]
        {
            let Some(v) = &self.virgl else { return };
            let Some(res) = self.resources.get_mut(&id) else {
                return;
            };
            if !res.is_3d {
                return;
            }
            let bytes = res.width as usize * res.height as usize * 4;
            if res.pixels.len() != bytes {
                if bytes as u64 > MAX_RESOURCE_BYTES {
                    return;
                }
                res.pixels = vec![0; bytes];
            }
            let a = area.unwrap_or(Rect {
                x: 0,
                y: 0,
                w: res.width,
                h: res.height,
            });
            let x1 = a.x.saturating_add(a.w).min(res.width);
            let y1 = a.y.saturating_add(a.h).min(res.height);
            if a.x >= x1 || a.y >= y1 {
                return;
            }
            let area = super::virgl::VirglBox {
                x: a.x,
                y: a.y,
                z: 0,
                w: x1 - a.x,
                h: y1 - a.y,
                d: 1,
            };
            let Some(mut data) = v.read_pixels(id, area) else {
                return;
            };
            if res.rgb {
                for p in data.chunks_exact_mut(4) {
                    p.swap(0, 2);
                }
            }
            let row = area.w as usize * 4;
            for (i, src) in data.chunks_exact(row).enumerate() {
                let dst = ((area.y as usize + i) * res.width as usize + area.x as usize) * 4;
                res.pixels[dst..dst + row].copy_from_slice(src);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (id, area);
    }

    fn attach(&mut self, b: &[u8], mem: &GuestMemory) -> Result<(), u32> {
        let _ = mem;
        let id = u32_at(b, 0).ok_or(ERR_INVALID_PARAMETER)?;
        let n = u32_at(b, 4).ok_or(ERR_INVALID_PARAMETER)? as usize;
        let res = self.resources.get_mut(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        let mut backing = Vec::with_capacity(n.min(1 << 16));
        for i in 0..n {
            let at = 8 + 16 * i;
            let addr = u64_at(b, at).ok_or(ERR_INVALID_PARAMETER)?;
            let len = u32_at(b, at + 8).ok_or(ERR_INVALID_PARAMETER)?;
            backing.push((addr, len));
        }
        #[cfg(target_os = "linux")]
        if res.is_3d {
            let pieces = backing
                .iter()
                .map(|&(addr, len)| {
                    mem.host_ptr(addr, len as usize)
                        .map(|p| (p, len as usize))
                        .ok_or(ERR_INVALID_PARAMETER)
                })
                .collect::<Result<Vec<_>, u32>>()?;
            if let Some(v) = &self.virgl {
                if v.attach_backing(id, pieces) != 0 {
                    return Err(ERR_UNSPEC);
                }
            }
        }
        res.backing = backing;
        Ok(())
    }

    fn set_scanout(&mut self, b: &[u8]) -> Result<(), u32> {
        let rect = rect_at(b, 0).ok_or(ERR_INVALID_PARAMETER)?;
        let scanout = u32_at(b, 16).ok_or(ERR_INVALID_PARAMETER)?;
        let id = u32_at(b, 20).ok_or(ERR_INVALID_PARAMETER)?;
        if scanout != 0 {
            return Err(ERR_INVALID_SCANOUT_ID);
        }
        if id == 0 {
            // Display off.
            self.scanout = None;
            self.display.set_mode(Mode::default());
            return Ok(());
        }
        let res = self.resources.get(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        if rect.w == 0
            || rect.h == 0
            || rect.x.saturating_add(rect.w) > res.width
            || rect.y.saturating_add(rect.h) > res.height
        {
            return Err(ERR_INVALID_PARAMETER);
        }
        self.scanout = Some((id, rect));
        self.read_back(id, Some(rect));
        self.present(None);
        Ok(())
    }

    fn transfer(&mut self, b: &[u8], mem: &GuestMemory) -> Result<(), u32> {
        let rect = rect_at(b, 0).ok_or(ERR_INVALID_PARAMETER)?;
        let offset = u64_at(b, 16).ok_or(ERR_INVALID_PARAMETER)?;
        let id = u32_at(b, 24).ok_or(ERR_INVALID_PARAMETER)?;
        let res = self.resources.get_mut(&id).ok_or(ERR_INVALID_RESOURCE_ID)?;
        if rect.x.saturating_add(rect.w) > res.width || rect.y.saturating_add(rect.h) > res.height {
            return Err(ERR_INVALID_PARAMETER);
        }
        let stride = u64::from(res.width) * 4;
        let row = rect.w as usize * 4;
        let mut buf = vec![0u8; row];
        for y in 0..rect.h {
            // Offset of this row within the guest's (linear) backing.
            let src = offset + u64::from(y) * stride;
            read_backing(&res.backing, mem, src, &mut buf);
            if res.rgb {
                for p in buf.chunks_exact_mut(4) {
                    p.swap(0, 2);
                }
            }
            let dst = ((rect.y + y) as usize * res.width as usize + rect.x as usize) * 4;
            res.pixels[dst..dst + row].copy_from_slice(&buf);
        }
        Ok(())
    }

    fn flush(&mut self, b: &[u8]) -> Result<(), u32> {
        let rect = rect_at(b, 0).ok_or(ERR_INVALID_PARAMETER)?;
        let id = u32_at(b, 16).ok_or(ERR_INVALID_PARAMETER)?;
        if !self.resources.contains_key(&id) {
            return Err(ERR_INVALID_RESOURCE_ID);
        }
        if self.scanout.is_some_and(|(r, _)| r == id) {
            self.read_back(id, Some(rect));
            self.present(Some(rect));
        }
        Ok(())
    }

    /// Copies (part of) the scanout to the display, cursor on top.
    fn present(&mut self, area: Option<Rect>) {
        let Some((id, view)) = self.scanout else {
            return;
        };
        let Some(res) = self.resources.get(&id) else {
            return;
        };
        if res.pixels.len() < res.width as usize * res.height as usize * 4 {
            return; // a 3D resource not read back
        }
        let stride = view.w * 4;
        if u64::from(stride) * u64::from(view.h) > self.display.vram.size() as u64 {
            return; // larger than the display buffer
        }
        // The area in scanout coordinates, clipped.
        let a = area.unwrap_or(Rect {
            x: view.x,
            y: view.y,
            w: view.w,
            h: view.h,
        });
        let x0 = a.x.max(view.x);
        let y0 = a.y.max(view.y);
        let x1 = (a.x.saturating_add(a.w)).min(view.x + view.w);
        let y1 = (a.y.saturating_add(a.h)).min(view.y + view.h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cursor = self.cursor.as_ref().and_then(|c| {
            let r = self.resources.get(&c.resource)?;
            Some((c, r))
        });
        let mut row = vec![0u8; ((x1 - x0) * 4) as usize];
        for y in y0..y1 {
            let src = ((y as usize * res.width as usize) + x0 as usize) * 4;
            let n = row.len();
            row.copy_from_slice(&res.pixels[src..src + n]);
            if let Some((c, cur)) = &cursor {
                blend_cursor_row(&mut row, x0, y, view, c, cur);
            }
            let dst = u64::from(y - view.y) * u64::from(stride) + u64::from(x0 - view.x) * 4;
            let _ = self.display.vram.write(dst, &row);
        }
        let mode = Mode {
            enabled: true,
            width: view.w,
            height: view.h,
            bits_per_pixel: 32,
            stride,
            offset: 0,
        };
        if self.display.mode() != mode {
            self.display.set_mode(mode);
        }
    }

    /// The area (scanout coordinates) the cursor covers.
    fn cursor_area(&self) -> Option<Rect> {
        let c = self.cursor.as_ref()?;
        let r = self.resources.get(&c.resource)?;
        let (vx, vy) = self.scanout.map(|(_, v)| (v.x, v.y)).unwrap_or((0, 0));
        let x = (i64::from(c.pos.0) - i64::from(c.hot.0)).max(0) as u32 + vx;
        let y = (i64::from(c.pos.1) - i64::from(c.hot.1)).max(0) as u32 + vy;
        Some(Rect {
            x,
            y,
            w: r.width,
            h: r.height,
        })
    }

    fn cursor_command(&mut self, req: &[u8]) {
        let (Some(kind), Some(scanout)) = (u32_at(req, 0), u32_at(req, HEADER)) else {
            return;
        };
        if scanout != 0 {
            return;
        }
        let x = u32_at(req, HEADER + 4).unwrap_or(0) as i32;
        let y = u32_at(req, HEADER + 8).unwrap_or(0) as i32;
        let old = self.cursor_area();
        match kind {
            UPDATE_CURSOR => {
                let id = u32_at(req, HEADER + 16).unwrap_or(0);
                let hx = u32_at(req, HEADER + 20).unwrap_or(0);
                let hy = u32_at(req, HEADER + 24).unwrap_or(0);
                self.read_back(id, None);
                self.cursor = (id != 0).then_some(Cursor {
                    resource: id,
                    hot: (hx, hy),
                    pos: (x, y),
                });
            }
            MOVE_CURSOR => {
                if let Some(c) = &mut self.cursor {
                    c.pos = (x, y);
                }
            }
            _ => return,
        }
        let new = self.cursor_area();
        for a in [old, new].into_iter().flatten() {
            self.present(Some(a));
        }
    }
}

/// Draws the cursor's pixels that fall on row `y` (from `x0`) over `row`.
fn blend_cursor_row(row: &mut [u8], x0: u32, y: u32, view: Rect, c: &Cursor, cur: &Resource) {
    let cx = i64::from(c.pos.0) - i64::from(c.hot.0) + i64::from(view.x);
    let cy = i64::from(c.pos.1) - i64::from(c.hot.1) + i64::from(view.y);
    let ry = i64::from(y) - cy;
    if ry < 0 || ry >= i64::from(cur.height) || cur.pixels.is_empty() {
        return;
    }
    let width = (row.len() / 4) as i64;
    for rx in 0..i64::from(cur.width) {
        let px = cx + rx - i64::from(x0);
        if px < 0 || px >= width {
            continue;
        }
        let s = ((ry * i64::from(cur.width) + rx) * 4) as usize;
        let alpha = u32::from(cur.pixels[s + 3]);
        if alpha == 0 {
            continue;
        }
        let d = (px * 4) as usize;
        for k in 0..3 {
            let src = u32::from(cur.pixels[s + k]);
            let dst = u32::from(row[d + k]);
            row[d + k] = ((src * alpha + dst * (255 - alpha)) / 255) as u8;
        }
    }
}

/// Reads `buf.len()` bytes at `offset` within a scatter list of guest
/// memory ranges.
fn read_backing(backing: &[(u64, u32)], mem: &GuestMemory, mut offset: u64, buf: &mut [u8]) {
    let mut done = 0;
    for &(addr, len) in backing {
        let len = u64::from(len);
        if offset >= len {
            offset -= len;
            continue;
        }
        let n = ((len - offset) as usize).min(buf.len() - done);
        if mem.read(addr + offset, &mut buf[done..done + n]).is_err() {
            buf[done..done + n].fill(0);
        }
        done += n;
        offset = 0;
        if done == buf.len() {
            return;
        }
    }
    buf[done..].fill(0);
}

impl VirtioDevice for VirtioGpu {
    fn device_type(&self) -> u32 {
        TYPE_GPU
    }

    fn features(&self) -> u64 {
        if self.capsets.is_empty() {
            F_VERSION_1
        } else {
            F_VERSION_1 | F_VIRGL
        }
    }

    fn queue_max_sizes(&self) -> Vec<u16> {
        vec![QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // events_read, events_clear, num_scanouts, num_capsets.
        let mut c = [0u8; 16];
        c[0..4].copy_from_slice(&self.events.to_le_bytes());
        c[8..12].copy_from_slice(&1u32.to_le_bytes());
        c[12..16].copy_from_slice(&(self.capsets.len() as u32).to_le_bytes());
        read_config_bytes(&c, offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        if offset == 4 && data.len() >= 4 {
            let clear = u32::from_le_bytes(data[..4].try_into().expect("4"));
            self.events &= !clear;
        }
    }

    fn process_queue(&mut self, index: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        let Some(queue) = queues.get_mut(index) else {
            return false;
        };
        let mut used = false;
        while let Some(chain) = queue.pop(mem) {
            let req = chain.read_all(mem, 1 << 20).unwrap_or_default();
            let written = if index == CURSOR_QUEUE {
                self.cursor_command(&req);
                0
            } else if index == CONTROL_QUEUE {
                let (kind, payload) = self.command(&req, mem);
                if u32_at(&req, 4).is_some_and(|f| f & FLAG_FENCE != 0) {
                    self.finish(u32_at(&req, 16).unwrap_or(0));
                }
                if std::env::var_os("INNKEEP_DEBUG_GPU").is_some() {
                    let words: Vec<String> = (HEADER..req.len().min(HEADER + 32))
                        .step_by(4)
                        .filter_map(|i| u32_at(&req, i))
                        .map(|v| v.to_string())
                        .collect();
                    eprintln!(
                        "[innkeep] gpu: {:#06x} -> {kind:#06x} ({} bytes) {}",
                        u32_at(&req, 0).unwrap_or(0),
                        req.len(),
                        words.join(" ")
                    );
                }
                let mut resp = vec![0u8; HEADER];
                resp[0..4].copy_from_slice(&kind.to_le_bytes());
                // Echo the fence: commands complete in order, at once.
                if let Some(flags) = u32_at(&req, 4).filter(|f| f & FLAG_FENCE != 0) {
                    resp[4..8].copy_from_slice(&flags.to_le_bytes());
                    resp[8..24].copy_from_slice(&req[8..24]);
                }
                resp.extend(payload);
                chain.write_all(mem, &resp)
            } else {
                0
            };
            queue.add_used(mem, chain.head, written as u32);
            used = true;
        }
        used
    }

    fn reset(&mut self) {
        self.resources.clear();
        self.scanout = None;
        self.cursor = None;
        self.events = 0;
        self.display.set_mode(Mode::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(kind: u32, body: &[u32]) -> Vec<u8> {
        let mut b = vec![0u8; HEADER];
        b[0..4].copy_from_slice(&kind.to_le_bytes());
        for v in body {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b
    }

    #[test]
    fn draws_resources_to_the_display_and_follows_resizes() {
        let mem = GuestMemory::new(4 << 20).unwrap();
        let display = Display::new(16 << 20).unwrap();
        let mut gpu = VirtioGpu::new(display.clone());
        let (k, info) = gpu.command(&cmd(GET_DISPLAY_INFO, &[]), &mem);
        assert_eq!(k, OK_DISPLAY_INFO);
        assert_eq!(u32_at(&info, 8), Some(1280));
        // A 4x2 B8G8R8X8 resource, backed by two scattered pieces.
        assert_eq!(
            gpu.command(&cmd(RESOURCE_CREATE_2D, &[1, 2, 4, 2]), &mem).0,
            OK_NODATA
        );
        let pixels: Vec<u8> = (0..8u32)
            .flat_map(|i| (0x10_0000 * i + i).to_le_bytes())
            .collect();
        mem.write(0x10000, &pixels[..12]).unwrap();
        mem.write(0x20000, &pixels[12..]).unwrap();
        let attach = cmd(
            RESOURCE_ATTACH_BACKING,
            &[1, 2, 0x10000, 0, 12, 0, 0x20000, 0, 20, 0],
        );
        assert_eq!(gpu.command(&attach, &mem).0, OK_NODATA);
        assert_eq!(
            gpu.command(&cmd(TRANSFER_TO_HOST_2D, &[0, 0, 4, 2, 0, 0, 1, 0]), &mem)
                .0,
            OK_NODATA
        );
        assert!(display.snapshot().is_none());
        assert_eq!(
            gpu.command(&cmd(SET_SCANOUT, &[0, 0, 4, 2, 0, 1]), &mem).0,
            OK_NODATA
        );
        let f = display.snapshot().unwrap();
        assert_eq!((f.width, f.height), (4, 2));
        assert_eq!(f.pixels[5], 0x50_0005);
        // Errors.
        assert_eq!(
            gpu.command(&cmd(SET_SCANOUT, &[0, 0, 4, 2, 1, 1]), &mem).0,
            ERR_INVALID_SCANOUT_ID
        );
        assert_eq!(
            gpu.command(&cmd(RESOURCE_FLUSH, &[0, 0, 4, 2, 9, 0]), &mem)
                .0,
            ERR_INVALID_RESOURCE_ID
        );
        // A resize request raises the display event and the new mode.
        assert!(!gpu.take_resize());
        display.request_size(1920, 1080);
        assert!(gpu.take_resize());
        let mut ev = [0u8; 4];
        gpu.read_config(0, &mut ev);
        assert_eq!(u32::from_le_bytes(ev), EVENT_DISPLAY);
        gpu.write_config(4, &EVENT_DISPLAY.to_le_bytes());
        gpu.read_config(0, &mut ev);
        assert_eq!(u32::from_le_bytes(ev), 0);
        let (_, info) = gpu.command(&cmd(GET_DISPLAY_INFO, &[]), &mem);
        assert_eq!(
            (u32_at(&info, 8), u32_at(&info, 12)),
            (Some(1920), Some(1080))
        );
    }

    #[test]
    fn cursor_is_drawn_over_the_picture() {
        let mem = GuestMemory::new(4 << 20).unwrap();
        let display = Display::new(16 << 20).unwrap();
        let mut gpu = VirtioGpu::new(display.clone());
        gpu.command(&cmd(RESOURCE_CREATE_2D, &[1, 2, 8, 8]), &mem);
        gpu.command(&cmd(SET_SCANOUT, &[0, 0, 8, 8, 0, 1]), &mem);
        // A 2x2 opaque white cursor (B8G8R8A8).
        gpu.command(&cmd(RESOURCE_CREATE_2D, &[2, 1, 2, 2]), &mem);
        mem.write(0x30000, &[0xFF; 16]).unwrap();
        gpu.command(
            &cmd(RESOURCE_ATTACH_BACKING, &[2, 1, 0x30000, 0, 16, 0]),
            &mem,
        );
        gpu.command(&cmd(TRANSFER_TO_HOST_2D, &[0, 0, 2, 2, 0, 0, 2, 0]), &mem);
        let mut upd = cmd(UPDATE_CURSOR, &[0, 3, 4, 0, 2, 0, 0, 0]);
        gpu.cursor_command(&upd);
        let f = display.snapshot().unwrap();
        assert_eq!(f.pixels[4 * 8 + 3], 0xFF_FFFF);
        assert_eq!(f.pixels[0], 0);
        // Moving it repaints the old spot.
        upd = cmd(MOVE_CURSOR, &[0, 0, 0, 0]);
        gpu.cursor_command(&upd);
        let f = display.snapshot().unwrap();
        assert_eq!(f.pixels[4 * 8 + 3], 0);
        assert_eq!(f.pixels[0], 0xFF_FFFF);
    }
}
