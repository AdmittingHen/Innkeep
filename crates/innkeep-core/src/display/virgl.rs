// SPDX-License-Identifier: GPL-2.0-or-later
//! 3D for virtio-gpu through virglrenderer (the renderer QEMU and crosvm
//! use): the guest's Mesa sends Gallium commands, virglrenderer runs them
//! with the host's OpenGL.
//!
//! The library is loaded when a VM asks for 3D, so building Innkeep needs
//! no GL libraries. GL contexts belong to one thread, so every call runs
//! on a renderer thread of its own.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

/// Capability sets: VIRGL and VIRGL2.
pub const CAPSET_VIRGL: u32 = 1;
pub const CAPSET_VIRGL2: u32 = 2;

const USE_EGL: c_int = 1;
const USE_SURFACELESS: c_int = 1 << 3;

/// The last fence virglrenderer reported done.
static LAST_FENCE: AtomicU32 = AtomicU32::new(0);

extern "C" fn write_fence(_cookie: *mut c_void, fence: u32) {
    LAST_FENCE.store(fence, Ordering::SeqCst);
}

extern "C" fn log(_level: c_int, message: *const c_char, _user: *mut c_void) {
    if message.is_null() {
        return;
    }
    // SAFETY: virglrenderer passes a NUL-terminated message.
    let m = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    eprint!("[innkeep] virgl: {m}");
    if !m.ends_with('\n') {
        eprintln!();
    }
}

#[repr(C)]
struct Callbacks {
    version: c_int,
    write_fence: extern "C" fn(*mut c_void, u32),
    create_gl_context: *const c_void,
    destroy_gl_context: *const c_void,
    make_current: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CreateArgs {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VirglBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

/// A transfer between a resource and its guest backing.
#[derive(Clone, Copy, Debug, Default)]
pub struct TransferArgs {
    pub handle: u32,
    pub ctx: u32,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
    pub area: VirglBox,
    pub offset: u64,
}

type Iov = libc::iovec;

struct Lib {
    _handle: *mut c_void,
    init: unsafe extern "C" fn(*mut c_void, c_int, *mut Callbacks) -> c_int,
    poll: unsafe extern "C" fn(),
    get_cap_set: unsafe extern "C" fn(u32, *mut u32, *mut u32),
    fill_caps: unsafe extern "C" fn(u32, u32, *mut c_void),
    context_create: unsafe extern "C" fn(u32, u32, *const c_char) -> c_int,
    context_destroy: unsafe extern "C" fn(u32),
    ctx_attach_resource: unsafe extern "C" fn(c_int, c_int),
    ctx_detach_resource: unsafe extern "C" fn(c_int, c_int),
    resource_create: unsafe extern "C" fn(*mut CreateArgs, *mut Iov, u32) -> c_int,
    resource_unref: unsafe extern "C" fn(u32),
    attach_iov: unsafe extern "C" fn(c_int, *mut Iov, c_int) -> c_int,
    detach_iov: unsafe extern "C" fn(c_int, *mut *mut Iov, *mut c_int),
    submit_cmd: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int,
    #[allow(clippy::type_complexity)]
    transfer_write_iov: unsafe extern "C" fn(
        u32,
        u32,
        c_int,
        u32,
        u32,
        *mut VirglBox,
        u64,
        *mut Iov,
        c_int,
    ) -> c_int,
    #[allow(clippy::type_complexity)]
    transfer_read_iov:
        unsafe extern "C" fn(u32, u32, u32, u32, u32, *mut VirglBox, u64, *mut Iov, c_int) -> c_int,
    create_fence: unsafe extern "C" fn(c_int, u32) -> c_int,
}

impl Lib {
    // Each symbol is cast to its field's type, declared above.
    #[allow(clippy::missing_transmute_annotations)]
    fn load() -> Result<Self, String> {
        let mut handle = std::ptr::null_mut();
        for name in [c"libvirglrenderer.so.1", c"libvirglrenderer.so"] {
            // SAFETY: dlopen with a valid C string.
            handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return Err("3D needs virglrenderer (e.g. apt install libvirglrenderer1, dnf install virglrenderer)".into());
        }
        macro_rules! sym {
            ($name:literal) => {{
                let n = concat!($name, "\0");
                // SAFETY: looking a symbol up in a library we opened.
                let p = unsafe { libc::dlsym(handle, n.as_ptr().cast()) };
                if p.is_null() {
                    return Err(format!("virglrenderer has no {}", $name));
                }
                // SAFETY: the symbol has the signature of the field it fills
                // (from virglrenderer.h).
                unsafe { std::mem::transmute::<*mut c_void, _>(p) }
            }};
        }
        Ok(Self {
            _handle: handle,
            init: sym!("virgl_renderer_init"),
            poll: sym!("virgl_renderer_poll"),
            get_cap_set: sym!("virgl_renderer_get_cap_set"),
            fill_caps: sym!("virgl_renderer_fill_caps"),
            context_create: sym!("virgl_renderer_context_create"),
            context_destroy: sym!("virgl_renderer_context_destroy"),
            ctx_attach_resource: sym!("virgl_renderer_ctx_attach_resource"),
            ctx_detach_resource: sym!("virgl_renderer_ctx_detach_resource"),
            resource_create: sym!("virgl_renderer_resource_create"),
            resource_unref: sym!("virgl_renderer_resource_unref"),
            attach_iov: sym!("virgl_renderer_resource_attach_iov"),
            detach_iov: sym!("virgl_renderer_resource_detach_iov"),
            submit_cmd: sym!("virgl_renderer_submit_cmd"),
            transfer_write_iov: sym!("virgl_renderer_transfer_write_iov"),
            transfer_read_iov: sym!("virgl_renderer_transfer_read_iov"),
            create_fence: sym!("virgl_renderer_create_fence"),
        })
    }
}

/// State living on the renderer thread.
struct Renderer {
    lib: Lib,
    fence: u32,
}

impl Renderer {
    fn detach(&mut self, handle: u32) {
        let mut iov: *mut Iov = std::ptr::null_mut();
        let mut n: c_int = 0;
        // SAFETY: virglrenderer hands back the array we attached.
        unsafe { (self.lib.detach_iov)(handle as c_int, &mut iov, &mut n) };
        if !iov.is_null() && n > 0 {
            // SAFETY: the array came from Box<[Iov]> in `attach`.
            drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(iov, n as usize)) });
        }
    }
}

