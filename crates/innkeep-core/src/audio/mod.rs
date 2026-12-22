// SPDX-License-Identifier: GPL-2.0-or-later
//! Sound: an Intel High Definition Audio controller with one output codec,
//! which Windows, Linux and the other common guests drive with their
//! built-in HD Audio drivers. The guest's sound goes to an [`AudioSink`]
//! on the host (a sound server, a file, or nowhere).

pub mod codec;
pub mod hda;

pub use hda::Hda;

/// Where the guest's sound goes. Called from the playback thread, so it
/// may block briefly (that paces nothing: the device keeps real time).
pub trait AudioSink: Send {
    /// Plays interleaved 16-bit samples.
    fn play(&mut self, rate: u32, channels: u16, samples: &[i16]);
    /// Playback stopped (the guest paused or stopped its stream).
    fn stop(&mut self) {}
}

/// Discards the sound.
pub struct NullSink;

impl AudioSink for NullSink {
    fn play(&mut self, _rate: u32, _channels: u16, _samples: &[i16]) {}
}

/// Writes the sound to a WAV file (16-bit PCM). The header is rewritten
/// as data arrives, so the file is valid even if the VM is killed. A
/// format change starts the data over.
pub struct WavSink {
    file: std::fs::File,
    format: Option<(u32, u16)>,
    data_bytes: u32,
}

impl WavSink {
    pub fn create(path: &std::path::Path) -> std::io::Result<Self> {
        Ok(Self {
            file: std::fs::File::create(path)?,
            format: None,
            data_bytes: 0,
        })
    }

    fn header(rate: u32, channels: u16, data: u32) -> [u8; 44] {
        let mut h = [0u8; 44];
        let block = channels * 2;
        h[0..4].copy_from_slice(b"RIFF");
        h[4..8].copy_from_slice(&(36 + data).to_le_bytes());
        h[8..16].copy_from_slice(b"WAVEfmt ");
        h[16..20].copy_from_slice(&16u32.to_le_bytes());
        h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
        h[22..24].copy_from_slice(&channels.to_le_bytes());
        h[24..28].copy_from_slice(&rate.to_le_bytes());
        h[28..32].copy_from_slice(&(rate * u32::from(block)).to_le_bytes());
        h[32..34].copy_from_slice(&block.to_le_bytes());
        h[34..36].copy_from_slice(&16u16.to_le_bytes());
        h[36..40].copy_from_slice(b"data");
        h[40..44].copy_from_slice(&data.to_le_bytes());
        h
    }
}

impl AudioSink for WavSink {
    fn play(&mut self, rate: u32, channels: u16, samples: &[i16]) {
        use std::io::{Seek, SeekFrom, Write};
        if self.format != Some((rate, channels)) {
            self.format = Some((rate, channels));
            self.data_bytes = 0;
            let _ = self.file.set_len(0);
        }
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let _ = self
            .file
            .seek(SeekFrom::Start(44 + u64::from(self.data_bytes)));
        if self.file.write_all(&bytes).is_ok() {
            self.data_bytes += bytes.len() as u32;
        }
        let _ = self.file.seek(SeekFrom::Start(0));
        let _ = self
            .file
            .write_all(&Self::header(rate, channels, self.data_bytes));
    }
}
