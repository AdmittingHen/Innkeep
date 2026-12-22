// SPDX-License-Identifier: GPL-2.0-or-later
//! Intel High Definition Audio controller (ICH6, 8086:2668), from the HD
//! Audio specification 1.0a: the CORB/RIRB command rings to the codec, one
//! input and one output stream engine reading buffer descriptor lists, the
//! DMA position buffer, and INTx or MSI interrupts.
//!
//! Streams run in real time on a playback thread: every few milliseconds
//! it moves as many bytes as the stream's format consumes in that time,
//! advances the position, raises buffer-complete interrupts, and hands the
//! samples to the [`AudioSink`]. The input stream records silence.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::codec::Codec;
use super::AudioSink;
use crate::backend::IrqLine;
use crate::bus::DeviceAction;
use crate::memory::GuestMemory;
use crate::pci::{BarKind, ConfigSpace, PciDevice};

pub const BAR_SIZE: u64 = 0x4000;
const TICK: Duration = Duration::from_millis(5);
/// Most audio moved in one tick (after the host stalled, say).
const MAX_CATCH_UP: Duration = Duration::from_millis(100);

const GCAP: u16 = 0x1101; // 1 output, 1 input stream, 64-bit addresses
const STREAMS: usize = 2; // 0: input, 1: output
const SD_BASE: u64 = 0x80;
const SD_SIZE: u64 = 0x20;
const REGS_END: u64 = SD_BASE + SD_SIZE * STREAMS as u64;

// Stream control and status bits.
const SD_SRST: u32 = 1 << 0;
const SD_RUN: u32 = 1 << 1;
const SD_INT_ENABLES: u8 = 0x1C; // IOCE, FEIE, DEIE (same positions as STS)
const SD_BCIS: u8 = 1 << 2;
const SD_DESE: u8 = 1 << 4;
const SD_FIFORDY: u8 = 1 << 5;

const INTCTL_GIE: u32 = 1 << 31;
const INTCTL_CIE: u32 = 1 << 30;

#[derive(Default, Clone)]
struct Stream {
    ctl: u32,
    sts: u8,
    lpib: u32,
    cbl: u32,
    lvi: u16,
    fmt: u16,
    bdl: u64,
    // Progress through the descriptor list.
    entry: u16,
    entry_off: u32,
    last_tick: Option<Instant>,
    /// Fractional bytes owed from earlier ticks, in byte-nanoseconds.
    carry: u128,
}

impl Stream {
    fn running(&self) -> bool {
        self.ctl & SD_RUN != 0 && self.ctl & SD_SRST == 0
    }

    fn tag(&self) -> u8 {
        (self.ctl >> 20) as u8 & 0xF
    }

    /// (rate, channels, bytes per sample) from FMT.
    fn format(&self) -> (u32, u16, u32) {
        let f = u32::from(self.fmt);
        let base = if f & (1 << 14) != 0 { 44_100 } else { 48_000 };
        let mult = ((f >> 11) & 7) + 1;
        let div = ((f >> 8) & 7) + 1;
        let bytes = match (f >> 4) & 7 {
            0 => 1,
            1 => 2,
            _ => 4, // 20, 24 and 32 bits sit in 32-bit containers
        };
        (base * mult / div, (f & 0xF) as u16 + 1, bytes)
    }

    fn reset(&mut self) {
        *self = Stream {
            ctl: self.ctl & SD_SRST,
            ..Default::default()
        };
    }
}

struct State {
    mem: Arc<GuestMemory>,
    irq: Arc<dyn IrqLine>,
    intx: Option<u32>,
    intx_disabled: bool,
    asserted: bool,
    msi: Option<(u64, u32)>,
    start: Instant,
    codec: Codec,

    gctl: u32,
    wakeen: u16,
    statests: u16,
    intctl: u32,
    ssync: u32,
    corb_base: u64,
    corb_wp: u16,
    corb_rp: u16,
    corb_rp_reset: bool,
    corbctl: u8,
    corbsts: u8,
    corbsize: u8,
    rirb_base: u64,
    rirb_wp: u16,
    rintcnt: u16,
    rirb_count: u16,
    rirbctl: u8,
    rirbsts: u8,
    rirbsize: u8,
    icoi: u32,
    irii: u32,
    icis: u16,
    dpl: u64,
    streams: [Stream; STREAMS],
    /// The output stream stopped since the sink last heard.
    stopped: bool,
}