type Job = Box<dyn FnOnce(&mut Renderer) + Send>;

/// A handle to the renderer thread.
pub struct Virgl {
    jobs: Sender<Job>,
}

impl Virgl {
    /// Loads virglrenderer and starts it (EGL, no window: it renders
    /// offscreen and we read pictures back).
    pub fn start() -> Result<Self, String> {
        let (jobs, rx) = mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("virgl".into())
            .spawn(move || {
                let lib = match Lib::load() {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                // Its messages go to our log.
                // SAFETY: looking up an optional symbol.
                let set_log =
                    unsafe { libc::dlsym(lib._handle, c"virgl_set_log_callback".as_ptr()) };
                if !set_log.is_null() {
                    type SetLog = unsafe extern "C" fn(
                        extern "C" fn(c_int, *const c_char, *mut c_void),
                        *mut c_void,
                        *const c_void,
                    );
                    // SAFETY: the signature from virglrenderer.h.
                    unsafe {
                        std::mem::transmute::<*mut c_void, SetLog>(set_log)(
                            log,
                            std::ptr::null_mut(),
                            std::ptr::null(),
                        )
                    };
                }
                // virglrenderer keeps the callbacks for as long as it runs.
                let cb: &'static mut Callbacks = Box::leak(Box::new(Callbacks {
                    version: 1,
                    write_fence,
                    create_gl_context: std::ptr::null(),
                    destroy_gl_context: std::ptr::null(),
                    make_current: std::ptr::null(),
                }));
                // virglrenderer insists on a cookie (passed back to the
                // callbacks, which don't use it).
                static COOKIE: u8 = 0;
                let cookie = std::ptr::addr_of!(COOKIE) as *mut c_void;
                // SAFETY: valid callbacks; EGL without a window.
                let r = unsafe { (lib.init)(cookie, USE_EGL | USE_SURFACELESS, cb) };
                if r != 0 {
                    let _ = ready_tx.send(Err(format!(
                        "virglrenderer could not start ({r}): the host needs working OpenGL (EGL)"
                    )));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                let mut renderer = Renderer { lib, fence: 0 };
                while let Ok(job) = rx.recv() {
                    job(&mut renderer);
                }
            })
            .map_err(|e| e.to_string())?;
        ready_rx
            .recv()
            .map_err(|_| "the 3D renderer thread stopped".to_string())??;
        Ok(Self { jobs })
    }

    fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Renderer) -> R + Send + 'static,
    ) -> Option<R> {
        let (tx, rx) = mpsc::channel();
        self.jobs
            .send(Box::new(move |r| {
                let _ = tx.send(f(r));
            }))
            .ok()?;
        rx.recv().ok()
    }

    /// (id, max version, max size) of each capability set offered.
    pub fn capsets(&self) -> Vec<(u32, u32, u32)> {
        self.call(|r| {
            [CAPSET_VIRGL, CAPSET_VIRGL2]
                .into_iter()
                .filter_map(|id| {
                    let (mut ver, mut size) = (0u32, 0u32);
                    // SAFETY: two valid out pointers.
                    unsafe { (r.lib.get_cap_set)(id, &mut ver, &mut size) };
                    (ver > 0 && size > 0).then_some((id, ver, size))
                })
                .collect()
        })
        .unwrap_or_default()
    }

    pub fn fill_caps(&self, id: u32, version: u32, size: u32) -> Vec<u8> {
        self.call(move |r| {
            let mut buf = vec![0u8; size as usize];
            // SAFETY: `buf` is the size virglrenderer said this set has.
            unsafe { (r.lib.fill_caps)(id, version, buf.as_mut_ptr().cast()) };
            buf
        })
        .unwrap_or_default()
    }

    pub fn context_create(&self, ctx: u32, name: Vec<u8>) -> i32 {
        self.call(move |r| {
            let mut name = name;
            name.retain(|&b| b != 0);
            let len = name.len() as u32;
            name.push(0);
            let cname = CStr::from_bytes_with_nul(&name).expect("one NUL");
            // SAFETY: a NUL-terminated name of `len` bytes.
            unsafe { (r.lib.context_create)(ctx, len, cname.as_ptr()) }
        })
        .unwrap_or(-1)
    }

    pub fn context_destroy(&self, ctx: u32) {
        // SAFETY: plain value arguments.
        self.call(move |r| unsafe { (r.lib.context_destroy)(ctx) });
    }

    pub fn attach_resource(&self, ctx: u32, res: u32, attach: bool) {
        self.call(move |r| {
            // SAFETY: plain value arguments.
            unsafe {
                if attach {
                    (r.lib.ctx_attach_resource)(ctx as c_int, res as c_int)
                } else {
                    (r.lib.ctx_detach_resource)(ctx as c_int, res as c_int)
                }
            }
        });
    }

    pub fn resource_create(&self, args: CreateArgs) -> i32 {
        self.call(move |r| {
            let mut a = args;
            // SAFETY: valid args, no backing yet.
            unsafe { (r.lib.resource_create)(&mut a, std::ptr::null_mut(), 0) }
        })
        .unwrap_or(-1)
    }

    /// Gives a resource its guest backing: (host address, length) pieces
    /// of guest RAM, which outlives the renderer.
    pub fn attach_backing(&self, handle: u32, pieces: Vec<(u64, usize)>) -> i32 {
        self.call(move |r| {
            r.detach(handle);
            let iov: Box<[Iov]> = pieces
                .iter()
                .map(|&(base, len)| Iov {
                    iov_base: base as *mut c_void,
                    iov_len: len,
                })
                .collect();
            let n = iov.len() as c_int;
            let p = Box::into_raw(iov) as *mut Iov;
            // SAFETY: virglrenderer keeps the array until detach, which
            // hands it back to be freed.
            let rc = unsafe { (r.lib.attach_iov)(handle as c_int, p, n) };
            if rc != 0 {
                // SAFETY: not taken; ours to free.
                drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, n as usize)) });
            }
            rc
        })
        .unwrap_or(-1)
    }

    pub fn detach_backing(&self, handle: u32) {
        self.call(move |r| r.detach(handle));
    }

    pub fn resource_unref(&self, handle: u32) {
        self.call(move |r| {
            r.detach(handle);
            // SAFETY: plain value argument.
            unsafe { (r.lib.resource_unref)(handle) }
        });
    }

    pub fn submit(&self, ctx: u32, cmds: Vec<u8>) -> i32 {
        self.call(move |r| {
            let mut words: Vec<u32> = cmds
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes(c.try_into().expect("4")))
                .collect();
            let n = words.len() as c_int;
            // SAFETY: `n` dwords.
            unsafe { (r.lib.submit_cmd)(words.as_mut_ptr().cast(), ctx as c_int, n) }
        })
        .unwrap_or(-1)
    }

    /// Between a resource and its attached guest backing.
    pub fn transfer(&self, t: TransferArgs, to_host: bool) -> i32 {
        self.call(move |r| {
            let mut area = t.area;
            // SAFETY: a null iov means the attached backing.
            unsafe {
                if to_host {
                    (r.lib.transfer_write_iov)(
                        t.handle,
                        t.ctx,
                        t.level as c_int,
                        t.stride,
                        t.layer_stride,
                        &mut area,
                        t.offset,
                        std::ptr::null_mut(),
                        0,
                    )
                } else {
                    (r.lib.transfer_read_iov)(
                        t.handle,
                        t.ctx,
                        t.level,
                        t.stride,
                        t.layer_stride,
                        &mut area,
                        t.offset,
                        std::ptr::null_mut(),
                        0,
                    )
                }
            }
        })
        .unwrap_or(-1)
    }

    /// Reads `area` of a 2D resource back as packed rows (4 bytes a pixel).
    pub fn read_pixels(&self, handle: u32, area: VirglBox) -> Option<Vec<u8>> {
        self.call(move |r| {
            let mut buf = vec![0u8; area.w as usize * area.h as usize * 4];
            let mut iov = Iov {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            let mut b = area;
            // SAFETY: one iovec over `buf`.
            let rc = unsafe {
                (r.lib.transfer_read_iov)(handle, 0, 0, area.w * 4, 0, &mut b, 0, &mut iov, 1)
            };
            (rc == 0).then_some(buf)
        })
        .flatten()
    }

    /// Waits until the GPU has finished everything submitted so far.
    pub fn finish(&self, ctx: u32) {
        self.call(move |r| {
            r.fence = r.fence.wrapping_add(1).max(1);
            let id = r.fence;
            // SAFETY: plain value arguments.
            unsafe { (r.lib.create_fence)(id as c_int, ctx) };
            let start = Instant::now();
            loop {
                // SAFETY: no arguments.
                unsafe { (r.lib.poll)() };
                let done = LAST_FENCE.load(Ordering::SeqCst);
                if done.wrapping_sub(id) as i32 >= 0 || start.elapsed() > Duration::from_secs(10) {
                    break;
                }
                std::thread::sleep(Duration::from_micros(100));
            }
        });
    }
}

