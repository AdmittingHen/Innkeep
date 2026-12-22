// SPDX-License-Identifier: GPL-2.0-or-later
//! A small VNC (RFB 3.8) server showing the VM's display: no password, raw
//! encoding, resolution changes through the DesktopSize extension, and
//! keyboard and pointer input to the guest. Keys come as physical keys
//! when the client supports QEMU's extended key event (any layout), and
//! otherwise as US-layout keysyms.
//!
//! It listens on localhost by default; anyone who can reach the port sees
//! the screen, so only bind to other addresses on trusted networks.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use innkeep_core::display::{Display, Frame};
use innkeep_core::input::{keysym, qnum_to_key, Input};

const ENCODING_RAW: i32 = 0;
const ENCODING_DESKTOP_SIZE: i32 = -223;
const ENCODING_QEMU_EXTENDED_KEY: i32 = -258;
const NAME: &[u8] = b"Innkeep VM";
/// How often an incremental update is sent at most (~30 fps).
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// Size shown before the guest turns the display on.
const BLANK: (u32, u32) = (640, 480);

/// The client's pixel format (only 32-bit true colour is honoured; other
/// formats get the server's).
#[derive(Clone, Copy)]
struct PixelFormat {
    big_endian: bool,
    red_shift: u8,
    green_shift: u8,
    blue_shift: u8,
}

const SERVER_FORMAT: PixelFormat = PixelFormat {
    big_endian: false,
    red_shift: 16,
    green_shift: 8,
    blue_shift: 0,
};

fn server_init(width: u32, height: u32) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(&(width as u16).to_be_bytes());
    m.extend_from_slice(&(height as u16).to_be_bytes());
    // bpp 32, depth 24, little endian, true colour, max 255 each, shifts.
    m.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    m.extend_from_slice(&(NAME.len() as u32).to_be_bytes());
    m.extend_from_slice(NAME);
    m
}

fn current_frame(display: &Display) -> Frame {
    display.snapshot().unwrap_or(Frame {
        width: BLANK.0,
        height: BLANK.1,
        pixels: vec![0; (BLANK.0 * BLANK.1) as usize],
    })
}

