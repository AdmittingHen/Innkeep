// SPDX-License-Identifier: GPL-2.0-or-later
//! Writes frames as binary PPM (P6) images, a format every image tool reads.

use std::io::{self, Write};

use super::Frame;

pub fn write_ppm(frame: &Frame, out: &mut impl Write) -> io::Result<()> {
    write!(out, "P6\n{} {}\n255\n", frame.width, frame.height)?;
    let mut bytes = Vec::with_capacity(frame.pixels.len() * 3);
    for p in &frame.pixels {
        bytes.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
    }
    out.write_all(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_header_and_rgb() {
        let f = Frame {
            width: 2,
            height: 1,
            pixels: vec![0xFF_0000, 0x00_00FF],
        };
        let mut v = Vec::new();
        write_ppm(&f, &mut v).unwrap();
        assert_eq!(v, b"P6\n2 1\n255\n\xFF\x00\x00\x00\x00\xFF");
    }
}
