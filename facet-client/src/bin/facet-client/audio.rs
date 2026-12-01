/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! The browser's sound: Opus packets (20 ms, 48 kHz stereo) are decoded into
//! a small jitter buffer that the system's default output device plays.
//! The device is opened when the first packet arrives.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use facet_proto::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE};

use crate::diag::log;

/// Buffered sound (stereo frames at 48 kHz) before playback starts, after
/// the buffer ran dry.
const START_FRAMES: usize = AUDIO_RATE as usize * 60 / 1000;
/// More than this is latency to drop (the network delivered a burst).
const MAX_FRAMES: usize = AUDIO_RATE as usize * 250 / 1000;

#[derive(Default)]
struct Buffer {
    /// Interleaved stereo samples at 48 kHz.
    samples: VecDeque<f32>,
    playing: bool,
    /// Fractional read position for resampling to the device rate.
    pos: f64,
}

pub struct Audio {
    tx: SyncSender<Vec<u8>>,
}

impl Audio {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::sync_channel(200);
        thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                if let Err(e) = run(rx) {
                    log(&format!("audio: {e}; the browser's sound is not played"));
                }
            })
            .expect("audio thread");
        Audio { tx }
    }

    /// Queues one Opus packet (dropped if the player is far behind).
    pub fn push(&self, packet: Vec<u8>) {
        let _ = self.tx.try_send(packet);
    }
}

fn run(rx: Receiver<Vec<u8>>) -> Result<(), String> {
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
    while let Ok(p) = rx.recv() {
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
            match open_output(buffer.clone()) {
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
        let n = match decoder.decode(&p, &mut pcm, false) {
            Ok(n) => n,
            Err(e) => {
                log(&format!("audio: bad packet: {e}"));
                continue;
            }
        };
        peak = pcm[..n * AUDIO_CHANNELS].iter().fold(peak, |m, s| m.max(s.unsigned_abs()));
        let mut b = buffer.lock().unwrap_or_else(|e| e.into_inner());
        b.samples.extend(pcm[..n * AUDIO_CHANNELS].iter().map(|&s| s as f32 / 32768.0));
        let frames = b.samples.len() / AUDIO_CHANNELS;
        if frames > MAX_FRAMES {
            let drop = (frames - START_FRAMES) * AUDIO_CHANNELS;
            b.samples.drain(..drop);
        }
        if !b.playing && b.samples.len() / AUDIO_CHANNELS >= START_FRAMES {
            b.playing = true;
        }
    }
    Ok(())
}

fn open_output(buffer: Arc<Mutex<Buffer>>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or("no audio output device")?;
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let channels = config.channels as usize;
    let step = AUDIO_RATE as f64 / config.sample_rate.0 as f64;
    log(&format!(
        "audio output: {} ({} Hz, {} channels, {format:?})",
        device.name().unwrap_or_default(),
        config.sample_rate.0,
        channels
    ));
    // Fills `out` (device frames) from the buffer, resampling linearly.
    let fill = move |out: &mut dyn FnMut(usize, f32), frames: usize| {
        let mut b = buffer.lock().unwrap_or_else(|e| e.into_inner());
        for f in 0..frames {
            let avail = b.samples.len() / AUDIO_CHANNELS;
            if !b.playing || avail < 2 {
                b.playing = false;
                for c in 0..channels {
                    out(f * channels + c, 0.0);
                }
                continue;
            }
            let i = b.pos as usize;
            let t = (b.pos - i as f64) as f32;
            let sample = |c: usize| {
                let a = b.samples[i * AUDIO_CHANNELS + c];
                let n = b.samples[(i + 1) * AUDIO_CHANNELS + c];
                a + (n - a) * t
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
