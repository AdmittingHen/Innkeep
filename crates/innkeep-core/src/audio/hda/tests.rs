// SPDX-License-Identifier: GPL-2.0-or-later
use super::*;
use std::sync::Mutex as StdMutex;

#[derive(Default)]
struct Lines(StdMutex<Vec<(u32, bool)>>);

impl IrqLine for Lines {
    fn set_level(&self, irq: u32, high: bool) {
        self.0.lock().unwrap().push((irq, high));
    }
}

fn w(h: &mut Hda, off: u64, v: u64, n: usize) {
    h.bar_write(0, off, &v.to_le_bytes()[..n]);
}

fn r(h: &mut Hda, off: u64, n: usize) -> u64 {
    let mut b = [0u8; 8];
    h.bar_read(0, off, &mut b[..n]);
    u64::from_le_bytes(b)
}

#[test]
fn codec_commands_and_playback() {
    let mem = Arc::new(GuestMemory::new(1 << 20).unwrap());
    let lines = Arc::new(Lines::default());
    let mut h = Hda::without_playback(Arc::clone(&mem), lines.clone(), 0xC000_0000, Some(20));
    assert_eq!(r(&mut h, 0, 2), u64::from(GCAP));
    // Leave reset: codec 0 reports in.
    w(&mut h, 0x08, 1, 4);
    assert_eq!(r(&mut h, 0x0E, 2), 1);
    w(&mut h, 0x0E, 1, 2);
    assert_eq!(r(&mut h, 0x0E, 2), 0);

    // CORB at 0x1000, RIRB at 0x2000, 256 entries each.
    w(&mut h, 0x40, 0x1000, 4);
    w(&mut h, 0x50, 0x2000, 4);
    w(&mut h, 0x4A, 0x8000, 2);
    assert_eq!(r(&mut h, 0x4A, 2), 0x8000);
    w(&mut h, 0x4A, 0, 2);
    w(&mut h, 0x58, 0x8000, 2);
    w(&mut h, 0x5A, 1, 2);
    w(&mut h, 0x20, u64::from(INTCTL_GIE | INTCTL_CIE | 0x2), 4);
    w(&mut h, 0x5C, 0x3, 1); // RIRB DMA + response interrupt
    w(&mut h, 0x4C, 0x2, 1); // CORB run
                             // Verb: get the root's vendor ID.
    mem.write(0x1004, &0x000F_0000u32.to_le_bytes()).unwrap();
    w(&mut h, 0x48, 1, 2);
    assert_eq!(r(&mut h, 0x58, 2), 1);
    let mut resp = [0u8; 8];
    mem.read(0x2008, &mut resp).unwrap();
    assert_eq!(
        u32::from_le_bytes(resp[..4].try_into().unwrap()),
        super::super::codec::VENDOR_ID
    );
    assert_eq!(r(&mut h, 0x24, 4) as u32 & (1 << 30), 1 << 30);
    assert_eq!(lines.0.lock().unwrap().last(), Some(&(20, true)));
    w(&mut h, 0x5D, 1, 1);
    assert_eq!(lines.0.lock().unwrap().last(), Some(&(20, false)));
    // Immediate command interface: DAC widget type.
    w(&mut h, 0x60, (2 << 20) | (0xF00 << 8) | 0x09, 4);
    w(&mut h, 0x68, 1, 2);
    assert_eq!(r(&mut h, 0x68, 2) & 2, 2);
    assert_eq!(r(&mut h, 0x64, 4) as u32 >> 20, 0);

    // Codec plays stream 1; output stream (SD1 at 0xA0) is stream 1:
    // two 4 KiB buffers, interrupt on each, 48 kHz 16-bit stereo.
    let cmd = |v: u32| v;
    mem.write(0x1008, &cmd((2 << 20) | (0x706 << 8) | 0x10).to_le_bytes())
        .unwrap();
    w(&mut h, 0x48, 2, 2);
    for (i, a) in [0x10000u64, 0x11000].iter().enumerate() {
        let mut e = [0u8; 16];
        e[..8].copy_from_slice(&a.to_le_bytes());
        e[8..12].copy_from_slice(&4096u32.to_le_bytes());
        e[12] = 1;
        mem.write(0x3000 + 16 * i as u64, &e).unwrap();
    }
    let samples: Vec<u8> = (0..4096u32)
        .flat_map(|i| (i as i16).to_le_bytes())
        .collect();
    mem.write(0x10000, &samples).unwrap();
    let sd = 0xA0;
    w(&mut h, sd, 1, 1); // reset
    w(&mut h, sd, 0, 1);
    w(&mut h, sd + 0x18, 0x3000, 4);
    w(&mut h, sd + 8, 8192, 4);
    w(&mut h, sd + 0xC, 1, 2);
    w(&mut h, sd + 0x12, 0x0011, 2);
    w(&mut h, sd, (1 << 20) | u64::from(SD_RUN) | 0x4, 3);
    // 1 ms at 48 kHz stereo 16-bit = 192 bytes.
    let t0 = {
        let mut s = h.state.lock().unwrap();
        let t0 = Instant::now();
        s.streams[1].last_tick = Some(t0);
        let out = s.tick(t0 + Duration::from_millis(1)).unwrap();
        assert_eq!(out.2.len(), 96);
        assert_eq!(&out.2[..4], &[0, 1, 2, 3]);
        t0
    };
    assert_eq!(r(&mut h, sd + 4, 4), 192);
    assert_eq!(r(&mut h, 0x2000 + sd + 4, 4), 192); // alias
                                                    // Through the first buffer: buffer-complete interrupt for stream 1.
    {
        let mut s = h.state.lock().unwrap();
        s.tick(t0 + Duration::from_millis(30));
    }
    assert_ne!(r(&mut h, sd + 3, 1) as u8 & SD_BCIS, 0);
    assert_eq!(r(&mut h, 0x24, 4) as u32 & 0x2, 0x2);
}