/// The controller, as plugged into the PCI bus.
pub struct Hda {
    config: ConfigSpace,
    msi_cap: usize,
    state: Arc<Mutex<State>>,
}

fn le(v: u64, bytes: usize) -> Vec<u8> {
    v.to_le_bytes()[..bytes].to_vec()
}

impl Hda {
    /// `bar_addr` is where BAR 0 starts; `intx` the INTA# line, if the
    /// slot has one. Sound goes to `sink`, from a playback thread.
    pub fn new(
        mem: Arc<GuestMemory>,
        irq: Arc<dyn IrqLine>,
        bar_addr: u64,
        intx: Option<u32>,
        sink: Box<dyn AudioSink>,
    ) -> Self {
        let hda = Self::without_playback(mem, irq, bar_addr, intx);
        let s = Arc::clone(&hda.state);
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || playback(s, sink))
            .expect("audio thread");
        hda
    }

    fn without_playback(
        mem: Arc<GuestMemory>,
        irq: Arc<dyn IrqLine>,
        bar_addr: u64,
        intx: Option<u32>,
    ) -> Self {
        let mut config = ConfigSpace::new(0x8086, 0x2668, 0x04_03_00, 0x01);
        config.set_subsystem(0x1AF4, 0x1100);
        if let Some(i) = intx {
            config.set_interrupt(i as u8);
        }
        config.add_bar(0, BarKind::Memory32, BAR_SIZE, bar_addr);
        // MSI: 64-bit address, one vector.
        let msi_cap = config.add_capability(0x05, &[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        config.set_writable(msi_cap + 2, 0x01);
        for i in 4..14 {
            config.set_writable(msi_cap + i, 0xFF);
        }
        config.set_writable(msi_cap + 4, 0xFC);
        let state = Arc::new(Mutex::new(State {
            mem,
            irq,
            intx,
            intx_disabled: false,
            asserted: false,
            msi: None,
            start: Instant::now(),
            codec: Codec::default(),
            gctl: 0,
            wakeen: 0,
            statests: 0,
            intctl: 0,
            ssync: 0,
            corb_base: 0,
            corb_wp: 0,
            corb_rp: 0,
            corb_rp_reset: false,
            corbctl: 0,
            corbsts: 0,
            corbsize: 2,
            rirb_base: 0,
            rirb_wp: 0,
            rintcnt: 0,
            rirb_count: 0,
            rirbctl: 0,
            rirbsts: 0,
            rirbsize: 2,
            icoi: 0,
            irii: 0,
            icis: 0,
            dpl: 0,
            streams: Default::default(),
            stopped: false,
        }));
        Self {
            config,
            msi_cap,
            state,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("hda lock")
    }
}

fn playback(state: Arc<Mutex<State>>, mut sink: Box<dyn AudioSink>) {
    loop {
        std::thread::sleep(TICK);
        let (out, stopped) = {
            let mut s = state.lock().expect("hda lock");
            let out = s.tick(Instant::now());
            (out, std::mem::take(&mut s.stopped))
        };
        if let Some((rate, channels, samples)) = out {
            if !samples.is_empty() {
                sink.play(rate, channels, &samples);
            }
        }
        if stopped {
            sink.stop();
        }
    }
}

impl State {
    /// Register bytes as the guest reads them.
    fn snapshot(&self) -> [u8; REGS_END as usize] {
        let mut b = [0u8; REGS_END as usize];
        let mut put = |off: usize, v: u64, n: usize| b[off..off + n].copy_from_slice(&le(v, n));
        put(0x00, u64::from(GCAP), 2);
        put(0x02, 0, 1); // VMIN
        put(0x03, 1, 1); // VMAJ
        put(0x04, 0x3C, 2); // OUTPAY
        put(0x06, 0x1D, 2); // INPAY
        put(0x08, u64::from(self.gctl), 4);
        put(0x0C, u64::from(self.wakeen), 2);
        put(0x0E, u64::from(self.statests), 2);
        put(0x20, u64::from(self.intctl), 4);
        put(0x24, u64::from(self.intsts()), 4);
        let clock = (self.start.elapsed().as_nanos() * 24 / 1000) as u32;
        put(0x30, u64::from(clock), 4);
        put(0x38, u64::from(self.ssync), 4);
        put(0x40, self.corb_base, 8);
        put(0x48, u64::from(self.corb_wp), 2);
        put(
            0x4A,
            u64::from(self.corb_rp) | if self.corb_rp_reset { 0x8000 } else { 0 },
            2,
        );
        put(0x4C, u64::from(self.corbctl), 1);
        put(0x4D, u64::from(self.corbsts), 1);
        put(0x4E, 0x40 | u64::from(self.corbsize), 1); // supports 256 entries
        put(0x50, self.rirb_base, 8);
        put(0x58, u64::from(self.rirb_wp), 2);
        put(0x5A, u64::from(self.rintcnt), 2);
        put(0x5C, u64::from(self.rirbctl), 1);
        put(0x5D, u64::from(self.rirbsts), 1);
        put(0x5E, 0x40 | u64::from(self.rirbsize), 1);
        put(0x60, u64::from(self.icoi), 4);
        put(0x64, u64::from(self.irii), 4);
        put(0x68, u64::from(self.icis), 2);
        put(0x70, self.dpl, 8);
        for (i, sd) in self.streams.iter().enumerate() {
            let o = (SD_BASE + SD_SIZE * i as u64) as usize;
            put(o, u64::from(sd.ctl), 3);
            put(o + 3, u64::from(sd.sts | SD_FIFORDY), 1);
            put(o + 4, u64::from(sd.lpib), 4);
            put(o + 8, u64::from(sd.cbl), 4);
            put(o + 0xC, u64::from(sd.lvi), 2);
            put(o + 0xE, 0x04, 2); // FIFO watermark
            put(o + 0x10, 0xFF, 2); // FIFO size
            put(o + 0x12, u64::from(sd.fmt), 2);
            put(o + 0x18, sd.bdl, 8);
        }
        b
    }

    fn intsts(&self) -> u32 {
        let mut v = 0;
        for (i, sd) in self.streams.iter().enumerate() {
            if sd.sts & (sd.ctl as u8) & SD_INT_ENABLES != 0 {
                v |= 1 << i;
            }
        }
        if self.cis() {
            v |= 1 << 30;
        }
        if v != 0 {
            v |= 1 << 31;
        }
        v
    }

    fn cis(&self) -> bool {
        self.rirbsts & self.rirbctl & 0x5 != 0
            || self.corbsts & self.corbctl & 0x1 != 0
            || self.statests & self.wakeen != 0
    }

    fn update_irq(&mut self) {
        let sts = self.intsts();
        let want = self.gctl & 1 != 0
            && self.intctl & INTCTL_GIE != 0
            && ((self.intctl & INTCTL_CIE != 0 && sts & (1 << 30) != 0)
                || self.intctl & sts & ((1 << STREAMS) - 1) != 0);
        if let Some((addr, data)) = self.msi {
            if want && !self.asserted {
                self.irq.signal_msi(addr, data);
            }
        } else if let Some(line) = self.intx {
            let level = want && !self.intx_disabled;
            if level != self.asserted {
                self.irq.set_level(line, level);
            }
            self.asserted = level;
            return;
        }
        self.asserted = want;
    }

    fn reset(&mut self) {
        self.gctl = 0;
        self.wakeen = 0;
        self.statests = 0;
        self.intctl = 0;
        self.ssync = 0;
        self.corb_base = 0;
        self.corb_wp = 0;
        self.corb_rp = 0;
        self.corb_rp_reset = false;
        self.corbctl = 0;
        self.corbsts = 0;
        self.rirb_base = 0;
        self.rirb_wp = 0;
        self.rintcnt = 0;
        self.rirb_count = 0;
        self.rirbctl = 0;
        self.rirbsts = 0;
        self.icis = 0;
        self.dpl = 0;
        for sd in &mut self.streams {
            *sd = Stream::default();
        }
        self.codec = Codec::default();
        self.stopped = true;
    }

    fn ring_entries(size: u8) -> u16 {
        match size & 3 {
            0 => 2,
            1 => 16,
            _ => 256,
        }
    }

    /// Runs the commands the driver queued in the CORB.
    fn process_corb(&mut self) {
        if self.corbctl & 0x2 == 0 || self.gctl & 1 == 0 {
            return;
        }
        let n = Self::ring_entries(self.corbsize);
        let rn = Self::ring_entries(self.rirbsize);
        let mut guard = 0;
        while self.corb_rp != self.corb_wp % n && guard < 256 {
            guard += 1;
            self.corb_rp = (self.corb_rp + 1) % n;
            let mut b = [0u8; 4];
            if self
                .mem
                .read(self.corb_base + 4 * u64::from(self.corb_rp), &mut b)
                .is_err()
            {
                break;
            }
            let cmd = u32::from_le_bytes(b);
            if cmd >> 28 != 0 {
                continue; // no codec at that address: no response
            }
            let resp = self.codec.verb(cmd & 0x0FFF_FFFF);
            if self.rirbctl & 0x2 == 0 {
                continue;
            }
            self.rirb_wp = (self.rirb_wp + 1) % rn;
            let mut r = [0u8; 8];
            r[..4].copy_from_slice(&resp.to_le_bytes());
            // Extended response: codec address 0, solicited.
            let _ = self
                .mem
                .write(self.rirb_base + 8 * u64::from(self.rirb_wp), &r);
            self.rirb_count += 1;
            if self.rintcnt != 0 && self.rirb_count >= self.rintcnt {
                self.rirbsts |= 1;
                self.rirb_count = 0;
            }
        }
        if self.rirb_count > 0 {
            self.rirbsts |= 1;
            self.rirb_count = 0;
        }
        self.update_irq();
    }

    fn write(&mut self, off: u64, data: &[u8]) {
        let old = self.snapshot();
        let mut new = old;
        let end = off + data.len() as u64;
        if end > REGS_END {
            return;
        }
        new[off as usize..end as usize].copy_from_slice(data);
        let touched = |r: u64, n: u64| r < end && off < r + n;
        let val = |r: u64, n: usize| {
            let mut b = [0u8; 8];
            b[..n].copy_from_slice(&new[r as usize..r as usize + n]);
            u64::from_le_bytes(b)
        };
        // Bits written as 1 (for write-1-to-clear registers).
        let ones = |r: u64, n: u64| {
            let mut v = 0u64;
            for i in 0..n {
                let a = r + i;
                if a >= off && a < end {
                    v |= u64::from(data[(a - off) as usize]) << (8 * i);
                }
            }
            v
        };

        if touched(0x08, 4) {
            let g = val(0x08, 4) as u32;
            if g & 1 == 0 && self.gctl & 1 != 0 {
                self.reset();
            } else if g & 1 != 0 && self.gctl & 1 == 0 {
                self.statests |= 1; // codec 0 is present
            }
            self.gctl = g & 0x103;
        }
        if touched(0x0C, 2) {
            self.wakeen = val(0x0C, 2) as u16 & 1;
        }
        if touched(0x0E, 2) {
            self.statests &= !(ones(0x0E, 2) as u16);
        }
        if touched(0x20, 4) {
            self.intctl = val(0x20, 4) as u32;
        }
        if touched(0x38, 4) {
            self.ssync = val(0x38, 4) as u32;
        }
        if touched(0x40, 8) {
            self.corb_base = val(0x40, 8) & !0x7F;
        }
        if touched(0x50, 8) {
            self.rirb_base = val(0x50, 8) & !0x7F;
        }
        if touched(0x4A, 2) {
            let v = val(0x4A, 2);
            if v & 0x8000 != 0 {
                self.corb_rp = 0;
                self.corb_rp_reset = true;
            } else {
                self.corb_rp_reset = false;
            }
        }
        if touched(0x4D, 1) {
            self.corbsts &= !(ones(0x4D, 1) as u8);
        }
        if touched(0x4E, 1) {
            self.corbsize = val(0x4E, 1) as u8 & 3;
        }
        if touched(0x58, 2) && val(0x58, 2) & 0x8000 != 0 {
            self.rirb_wp = 0;
        }
        if touched(0x5A, 2) {
            self.rintcnt = val(0x5A, 2) as u16 & 0xFF;
        }
        if touched(0x5C, 1) {
            self.rirbctl = val(0x5C, 1) as u8 & 7;
        }
        if touched(0x5D, 1) {
            self.rirbsts &= !(ones(0x5D, 1) as u8);
        }
        if touched(0x5E, 1) {
            self.rirbsize = val(0x5E, 1) as u8 & 3;
        }
        if touched(0x60, 4) {
            self.icoi = val(0x60, 4) as u32;
        }
        if touched(0x68, 2) {
            let w = ones(0x68, 2) as u16;
            self.icis &= !(w & 0x2); // IRV is write-1-to-clear
            if w & 0x1 != 0 && self.gctl & 1 != 0 {
                // Immediate command interface.
                if self.icoi >> 28 == 0 {
                    self.irii = self.codec.verb(self.icoi & 0x0FFF_FFFF);
                    self.icis |= 0x2;
                }
            }
        }
        if touched(0x70, 8) {
            self.dpl = val(0x70, 8) & !0x7E;
        }
        for i in 0..STREAMS {
            let o = SD_BASE + SD_SIZE * i as u64;
            let mut stopped = false;
            let sd = &mut self.streams[i];
            if touched(o, 3) {
                let ctl = val(o, 3) as u32;
                let was_running = sd.running();
                if ctl & SD_SRST != 0 {
                    sd.ctl = SD_SRST;
                    sd.reset();
                } else {
                    sd.ctl = ctl & 0xF0_001E;
                    if sd.running() && !was_running {
                        sd.last_tick = Some(Instant::now());
                        sd.carry = 0;
                    }
                }
                stopped = was_running && !sd.running() && i == 1;
            }
            self.stopped |= stopped;
            let sd = &mut self.streams[i];
            if touched(o + 3, 1) {
                sd.sts &= !(ones(o + 3, 1) as u8);
            }
            if touched(o + 8, 4) {
                sd.cbl = val(o + 8, 4) as u32;
            }
            if touched(o + 0xC, 2) {
                sd.lvi = val(o + 0xC, 2) as u16 & 0xFF;
            }
            if touched(o + 0x12, 2) {
                sd.fmt = val(o + 0x12, 2) as u16;
            }
            if touched(o + 0x18, 8) {
                sd.bdl = val(o + 0x18, 8) & !0x7F;
            }
        }
        if touched(0x48, 2) {
            self.corb_wp = val(0x48, 2) as u16 & 0xFF;
        }
        if touched(0x48, 2) || touched(0x4C, 1) {
            self.corbctl = val(0x4C, 1) as u8 & 3;
            self.process_corb();
        }
        self.update_irq();
    }

    /// Moves the audio due since the last tick. Returns the output
    /// stream's samples if the codec is listening to it.
    fn tick(&mut self, now: Instant) -> Option<(u32, u16, Vec<i16>)> {
        let mut out = None;
        for i in 0..STREAMS {
            if !self.streams[i].running() {
                continue;
            }
            let (rate, channels, bytes) = self.streams[i].format();
            let frame = u64::from(channels) * u64::from(bytes);
            let last = self.streams[i].last_tick.unwrap_or(now);
            let elapsed = now.saturating_duration_since(last).min(MAX_CATCH_UP);
            self.streams[i].last_tick = Some(now);
            let owed =
                self.streams[i].carry + elapsed.as_nanos() * u128::from(rate) * u128::from(frame);
            let frames = (owed / 1_000_000_000) as u64 / frame.max(1);
            self.streams[i].carry = owed - u128::from(frames * frame) * 1_000_000_000;
            let want = frames * frame;
            if want == 0 {
                continue;
            }
            let output = i == 1;
            let data = self.dma(i, want as usize, output);
            if output
                && self.streams[i].tag() != 0
                && self.streams[i].tag() == self.codec.stream_tag()
            {
                out = Some((rate, channels, self.convert(&data, channels, bytes)));
            }
            if self.dpl & 1 != 0 {
                let lpib = self.streams[i].lpib;
                let _ = self
                    .mem
                    .write((self.dpl & !0x7F) + 8 * i as u64, &lpib.to_le_bytes());
            }
        }
        self.update_irq();
        out
    }

    /// Reads (output) or fills with silence (input) `len` bytes of the
    /// stream's buffers, advancing its position.
    fn dma(&mut self, i: usize, mut len: usize, output: bool) -> Vec<u8> {
        let mut data = Vec::with_capacity(len);
        let mem = Arc::clone(&self.mem);
        let sd = &mut self.streams[i];
        let mut guard = 0;
        while len > 0 && guard < 1024 {
            guard += 1;
            let mut e = [0u8; 16];
            if sd.cbl == 0 || mem.read(sd.bdl + 16 * u64::from(sd.entry), &mut e).is_err() {
                sd.sts |= SD_DESE;
                break;
            }
            let addr = u64::from_le_bytes(e[0..8].try_into().expect("8"));
            let elen = u32::from_le_bytes(e[8..12].try_into().expect("4"));
            let ioc = e[12] & 1 != 0;
            if elen == 0 {
                sd.sts |= SD_DESE;
                break;
            }
            let n = (elen.saturating_sub(sd.entry_off) as usize).min(len);
            let at = addr + u64::from(sd.entry_off);
            if output {
                let start = data.len();
                data.resize(start + n, 0);
                if mem.read(at, &mut data[start..]).is_err() {
                    sd.sts |= SD_DESE;
                    break;
                }
            } else {
                let _ = mem.write(at, &vec![0u8; n]);
            }
            len -= n;
            sd.entry_off += n as u32;
            sd.lpib = ((u64::from(sd.lpib) + n as u64) % u64::from(sd.cbl)) as u32;
            if sd.entry_off >= elen {
                if ioc {
                    sd.sts |= SD_BCIS;
                }
                sd.entry_off = 0;
                sd.entry = if sd.entry >= sd.lvi { 0 } else { sd.entry + 1 };
            }
        }
        data
    }

    /// Guest sample bytes to 16-bit samples with the codec's volume.
    fn convert(&self, data: &[u8], channels: u16, bytes: u32) -> Vec<i16> {
        let gains = self.codec.gains();
        let n = data.len() / bytes as usize;
        let mut out = Vec::with_capacity(n);
        for (k, s) in data.chunks_exact(bytes as usize).enumerate() {
            let v: f32 = match bytes {
                1 => (f32::from(s[0]) - 128.0) * 256.0,
                2 => f32::from(i16::from_le_bytes([s[0], s[1]])),
                _ => i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 65536.0,
            };
            let ch = k % usize::from(channels.max(1));
            let g = gains[ch.min(1)];
            out.push((v * g).clamp(-32768.0, 32767.0) as i16);
        }
        out
    }
}

impl PciDevice for Hda {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }

    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if bar != 0 {
            return;
        }
        // 0x2000 and up alias the stream registers (for LPIB reads).
        let offset = if offset >= 0x2000 {
            offset - 0x2000
        } else {
            offset
        };
        let regs = self.lock().snapshot();
        for (i, b) in data.iter_mut().enumerate() {
            if let Some(v) = regs.get(offset as usize + i) {
                *b = *v;
            }
        }
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) -> DeviceAction {
        if bar == 0 && offset < 0x2000 {
            self.lock().write(offset, data);
        }
        DeviceAction::Continue
    }

    fn config_written(&mut self, _offset: usize) {
        let c = &self.config;
        let m = self.msi_cap;
        let enabled = c.byte(m + 2) & 1 != 0;
        let addr = u64::from(c.read_dword(m + 4)) | (u64::from(c.read_dword(m + 8)) << 32);
        let data = u32::from(c.word(m + 12));
        let intx_disabled = c.intx_disabled();
        let mut s = self.lock();
        s.msi = enabled.then_some((addr, data));
        s.intx_disabled = intx_disabled;
        if enabled {
            if let (Some(line), true) = (s.intx, s.asserted) {
                s.irq.set_level(line, false);
                s.asserted = false;
            }
        }
        s.update_irq();
    }
}

#[cfg(test)]
mod tests;
