// SPDX-License-Identifier: GPL-2.0-or-later
//! Where a VM's sound goes on the host.
//!
//! - Linux: a sound server's command-line player (`pw-play` for PipeWire,
//!   `paplay` for PulseAudio, or ALSA's `aplay`), fed raw samples through
//!   a pipe, so building Innkeep needs no audio libraries.
//! - macOS and Windows: the system's audio output through cpal.
//! - `file:PATH`: a WAV file; `none`: nowhere.

use std::path::PathBuf;

use innkeep_core::audio::{AudioSink, NullSink, WavSink};

/// Parses an `--audio` value and opens the sink.
pub fn open(spec: &str) -> Result<(Box<dyn AudioSink>, String), String> {
    if let Some(path) = spec.strip_prefix("file:") {
        let path = PathBuf::from(path);
        let sink = WavSink::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        return Ok((Box::new(sink), format!("to {}", path.display())));
    }
    match spec {
        "none" => Ok((Box::new(NullSink), "muted".into())),
        "host" => host(),
        _ => Err(format!("audio `{spec}`: use host, none or file:PATH")),
    }
}

#[cfg(any(windows, target_os = "macos", innkeep_cpal))]
fn host() -> Result<(Box<dyn AudioSink>, String), String> {
    match cpal_sink::CpalSink::new() {
        Ok((s, name)) => Ok((Box::new(s), format!("to {name}"))),
        Err(e) => {
            eprintln!("[innkeep] no sound: {e}");
            Ok((Box::new(NullSink), "muted (no audio output)".into()))
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", innkeep_cpal)))]
fn host() -> Result<(Box<dyn AudioSink>, String), String> {
    Ok((Box::new(PipeSink::default()), "to the sound server".into()))
}

/// Plays through a command-line player, restarted when the format changes.
#[cfg(not(any(windows, target_os = "macos", innkeep_cpal)))]
#[derive(Default)]
pub struct PipeSink {
    child: Option<(std::process::Child, u32, u16)>,
    failed: bool,
}

#[cfg(not(any(windows, target_os = "macos", innkeep_cpal)))]
impl PipeSink {
    fn spawn(rate: u32, channels: u16) -> Option<std::process::Child> {
        use std::process::{Command, Stdio};
        let (r, c) = (rate.to_string(), channels.to_string());
        let candidates: [(&str, Vec<String>); 3] = [
            (
                "pw-play",
                vec![
                    "--format=s16".into(),
                    format!("--rate={r}"),
                    format!("--channels={c}"),
                    "-".into(),
                ],
            ),
            (
                "paplay",
                vec![
                    "--raw".into(),
                    "--format=s16le".into(),
                    format!("--rate={r}"),
                    format!("--channels={c}"),
                ],
            ),
            (
                "aplay",
                vec![
                    "-q".into(),
                    "-t".into(),
                    "raw".into(),
                    "-f".into(),
                    "S16_LE".into(),
                    "-r".into(),
                    r.clone(),
                    "-c".into(),
                    c.clone(),
                ],
            ),
        ];
        for (prog, args) in candidates {
            if let Ok(child) = Command::new(prog)
                .args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                return Some(child);
            }
        }
        None
    }
}

#[cfg(not(any(windows, target_os = "macos", innkeep_cpal)))]
impl AudioSink for PipeSink {
    fn play(&mut self, rate: u32, channels: u16, samples: &[i16]) {
        use std::io::Write;
        if self.failed {
            return;
        }
        if !matches!(&self.child, Some((_, r, c)) if *r == rate && *c == channels) {
            if let Some((mut old, _, _)) = self.child.take() {
                drop(old.stdin.take());
                let _ = old.wait();
            }
            match Self::spawn(rate, channels) {
                Some(c) => self.child = Some((c, rate, channels)),
                None => {
                    eprintln!(
                        "[innkeep] no sound: install pw-play (PipeWire), paplay (PulseAudio) or aplay (alsa-utils)"
                    );
                    self.failed = true;
                    return;
                }
            }
        }
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let ok = self
            .child
            .as_mut()
            .and_then(|(c, _, _)| c.stdin.as_mut())
            .is_some_and(|stdin| stdin.write_all(&bytes).is_ok());
        if !ok {
            eprintln!("[innkeep] the sound player stopped; the VM continues without sound");
            self.failed = true;
            self.child = None;
        }
    }
}

#[cfg(any(windows, target_os = "macos", innkeep_cpal))]
mod cpal_sink {
    use std::collections::VecDeque;
    use std::sync::{mpsc, Arc, Mutex};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use innkeep_core::audio::AudioSink;

    /// Most audio queued for the device (beyond this, the oldest is
    /// dropped so latency stays low).
    const MAX_QUEUE_SECONDS: f32 = 0.25;

    struct Queue {
        /// Samples at the device's rate and channel count.
        samples: VecDeque<f32>,
    }

    pub struct CpalSink {
        queue: Arc<Mutex<Queue>>,
        rate: u32,
        channels: u16,
        /// Resampler position carried between calls.
        pos: f64,
        last: Vec<f32>,
    }

    impl CpalSink {
        /// Opens the default output device. The cpal stream lives on its
        /// own thread (it isn't Send on every platform).
        pub fn new() -> Result<(Self, String), String> {
            let queue = Arc::new(Mutex::new(Queue {
                samples: VecDeque::new(),
            }));
            let (tx, rx) = mpsc::channel();
            let q = Arc::clone(&queue);
            std::thread::Builder::new()
                .name("audio-out".into())
                .spawn(move || {
                    let r = (|| -> Result<(cpal::Stream, u32, u16, String), String> {
                        let host = cpal::default_host();
                        let device = host
                            .default_output_device()
                            .ok_or("no audio output device")?;
                        let name = device.name().unwrap_or_else(|_| "audio output".into());
                        let supported =
                            device.default_output_config().map_err(|e| e.to_string())?;
                        let format = supported.sample_format();
                        let config: cpal::StreamConfig = supported.into();
                        let (rate, channels) = (config.sample_rate.0, config.channels);
                        let err = |e| eprintln!("[innkeep] audio output error: {e}");
                        let stream = match format {
                            cpal::SampleFormat::F32 => device.build_output_stream(
                                &config,
                                move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
                                    let mut q = q.lock().expect("audio queue");
                                    for o in out {
                                        *o = q.samples.pop_front().unwrap_or(0.0);
                                    }
                                },
                                err,
                                None,
                            ),
                            cpal::SampleFormat::I16 => device.build_output_stream(
                                &config,
                                move |out: &mut [i16], _: &cpal::OutputCallbackInfo| {
                                    let mut q = q.lock().expect("audio queue");
                                    for o in out {
                                        let v = q.samples.pop_front().unwrap_or(0.0);
                                        *o = (v * 32767.0) as i16;
                                    }
                                },
                                err,
                                None,
                            ),
                            f => return Err(format!("unsupported output format {f:?}")),
                        }
                        .map_err(|e| e.to_string())?;
                        stream.play().map_err(|e| e.to_string())?;
                        Ok((stream, rate, channels, name))
                    })();
                    match r {
                        Ok((stream, rate, channels, name)) => {
                            let _ = tx.send(Ok((rate, channels, name)));
                            // Keep the stream alive for the life of the VM.
                            let _keep = stream;
                            loop {
                                std::thread::park();
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            let (rate, channels, name) = rx.recv().map_err(|e| e.to_string())??;
            Ok((
                Self {
                    queue,
                    rate,
                    channels,
                    pos: 0.0,
                    last: Vec::new(),
                },
                name,
            ))
        }
    }

    impl AudioSink for CpalSink {
        fn play(&mut self, rate: u32, channels: u16, samples: &[i16]) {
            let (ic, oc) = (
                usize::from(channels.max(1)),
                usize::from(self.channels.max(1)),
            );
            let frames: Vec<Vec<f32>> = samples
                .chunks_exact(ic)
                .map(|f| f.iter().map(|&s| f32::from(s) / 32768.0).collect())
                .collect();
            if frames.is_empty() {
                return;
            }
            // Linear resampling from the guest's rate to the device's.
            let step = f64::from(rate) / f64::from(self.rate);
            let mut out = Vec::new();
            let prev = if self.last.len() == ic {
                self.last.clone()
            } else {
                frames[0].clone()
            };
            while self.pos < frames.len() as f64 {
                let i = self.pos.floor() as usize;
                let t = (self.pos - i as f64) as f32;
                let a = if i == 0 { &prev } else { &frames[i - 1] };
                let b = &frames[i];
                for c in 0..oc {
                    let src = c.min(ic - 1);
                    out.push(a[src] + (b[src] - a[src]) * t);
                }
                self.pos += step;
            }
            self.pos -= frames.len() as f64;
            self.last = frames.last().cloned().unwrap_or_default();
            let mut q = self.queue.lock().expect("audio queue");
            q.samples.extend(out);
            let max = (self.rate as f32 * oc as f32 * MAX_QUEUE_SECONDS) as usize;
            while q.samples.len() > max {
                q.samples.pop_front();
            }
        }

        fn stop(&mut self) {
            self.queue.lock().expect("audio queue").samples.clear();
            self.pos = 0.0;
            self.last.clear();
        }
    }
}