fn encode_pixels(frame: &Frame, fmt: PixelFormat) -> Vec<u8> {
    let mut out = Vec::with_capacity(frame.pixels.len() * 4);
    for &p in &frame.pixels {
        let (r, g, b) = ((p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF);
        let v = (r << fmt.red_shift) | (g << fmt.green_shift) | (b << fmt.blue_shift);
        if fmt.big_endian {
            out.extend_from_slice(&v.to_be_bytes());
        } else {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

fn rect_header(out: &mut Vec<u8>, w: u32, h: u32, encoding: i32) {
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&(w as u16).to_be_bytes());
    out.extend_from_slice(&(h as u16).to_be_bytes());
    out.extend_from_slice(&encoding.to_be_bytes());
}

fn serve(mut s: TcpStream, display: Display, input: Input) -> io::Result<()> {
    s.set_nodelay(true)?;
    s.write_all(b"RFB 003.008\n")?;
    let mut version = [0u8; 12];
    s.read_exact(&mut version)?;
    // Security: one type offered, "None".
    s.write_all(&[1, 1])?;
    let mut choice = [0u8; 1];
    s.read_exact(&mut choice)?;
    s.write_all(&0u32.to_be_bytes())?;
    let mut shared = [0u8; 1];
    s.read_exact(&mut shared)?;

    let frame = current_frame(&display);
    let (mut width, mut height) = (frame.width, frame.height);
    s.write_all(&server_init(width, height))?;

    let mut fmt = SERVER_FORMAT;
    let mut desktop_size = false;
    // The client wants to be told that QEMU extended key events work.
    let mut announce_extended_keys = false;
    let mut buttons = 0u8;
    loop {
        let mut kind = [0u8; 1];
        s.read_exact(&mut kind)?;
        match kind[0] {
            0 => {
                // SetPixelFormat
                let mut b = [0u8; 19];
                s.read_exact(&mut b)?;
                let (bpp, big, true_colour) = (b[3], b[5] != 0, b[6] != 0);
                fmt = if bpp == 32 && true_colour {
                    PixelFormat {
                        big_endian: big,
                        red_shift: b[13],
                        green_shift: b[14],
                        blue_shift: b[15],
                    }
                } else {
                    SERVER_FORMAT
                };
            }
            2 => {
                // SetEncodings
                let mut b = [0u8; 3];
                s.read_exact(&mut b)?;
                let n = u16::from_be_bytes([b[1], b[2]]) as usize;
                let mut list = vec![0u8; 4 * n];
                s.read_exact(&mut list)?;
                let has = |enc: i32| {
                    list.chunks_exact(4)
                        .any(|e| i32::from_be_bytes(e.try_into().expect("4 bytes")) == enc)
                };
                desktop_size = has(ENCODING_DESKTOP_SIZE);
                announce_extended_keys = has(ENCODING_QEMU_EXTENDED_KEY);
            }
            3 => {
                // FramebufferUpdateRequest: always answer with the full frame.
                let mut b = [0u8; 9];
                s.read_exact(&mut b)?;
                let incremental = b[0] != 0;
                if incremental {
                    std::thread::sleep(FRAME_INTERVAL);
                }
                let frame = current_frame(&display);
                let mut out = vec![0u8, 0];
                let resized = (frame.width, frame.height) != (width, height);
                let mut rects = Vec::new();
                if resized && desktop_size {
                    width = frame.width;
                    height = frame.height;
                    rect_header(&mut rects, width, height, ENCODING_DESKTOP_SIZE);
                }
                if std::mem::take(&mut announce_extended_keys) {
                    rect_header(&mut rects, 0, 0, ENCODING_QEMU_EXTENDED_KEY);
                }
                let count = 1 + rects.len() / 12;
                out.extend_from_slice(&(count as u16).to_be_bytes());
                out.extend(rects);
                // Clip to the size the client knows about.
                let (w, h) = (frame.width.min(width), frame.height.min(height));
                let clipped = Frame {
                    width: w,
                    height: h,
                    pixels: (0..h)
                        .flat_map(|y| {
                            let start = (y * frame.width) as usize;
                            frame.pixels[start..start + w as usize].to_vec()
                        })
                        .collect(),
                };
                rect_header(&mut out, w, h, ENCODING_RAW);
                out.extend(encode_pixels(&clipped, fmt));
                s.write_all(&out)?;
            }
            4 => {
                // KeyEvent: down flag, padding, keysym.
                let mut b = [0u8; 7];
                s.read_exact(&mut b)?;
                let sym = u32::from_be_bytes([b[3], b[4], b[5], b[6]]);
                if let Some(key) = keysym::to_key(sym) {
                    input.key(key, b[0] != 0);
                }
            }
            5 => {
                // PointerEvent: button mask, x, y. Buttons 4 and 5 are the
                // wheel, sent as a press and release per step.
                let mut b = [0u8; 5];
                s.read_exact(&mut b)?;
                let mask = b[0];
                let (x, y) = (
                    u32::from(u16::from_be_bytes([b[1], b[2]])),
                    u32::from(u16::from_be_bytes([b[3], b[4]])),
                );
                let pressed = mask & !buttons;
                if pressed & 0x08 != 0 {
                    input.wheel(1);
                }
                if pressed & 0x10 != 0 {
                    input.wheel(-1);
                }
                buttons = mask;
                input.pointer(x, y, width, height, mask & 0x07);
            }
            255 => {
                // QEMU client message; subtype 0 is the extended key event:
                // down flag (u16), keysym, then the physical key as a qnum.
                let mut sub = [0u8; 1];
                s.read_exact(&mut sub)?;
                if sub[0] != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unknown QEMU VNC message {}", sub[0]),
                    ));
                }
                let mut b = [0u8; 10];
                s.read_exact(&mut b)?;
                let down = u16::from_be_bytes([b[0], b[1]]) != 0;
                let sym = u32::from_be_bytes([b[2], b[3], b[4], b[5]]);
                let qnum = u32::from_be_bytes([b[6], b[7], b[8], b[9]]);
                if let Some(key) = qnum_to_key(qnum).or_else(|| keysym::to_key(sym)) {
                    input.key(key, down);
                }
            }
            6 => {
                // ClientCutText
                let mut b = [0u8; 7];
                s.read_exact(&mut b)?;
                let len = u32::from_be_bytes([b[3], b[4], b[5], b[6]]) as usize;
                let mut text = vec![0u8; len.min(1 << 20)];
                s.read_exact(&mut text)?;
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown VNC message {other}"),
                ))
            }
        }
    }
}

