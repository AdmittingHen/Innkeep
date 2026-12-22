// SPDX-License-Identifier: GPL-2.0-or-later
//! A native window showing the VM's screen, with keyboard and mouse going
//! to the guest. Runs on the main thread (macOS requires it); the VM runs
//! on its own threads and the window just reads the display ~60 times a
//! second.
//!
//! The picture is scaled to fit the window, keeping its shape, with black
//! bars around it. Keys are sent as physical keys, so any host keyboard
//! layout works when the guest uses the same layout.

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::time::{Duration, Instant};

use innkeep_core::display::{Display, Frame};
use innkeep_core::input::Input;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Size shown before the guest turns the display on.
const BLANK: (u32, u32) = (640, 480);

/// Where the guest picture sits inside the window.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Placement {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// Fits a `src_w` x `src_h` picture into the window, keeping its shape.
fn place(src_w: u32, src_h: u32, win_w: u32, win_h: u32) -> Placement {
    if src_w == 0 || src_h == 0 || win_w == 0 || win_h == 0 {
        return Placement {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
    }
    // Compare src_w/src_h with win_w/win_h without floating point.
    let (width, height) =
        if u64::from(src_w) * u64::from(win_h) >= u64::from(src_h) * u64::from(win_w) {
            (
                win_w,
                ((u64::from(win_w) * u64::from(src_h)) / u64::from(src_w)).max(1) as u32,
            )
        } else {
            (
                ((u64::from(win_h) * u64::from(src_w)) / u64::from(src_h)).max(1) as u32,
                win_h,
            )
        };
    Placement {
        x: (win_w - width) / 2,
        y: (win_h - height) / 2,
        width,
        height,
    }
}

/// Draws `frame` into a `win_w` x `win_h` buffer (nearest-neighbour scaling).
fn draw(frame: &Frame, buf: &mut [u32], win_w: u32, win_h: u32) -> Placement {
    buf.fill(0);
    let p = place(frame.width, frame.height, win_w, win_h);
    if p.width == 0 {
        return p;
    }
    let xs: Vec<usize> = (0..p.width)
        .map(|x| (u64::from(x) * u64::from(frame.width) / u64::from(p.width)) as usize)
        .collect();
    for y in 0..p.height {
        let sy = (u64::from(y) * u64::from(frame.height) / u64::from(p.height)) as usize;
        let src = &frame.pixels[sy * frame.width as usize..][..frame.width as usize];
        let row = (p.y + y) as usize * win_w as usize + p.x as usize;
        for (dst, &sx) in buf[row..row + p.width as usize].iter_mut().zip(&xs) {
            *dst = src[sx];
        }
    }
    p
}

/// Maps a window position to a guest screen position, if it is on the picture.
fn to_guest(
    pos: PhysicalPosition<f64>,
    p: Placement,
    frame_w: u32,
    frame_h: u32,
) -> Option<(u32, u32)> {
    let (x, y) = (pos.x - f64::from(p.x), pos.y - f64::from(p.y));
    if p.width == 0 || x < 0.0 || y < 0.0 || x >= f64::from(p.width) || y >= f64::from(p.height) {
        return None;
    }
    Some((
        (x * f64::from(frame_w) / f64::from(p.width)) as u32,
        (y * f64::from(frame_h) / f64::from(p.height)) as u32,
    ))
}

/// The Linux key code for a physical key.
fn linux_key(code: KeyCode) -> Option<u16> {
    use KeyCode::*;
    Some(match code {
        Escape => 1,
        Digit1 => 2,
        Digit2 => 3,
        Digit3 => 4,
        Digit4 => 5,
        Digit5 => 6,
        Digit6 => 7,
        Digit7 => 8,
        Digit8 => 9,
        Digit9 => 10,
        Digit0 => 11,
        Minus => 12,
        Equal => 13,
        Backspace => 14,
        Tab => 15,
        KeyQ => 16,
        KeyW => 17,
        KeyE => 18,
        KeyR => 19,
        KeyT => 20,
        KeyY => 21,
        KeyU => 22,
        KeyI => 23,
        KeyO => 24,
        KeyP => 25,
        BracketLeft => 26,
        BracketRight => 27,
        Enter => 28,
        ControlLeft => 29,
        KeyA => 30,
        KeyS => 31,
        KeyD => 32,
        KeyF => 33,
        KeyG => 34,
        KeyH => 35,
        KeyJ => 36,
        KeyK => 37,
        KeyL => 38,
        Semicolon => 39,
        Quote => 40,
        Backquote => 41,
        ShiftLeft => 42,
        Backslash => 43,
        KeyZ => 44,
        KeyX => 45,
        KeyC => 46,
        KeyV => 47,
        KeyB => 48,
        KeyN => 49,
        KeyM => 50,
        Comma => 51,
        Period => 52,
        Slash => 53,
        ShiftRight => 54,
        NumpadMultiply => 55,
        AltLeft => 56,
        Space => 57,
        CapsLock => 58,
        F1 => 59,
        F2 => 60,
        F3 => 61,
        F4 => 62,
        F5 => 63,
        F6 => 64,
        F7 => 65,
        F8 => 66,
        F9 => 67,
        F10 => 68,
        NumLock => 69,
        ScrollLock => 70,
        Numpad7 => 71,
        Numpad8 => 72,
        Numpad9 => 73,
        NumpadSubtract => 74,
        Numpad4 => 75,
        Numpad5 => 76,
        Numpad6 => 77,
        NumpadAdd => 78,
        Numpad1 => 79,
        Numpad2 => 80,
        Numpad3 => 81,
        Numpad0 => 82,
        NumpadDecimal => 83,
        IntlBackslash => 86,
        F11 => 87,
        F12 => 88,
        NumpadEnter => 96,
        ControlRight => 97,
        NumpadDivide => 98,
        PrintScreen => 99,
        AltRight => 100,
        Home => 102,
        ArrowUp => 103,
        PageUp => 104,
        ArrowLeft => 105,
        ArrowRight => 106,
        End => 107,
        ArrowDown => 108,
        PageDown => 109,
        Insert => 110,
        Delete => 111,
        Pause => 119,
        SuperLeft => 125,
        SuperRight => 126,
        ContextMenu => 127,
        _ => return None,
    })
}

struct App {
    display: Display,
    input: Input,
    on_close: Box<dyn FnMut()>,
    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    /// Guest screen size last drawn, and where it was drawn.
    frame_size: (u32, u32),
    placement: Placement,
    buttons: u8,
    /// Last pointer position on the guest screen.
    last_pos: Option<(u32, u32)>,
    held: HashSet<u16>,
    next_frame: Instant,
    /// Asks the guest to change its screen size (through the guest agent).
    on_resize: Option<Box<dyn Fn(u32, u32)>>,
    /// The size the window last set itself to (to tell its own resizes
    /// from the user's).
    own_size: Option<(u32, u32)>,
    /// A user resize waiting to settle before the guest is asked.
    pending_resize: Option<((u32, u32), Instant)>,
}

/// How long the window size must stay put before the guest is asked to
/// match it (dragging a window edge resizes many times a second).
const RESIZE_SETTLE: Duration = Duration::from_millis(400);

impl App {
    fn current_frame(&self) -> Frame {
        self.display.snapshot().unwrap_or(Frame {
            width: BLANK.0,
            height: BLANK.1,
            pixels: vec![0; (BLANK.0 * BLANK.1) as usize],
        })
    }

    fn redraw(&mut self) {
        let frame = self.current_frame();
        let (Some(window), Some(surface)) = (&self.window, &mut self.surface) else {
            return;
        };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return;
        };
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buf) = surface.buffer_mut() else {
            return;
        };
        self.placement = draw(&frame, &mut buf, w.get(), h.get());
        self.frame_size = (frame.width, frame.height);
        let _ = buf.present();
    }

    fn release_all_keys(&mut self) {
        for key in self.held.drain() {
            self.input.key(key, false);
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let frame = self.current_frame();
        let attrs = Window::default_attributes()
            .with_title("Innkeep VM")
            .with_inner_size(LogicalSize::new(frame.width, frame.height));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Rc::new(w),
            Err(e) => {
                eprintln!("[innkeep] cannot open a window: {e}");
                event_loop.exit();
                return;
            }
        };
        let surface = softbuffer::Context::new(Rc::clone(&window))
            .and_then(|ctx| softbuffer::Surface::new(&ctx, Rc::clone(&window)));
        match surface {
            Ok(s) => self.surface = Some(s),
            Err(e) => {
                eprintln!("[innkeep] cannot draw in the window: {e}");
                event_loop.exit();
                return;
            }
        }
        self.frame_size = (frame.width, frame.height);
        self.window = Some(window);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.release_all_keys();
                (self.on_close)();
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(size) => {
                if let (Some(window), Some(_)) = (&self.window, &self.on_resize) {
                    let l = size.to_logical::<f64>(window.scale_factor());
                    let logical = (l.width.round() as u32, l.height.round() as u32);
                    if Some(logical) != self.own_size && logical != self.frame_size {
                        self.pending_resize = Some((logical, Instant::now() + RESIZE_SETTLE));
                    }
                }
            }
            WindowEvent::Focused(false) => self.release_all_keys(),
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    if let Some(key) = linux_key(code) {
                        let down = event.state == ElementState::Pressed;
                        if down {
                            self.held.insert(key);
                        } else {
                            self.held.remove(&key);
                        }
                        self.input.key(key, down);
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (fw, fh) = self.frame_size;
                if let Some((x, y)) = to_guest(position, self.placement, fw, fh) {
                    self.last_pos = Some((x, y));
                    self.input.pointer(x, y, fw, fh, self.buttons);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let bit = match button {
                    MouseButton::Left => 0x01,
                    MouseButton::Middle => 0x02,
                    MouseButton::Right => 0x04,
                    _ => return,
                };
                if state == ElementState::Pressed {
                    self.buttons |= bit;
                } else {
                    self.buttons &= !bit;
                }
                if let Some((x, y)) = self.last_pos {
                    let (fw, fh) = self.frame_size;
                    self.input.pointer(x, y, fw, fh, self.buttons);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let steps = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y.round() as i32,
                    MouseScrollDelta::PixelDelta(p) => (p.y / 40.0).round() as i32,
                };
                if steps != 0 {
                    self.input.wheel(steps);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if now >= self.next_frame {
            if let Some(window) = &self.window {
                // Follow the guest's resolution changes.
                let frame = self.current_frame();
                if (frame.width, frame.height) != self.frame_size {
                    self.own_size = Some((frame.width, frame.height));
                    let _ = window.request_inner_size(LogicalSize::new(frame.width, frame.height));
                }
                window.request_redraw();
            }
            self.next_frame = now + FRAME_INTERVAL;
        }
        if let Some(((w, h), at)) = self.pending_resize {
            if now >= at {
                self.pending_resize = None;
                if let Some(f) = &self.on_resize {
                    f(w, h);
                }
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_frame));
    }
}

/// Opens the window and runs it until it is closed (then calls `on_close`).
/// Must be called on the main thread.
pub fn run(
    display: Display,
    input: Input,
    on_close: impl FnMut() + 'static,
    on_resize: Option<Box<dyn Fn(u32, u32)>>,
) -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|e| format!("cannot open a window: {e}"))?;
    let mut app = App {
        display,
        input,
        on_close: Box::new(on_close),
        window: None,
        surface: None,
        frame_size: BLANK,
        placement: place(BLANK.0, BLANK.1, BLANK.0, BLANK.1),
        buttons: 0,
        last_pos: None,
        held: HashSet::new(),
        next_frame: Instant::now(),
        on_resize,
        own_size: None,
        pending_resize: None,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("window error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_keeps_shape() {
        assert_eq!(
            place(800, 600, 800, 600),
            Placement {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            }
        );
        // Wide window: bars left and right.
        assert_eq!(
            place(800, 600, 1600, 600),
            Placement {
                x: 400,
                y: 0,
                width: 800,
                height: 600
            }
        );
        // Tall window: bars top and bottom.
        assert_eq!(
            place(800, 600, 400, 600),
            Placement {
                x: 0,
                y: 150,
                width: 400,
                height: 300
            }
        );
    }

    #[test]
    fn draws_scaled_and_maps_the_pointer_back() {
        let frame = Frame {
            width: 2,
            height: 1,
            pixels: vec![0xFF0000, 0x00FF00],
        };
        let mut buf = vec![7u32; 4 * 4];
        let p = draw(&frame, &mut buf, 4, 4);
        assert_eq!(
            p,
            Placement {
                x: 0,
                y: 1,
                width: 4,
                height: 2
            }
        );
        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
        assert_eq!(&buf[4..8], &[0xFF0000, 0xFF0000, 0x00FF00, 0x00FF00]);
        assert_eq!(
            to_guest(PhysicalPosition::new(3.0, 1.5), p, 2, 1),
            Some((1, 0))
        );
        assert_eq!(to_guest(PhysicalPosition::new(3.0, 0.5), p, 2, 1), None);
    }

    #[test]
    fn keys_match_scancode_numbering() {
        assert_eq!(linux_key(KeyCode::KeyA), Some(30));
        assert_eq!(linux_key(KeyCode::ArrowUp), Some(103));
        assert_eq!(linux_key(KeyCode::F12), Some(88));
    }
}
