/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! The browser's sound: Opus packets (20 ms, 48 kHz stereo) are decoded into
//! a small jitter buffer that the system's default output device plays.
//! The device is opened when the first packet arrives.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use facet_proto::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE};

use crate::diag::log;

/// Minimum buffered sound before playback starts (40 ms at 48 kHz).
const MIN_START_FRAMES: usize = AUDIO_RATE as usize * 40 / 1000;
/// Maximum adaptive jitter target after repeated underruns (100 ms).
const MAX_START_FRAMES: usize = AUDIO_RATE as usize * 100 / 1000;
/// Step added to the jitter target on an underrun (10 ms).
const UNDERRUN_STEP: usize = AUDIO_RATE as usize * 10 / 1000;
/// Crossfade window (4 ms at 48 kHz) when splicing out excess queued latency.
const SPLICE_FRAMES: usize = AUDIO_RATE as usize * 4 / 1000;
/// More than this is latency to drop (the network delivered a burst).
const MAX_FRAMES: usize = AUDIO_RATE as usize * 220 / 1000;

struct Buffer {
    /// Interleaved stereo samples at 48 kHz.
    samples: VecDeque<f32>,
    playing: bool,
    /// Fractional read position for resampling to the device rate.
    pos: f64,
    /// Adaptive prefill target (frames at 48 kHz).
    target_frames: usize,
    /// Consecutive frames played without underrun (for shrinking `target_frames`).
    stable_frames: usize,
    /// Smoothed output gain (0..=1) for click-free start, underrun, and mute.
    gain: f32,
}

impl Default for Buffer {
    fn default() -> Self {
        Buffer {
            samples: VecDeque::new(),
            playing: false,
            pos: 0.0,
            target_frames: MIN_START_FRAMES,
            stable_frames: 0,
            gain: 0.0,
        }
    }
}

pub struct Audio {
    tx: SyncSender<(Option<u32>, Vec<u8>)>,
    muted: Arc<AtomicBool>,
}

impl Audio {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::sync_channel(200);
        let muted = Arc::new(AtomicBool::new(false));
        let muted_rx = muted.clone();
        thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                if let Err(e) = run(rx, muted_rx) {
                    log(&format!("audio: {e}; the browser's sound is not played"));
                }
            })
            .expect("audio thread");
        Audio { tx, muted }
    }

    /// Queues one Opus packet (dropped if the player is far behind).
    pub fn push(&self, packet: Vec<u8>) {
        let _ = self.tx.try_send((None, packet));
    }

    /// Queues one sequenced Opus packet from QUIC datagrams (enables Opus
    /// in-band FEC and packet-loss concealment on sequence gaps).
    pub fn push_seq(&self, seq: u32, packet: Vec<u8>) {
        let _ = self.tx.try_send((Some(seq), packet));
    }

    /// Toggles local client-side mute and returns the new muted state.
    pub fn toggle_mute(&self) -> bool {
        let next = !self.muted.load(Ordering::Relaxed);
        self.muted.store(next, Ordering::Relaxed);
        next
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }
}

fn run(rx: Receiver<(Option<u32>, Vec<u8>)>, muted: Arc<AtomicBool>) -> Result<(), String> {
    let mut decoder = opus::Decoder::new(AUDIO_RATE, opus::Channels::Stereo).map_err(|e| format!("opus: {e}"))?;
    let mut pcm = vec![0i16; AUDIO_FRAME * AUDIO_CHANNELS * 6];
    let buffer = Arc::new(Mutex::new(Buffer::default()));
    // The output device is opened when sound arrives, and again later if
    // that failed (no device yet, headphones plugged in afterwards ...).
    let mut stream: Option<cpal::Stream> = None;
    let mut next_try = Instant::now();
    let mut reported = false;
    // Logged every 10 s while sound arrives: packets and peak level.
    let (mut packets, mut peak, mut since) = (0u32, 0u16, Instant::now());
    let mut last_seq: Option<u32> = None;
    while let Ok((seq, p)) = rx.recv() {
        if packets == 0 {
            since = Instant::now();
        }
        packets += 1;
        if since.elapsed() >= Duration::from_secs(10) {
            log(&format!(
                "audio: {:.1} packets/s, peak {:.0}%, playing {}",
                packets as f64 / since.elapsed().as_secs_f64(),
                peak as f64 / 327.68,
                stream.is_some()
            ));
            (packets, peak, since) = (0, 0, Instant::now());
        }
        if stream.is_none() {
            if Instant::now() < next_try {
                continue;
            }
            match open_output(buffer.clone(), muted.clone()) {
                Ok(s) => stream = Some(s),
                Err(e) => {
                    if !reported {
                        log(&format!("audio: {e}; the browser's sound is not played (retrying)"));
                        reported = true;
                    }
                    next_try = Instant::now() + Duration::from_secs(5);
                    continue;
                }
            }
        }
        // Sequenced QUIC audio: drop late/duplicate packets and recover lost
        // frames via Opus PLC + in-band FEC before decoding the current packet.
        let mut recovered: Vec<f32> = Vec::new();
        if let Some(s) = seq {
            if let Some(prev) = last_seq {
                let diff = s.wrapping_sub(prev) as i32;
                if diff <= 0 {
                    continue;
                }
                let gap = (diff - 1) as u32;
                if gap >= 1 && gap <= 4 {
                    for _ in 0..(gap - 1) {
                        if let Ok(n) = decoder.decode(&[], &mut pcm[..AUDIO_FRAME * AUDIO_CHANNELS], false) {
                            recovered.extend(pcm[..n * AUDIO_CHANNELS].iter().map(|&v| v as f32 / 32768.0));
                        }
                    }
                    if let Ok(n) = decoder.decode(&p, &mut pcm[..AUDIO_FRAME * AUDIO_CHANNELS], true) {
                        recovered.extend(pcm[..n * AUDIO_CHANNELS].iter().map(|&v| v as f32 / 32768.0));
                    }
                }
            }
            last_seq = Some(s);
        } else {
            last_seq = None;
        }
        let n = match decoder.decode(&p, &mut pcm, false) {
            Ok(n) => n,
            Err(e) => {
                log(&format!("audio: bad packet: {e}"));
                continue;
            }
        };
        peak = pcm[..n * AUDIO_CHANNELS].iter().fold(peak, |m, s| m.max(s.unsigned_abs()));
        let mut b = buffer.lock().unwrap_or_else(|e| e.into_inner());
        if !recovered.is_empty() {
            b.samples.extend(recovered);
        }
        b.samples.extend(pcm[..n * AUDIO_CHANNELS].iter().map(|&s| s as f32 / 32768.0));
        let frames = b.samples.len() / AUDIO_CHANNELS;
        if frames > MAX_FRAMES {
            let drop_frames = frames - b.target_frames;
            // Crossfade the splice boundary over ~4 ms so latency trimming
            // does not produce an audible click.
            let xfade = SPLICE_FRAMES.min(drop_frames).min(b.target_frames);
            for i in 0..xfade {
                let t = i as f32 / xfade as f32;
                for c in 0..AUDIO_CHANNELS {
                    let old = b.samples[i * AUDIO_CHANNELS + c];
                    let dst_idx = (drop_frames + i) * AUDIO_CHANNELS + c;
                    let new = b.samples[dst_idx];
                    b.samples[dst_idx] = old * (1.0 - t) + new * t;
                }
            }
            b.samples.drain(..drop_frames * AUDIO_CHANNELS);
            b.pos = 0.0;
        }
        if !b.playing && b.samples.len() / AUDIO_CHANNELS >= b.target_frames {
            b.playing = true;
        }
    }
    Ok(())
}

