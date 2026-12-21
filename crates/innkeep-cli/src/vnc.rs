// SPDX-License-Identifier: GPL-2.0-or-later
//! A small VNC (RFB 3.8) server showing the VM's display: no password, raw
//! encoding, and resolution changes through the DesktopSize extension.
//! Keyboard and mouse input are accepted but not yet passed to the guest.
//!
//! It listens on localhost by default; anyone who can reach the port sees
//! the screen, so only bind to other addresses on trusted networks.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use innkeep_core::display::{Display, Frame};

const ENCODING_RAW: i32 = 0;
const ENCODING_DESKTOP_SIZE: i32 = -223;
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

fn serve(mut s: TcpStream, display: Display) -> io::Result<()> {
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
                desktop_size = list.chunks_exact(4).any(|e| {
                    i32::from_be_bytes(e.try_into().expect("4 bytes")) == ENCODING_DESKTOP_SIZE
                });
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
                if resized && desktop_size {
                    width = frame.width;
                    height = frame.height;
                    out.extend_from_slice(&2u16.to_be_bytes());
                    rect_header(&mut out, width, height, ENCODING_DESKTOP_SIZE);
                } else {
                    out.extend_from_slice(&1u16.to_be_bytes());
                }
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
                // KeyEvent (not yet delivered to the guest)
                let mut b = [0u8; 7];
                s.read_exact(&mut b)?;
            }
            5 => {
                // PointerEvent
                let mut b = [0u8; 5];
                s.read_exact(&mut b)?;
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
pub fn start(addr: &str, display: Display) -> Result<(), String> {
    let listener = TcpListener::bind(addr).map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    eprintln!("[innkeep] VNC display on {addr} (no password; connect with any VNC viewer)");
    std::thread::Builder::new()
        .name("vnc".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let display = display.clone();
                let _ = std::thread::Builder::new()
                    .name("vnc-client".into())
                    .spawn(move || {
                        let _ = serve(stream, display);
                    });
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_and_first_frame() {
        let display = Display::new(1 << 20).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let _ = serve(s, display);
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
    }
}