/// Starts serving `display` on `addr` (e.g. `127.0.0.1:5900`).
pub fn start(addr: &str, display: Display, input: Input) -> Result<(), String> {
    let listener = TcpListener::bind(addr).map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    eprintln!("[innkeep] VNC display on {addr} (no password; connect with any VNC viewer)");
    std::thread::Builder::new()
        .name("vnc".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let (display, input) = (display.clone(), input.clone());
                let _ = std::thread::Builder::new()
                    .name("vnc-client".into())
                    .spawn(move || {
                        let _ = serve(stream, display, input);
                    });
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn handshake_and_first_frame() {
        let display = Display::new(1 << 20).unwrap();
        let input = Input::new();
        let keys = Arc::new(Keys(Mutex::new(vec![])));
        input.connect(keys.clone());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let _ = serve(s, display, input);
        });
        let mut c = TcpStream::connect(addr).unwrap();
        let mut v = [0u8; 12];
        c.read_exact(&mut v).unwrap();
        assert_eq!(&v, b"RFB 003.008\n");
        c.write_all(b"RFB 003.008\n").unwrap();
        let mut sec = [0u8; 2];
        c.read_exact(&mut sec).unwrap();
        assert_eq!(sec, [1, 1]);
        c.write_all(&[1]).unwrap();
        let mut result = [0u8; 4];
        c.read_exact(&mut result).unwrap();
        assert_eq!(result, [0; 4]);
        c.write_all(&[1]).unwrap();
        let mut init = [0u8; 24];
        c.read_exact(&mut init).unwrap();
        assert_eq!(u16::from_be_bytes([init[0], init[1]]), 640);
        let name_len = u32::from_be_bytes(init[20..24].try_into().unwrap()) as usize;
        let mut name = vec![0u8; name_len];
        c.read_exact(&mut name).unwrap();
        assert_eq!(name, NAME);
        // Ask for a full update.
        c.write_all(&[3, 0, 0, 0, 0, 0, 2, 128, 1, 224]).unwrap();
        let mut hdr = [0u8; 16];
        c.read_exact(&mut hdr).unwrap();
        assert_eq!(u16::from_be_bytes([hdr[2], hdr[3]]), 1);
        assert_eq!(u16::from_be_bytes([hdr[8], hdr[9]]), 640);
        let mut pixels = vec![0u8; 640 * 480 * 4];
        c.read_exact(&mut pixels).unwrap();
        // Key 'a' as a keysym, then Up as a QEMU extended key event.
        c.write_all(&[4, 1, 0, 0, 0, 0, 0, b'a']).unwrap();
        c.write_all(&[255, 0, 0, 0, 0, 0, 0xFF, 0x52, 0, 0, 0, 0xC8])
            .unwrap();
        // A request after the key events so we know they were handled.
        c.write_all(&[3, 0, 0, 0, 0, 0, 2, 128, 1, 224]).unwrap();
        c.read_exact(&mut hdr).unwrap();
        assert_eq!(*keys.0.lock().unwrap(), vec![(30, true), (103, false)]);
    }

    struct Keys(Mutex<Vec<(u16, bool)>>);
    impl innkeep_core::input::InputSink for Keys {
        fn key(&self, key: u16, down: bool) {
            self.0.lock().unwrap().push((key, down));
        }
    }
}