fn open_output(buffer: Arc<Mutex<Buffer>>, muted: Arc<AtomicBool>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or("no audio output device")?;
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let channels = config.channels as usize;
    let step = AUDIO_RATE as f64 / config.sample_rate.0 as f64;
    // ~4 ms smooth gain ramp per device sample.
    let ramp = (1.0 / (config.sample_rate.0 as f32 * 0.004)).clamp(0.001, 0.05);
    let shrink_after = config.sample_rate.0 as usize * 5;
    log(&format!(
        "audio output: {} ({} Hz, {} channels, {format:?})",
        device.name().unwrap_or_default(),
        config.sample_rate.0,
        channels
    ));
    // Fills `out` (device frames) from the buffer, resampling linearly.
    let fill = move |out: &mut dyn FnMut(usize, f32), frames: usize| {
        let mut b = buffer.lock().unwrap_or_else(|e| e.into_inner());
        let is_muted = muted.load(Ordering::Relaxed);
        for f in 0..frames {
            let avail = b.samples.len() / AUDIO_CHANNELS;
            if !b.playing || avail < 2 {
                if b.playing {
                    // Underrun: adaptively widen jitter target slightly.
                    b.playing = false;
                    b.target_frames = (b.target_frames + UNDERRUN_STEP).min(MAX_START_FRAMES);
                    b.stable_frames = 0;
                }
                b.gain = (b.gain - ramp).max(0.0);
                for c in 0..channels {
                    out(f * channels + c, 0.0);
                }
                continue;
            }
            let target_gain = if is_muted { 0.0 } else { 1.0 };
            if b.gain < target_gain {
                b.gain = (b.gain + ramp).min(target_gain);
            } else if b.gain > target_gain {
                b.gain = (b.gain - ramp).max(target_gain);
            }
            let i = b.pos as usize;
            let t = (b.pos - i as f64) as f32;
            let sample = |c: usize| {
                let a = b.samples[i * AUDIO_CHANNELS + c];
                let n = b.samples[(i + 1) * AUDIO_CHANNELS + c];
                (a + (n - a) * t) * b.gain
            };
            let (l, r) = (sample(0), sample(1));
            for c in 0..channels {
                let v = match (channels, c) {
                    (1, _) => (l + r) * 0.5,
                    (_, 0) => l,
                    (_, 1) => r,
                    _ => 0.0,
                };
                out(f * channels + c, v);
            }
            b.pos += step;
            let used = b.pos as usize;
            if used > 0 {
                let used = used.min(avail - 1);
                b.samples.drain(..used * AUDIO_CHANNELS);
                b.pos -= used as f64;
            }
            b.stable_frames += 1;
            if b.stable_frames >= shrink_after {
                b.stable_frames = 0;
                if b.target_frames > MIN_START_FRAMES {
                    b.target_frames = b.target_frames.saturating_sub(UNDERRUN_STEP / 2).max(MIN_START_FRAMES);
                }
            }
        }
    };
    let err = |e| log(&format!("audio stream: {e}"));
    let stream = match format {
        cpal::SampleFormat::F32 => device.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                let n = data.len() / channels;
                fill(&mut |i, v| data[i] = v, n)
            },
            err,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_output_stream(
            &config,
            move |data: &mut [i16], _| {
                let n = data.len() / channels;
                fill(&mut |i, v| data[i] = (v.clamp(-1.0, 1.0) * 32767.0) as i16, n)
            },
            err,
            None,
        ),
        cpal::SampleFormat::U16 => device.build_output_stream(
            &config,
            move |data: &mut [u16], _| {
                let n = data.len() / channels;
                fill(&mut |i, v| data[i] = ((v.clamp(-1.0, 1.0) + 1.0) * 32767.5) as u16, n)
            },
            err,
            None,
        ),
        other => return Err(format!("unsupported sample format {other:?}")),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}