/// Builds virgl command streams (the Gallium protocol Mesa's virgl driver
/// speaks), for tests on both sides.
pub mod cmd {
    pub const CREATE_OBJECT: u32 = 1;
    pub const SET_FRAMEBUFFER_STATE: u32 = 5;
    pub const CLEAR: u32 = 7;
    pub const SET_SUB_CTX: u32 = 28;
    pub const CREATE_SUB_CTX: u32 = 29;
    pub const OBJECT_SURFACE: u32 = 8;
    pub const CLEAR_COLOR0: u32 = 1 << 2;
    pub const FORMAT_B8G8R8X8: u32 = 2;

    pub fn header(cmd: u32, object: u32, len: u32) -> u32 {
        cmd | (object << 8) | (len << 16)
    }

    /// Clears resource `res` (a 2D render target) to a colour.
    pub fn clear_to(res: u32, rgba: [f32; 4]) -> Vec<u32> {
        let mut c = vec![
            header(CREATE_SUB_CTX, 0, 1),
            1,
            header(SET_SUB_CTX, 0, 1),
            1,
            header(CREATE_OBJECT, OBJECT_SURFACE, 5),
            1,
            res,
            FORMAT_B8G8R8X8,
            0,
            0,
            header(SET_FRAMEBUFFER_STATE, 0, 3),
            1,
            0,
            1,
            header(CLEAR, 0, 8),
            CLEAR_COLOR0,
        ];
        c.extend(rgba.iter().map(|f| f.to_bits()));
        c.extend([0, 0, 0]); // depth (f64), stencil
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs virglrenderer and Mesa on the host; skipped without them.
    #[test]
    fn clears_a_render_target_on_the_host_gpu() {
        let v = match Virgl::start() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("skipped: {e}");
                return;
            }
        };
        let caps = v.capsets();
        assert!(!caps.is_empty(), "no capability sets");
        let (id, ver, size) = caps[0];
        assert_eq!(v.fill_caps(id, ver, size).len(), size as usize);
        assert_eq!(v.context_create(1, b"test".to_vec()), 0);
        let args = CreateArgs {
            handle: 7,
            target: 2, // PIPE_TEXTURE_2D
            format: cmd::FORMAT_B8G8R8X8,
            bind: 1 << 1, // render target
            width: 64,
            height: 64,
            depth: 1,
            array_size: 1,
            ..Default::default()
        };
        assert_eq!(v.resource_create(args), 0);
        v.attach_resource(1, 7, true);
        let stream: Vec<u8> = cmd::clear_to(7, [0.0, 1.0, 0.0, 1.0])
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        assert_eq!(v.submit(1, stream), 0);
        v.finish(1);
        let px = v
            .read_pixels(
                7,
                VirglBox {
                    x: 8,
                    y: 8,
                    z: 0,
                    w: 4,
                    h: 4,
                    d: 1,
                },
            )
            .expect("read back");
        assert_eq!(
            &px[..3],
            &[0, 255, 0],
            "blue, green, red of a cleared pixel"
        );
        v.resource_unref(7);
        v.context_destroy(1);
    }
}
