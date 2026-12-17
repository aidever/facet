/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Video: the recorder sends the planes of each `<video>` frame separately
//! (see `webrender::nvr::VideoPlane`); they are put together per frame and
//! encoded as H.264, one encoder per stream, on a worker thread. Only the
//! newest frame of a stream waits for the encoder: if encoding falls behind,
//! frames are skipped rather than delayed. When viewers fall behind (slow
//! or distant connections drop queued video), the bitrate goes down, and
//! back up once they keep up again.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use facet_proto::video::{encoded_size, planes_to_i420, PlaneInfo, VideoHeader};
use facet_proto::{frame, KIND_VIDEO};
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, FrameType, RateControlMode};
use openh264::formats::YUVBuffer;
use openh264::{OpenH264API, Timestamp};

use crate::hub::Shared;

/// Size of the fixed part of a `VideoPlane` message.
const PLANE_HEADER: usize = 28;
/// Encoder bits per pixel and frame (at 30 fps: 720p ~2.2 Mbit/s).
const BITS_PER_PIXEL: f64 = 0.08;
/// Lowest bitrate, as a share of the full one.
const MIN_QUALITY: f64 = 0.3;

type Plane = (PlaneInfo, Vec<u8>);

struct RawFrame {
    planes: Vec<Plane>,
}

#[derive(Default)]
struct State {
    generation: u64,
    /// Frames whose planes are still arriving, by external image id.
    assembling: HashMap<u64, (Instant, Vec<Option<Plane>>)>,
    /// Newest complete frame per stream, waiting for the encoder.
    pending: HashMap<u64, Arc<RawFrame>>,
}

pub struct Video {
    state: Mutex<State>,
    ready: Condvar,
}

impl Video {
    pub fn new(shared: Arc<Shared>) -> Arc<Video> {
        let v = Arc::new(Video { state: Mutex::default(), ready: Condvar::new() });
        let w = v.clone();
        thread::Builder::new().name("video".into()).spawn(move || w.encode_loop(&shared)).unwrap();
        v
    }

    /// A `VideoPlane` message from the recorder of browser run `generation`.
    pub fn push(&self, generation: u64, msg: &[u8]) {
        let Some(head) = msg.get(..PLANE_HEADER) else { return };
        let u64_at = |i: usize| u64::from_le_bytes(head[i..i + 8].try_into().unwrap());
        let u32_at = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
        let (key, ext, channel, count, sample_bytes) = (u64_at(0), u64_at(8), head[16] as usize, head[17] as usize, head[18]);
        let (width, height) = (u32_at(20), u32_at(24));
        let data = &msg[PLANE_HEADER..];
        let texels = width as usize * height as usize * sample_bytes as usize;
        if !matches!(count, 2 | 3) || channel >= count || !matches!(sample_bytes, 1 | 2) || texels == 0 {
            return;
        }
        let components = (data.len() / texels).clamp(1, 2) as u8;
        let info = PlaneInfo { key, width, height, sample_bytes, components };
        if data.len() < info.len() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        if st.generation != generation {
            *st = State { generation, ..Default::default() };
        }
        let now = Instant::now();
        st.assembling.retain(|_, (t, _)| now - *t < Duration::from_secs(2));
        let entry = st.assembling.entry(ext).or_insert_with(|| (now, vec![None; count]));
        if entry.1.len() != count {
            return;
        }
        entry.1[channel] = Some((info, data[..info.len()].to_vec()));
        if entry.1.iter().all(Option::is_some) {
            let (_, planes) = st.assembling.remove(&ext).unwrap();
            let planes: Vec<Plane> = planes.into_iter().flatten().collect();
            st.pending.insert(planes[0].0.key, Arc::new(RawFrame { planes }));
            drop(st);
            self.ready.notify_one();
        }
    }

    fn encode_loop(&self, shared: &Shared) {
        let mut streams: HashMap<u64, Stream> = HashMap::new();
        let mut generation = 0;
        let debug = std::env::var_os("FACET_DEBUG").is_some();
        let (mut stats_at, mut encoded, mut keyframes, mut repeats, mut busy) = (Instant::now(), 0u32, 0u32, 0u32, Duration::ZERO);
        let mut quality = 1.0f64;
        let mut drops = 0u32;
        let (mut checked, mut changed) = (Instant::now(), Instant::now());
        while !shared.closed() {
            if checked.elapsed() >= Duration::from_secs(2) {
                checked = Instant::now();
                let d = shared.video_drops.load(Ordering::Relaxed);
                let q = if d != drops {
                    (quality * 0.7).max(MIN_QUALITY)
                } else if quality < 1.0 && changed.elapsed() >= Duration::from_secs(5) {
                    (quality * 1.25).min(1.0)
                } else {
                    quality
                };
                drops = d;
                if q != quality {
                    eprintln!("facet-server: video quality {:.0}% ({})", q * 100.0, if q < quality { "viewers fall behind" } else { "viewers keep up" });
                    quality = q;
                    changed = Instant::now();
                }
            }
            let work = {
                let mut st = self.state.lock().unwrap();
                if st.pending.is_empty() {
                    st = self.ready.wait_timeout(st, Duration::from_millis(250)).unwrap().0;
                }
                if st.generation != generation {
                    generation = st.generation;
                    streams.clear();
                }
                std::mem::take(&mut st.pending)
            };
            let mut work: Vec<(u64, Arc<RawFrame>)> = work.into_iter().collect();
            if shared.want_keyframe.swap(false, Ordering::Relaxed) {
                // Every stream restarts with a keyframe; a paused video is
                // sent again so new viewers see its picture.
                for (k, s) in streams.iter_mut() {
                    s.force_keyframe = true;
                    if !work.iter().any(|(w, _)| w == k) {
                        if let Some(last) = &s.last {
                            repeats += 1;
                            work.push((*k, last.clone()));
                        }
                    }
                }
            }
            let watched = !shared.lock().viewers.is_empty();
            let encode_started = Instant::now();
            let had_work = !work.is_empty();
            for (key, raw) in work {
                let s = streams.entry(key).or_insert_with(Stream::new);
                s.used = Instant::now();
                s.last = Some(raw.clone());
                if !watched {continue;}
                let t = Instant::now();
                let out = s.encode(key, &raw, quality);
                busy += t.elapsed();
                if let Some((payload, keyframe)) = out {
                    encoded += 1;
                    keyframes += keyframe as u32;
                    shared.broadcast_video(key, Arc::new(frame(KIND_VIDEO, &payload)), keyframe);
                }
            }
            if debug && stats_at.elapsed() >= Duration::from_secs(10) {
                if encoded > 0 {
                    eprintln!(
                        "facet-server: video: {encoded} frames ({keyframes} keyframes, {repeats} repeats) in 10 s, encoder busy {} ms, {} streams",
                        busy.as_millis(),
                        streams.len()
                    );
                }
                (stats_at, encoded, keyframes, repeats, busy) = (Instant::now(), 0, 0, 0, Duration::ZERO);
            }
            // Idle streams: free the encoder soon, the last picture later.
            let now = Instant::now();
            streams.retain(|_, s| {
                if !watched || now - s.used > Duration::from_secs(10) {
                    s.enc = None;
                }
                now - s.used < Duration::from_secs(600)
            });
            shared.video_encoders.store(streams.values().filter(|s| s.enc.is_some()).count(), Ordering::Relaxed);
            // Delay this worker only. The producer keeps replacing pending
            // frames, including a paused video's final frame.
            let fps = shared.video_fps_limit.load(Ordering::Relaxed);
            if watched && had_work && fps > 0 {
                let interval = Duration::from_secs_f64(1.0 / fps as f64);
                thread::sleep(interval.saturating_sub(encode_started.elapsed()));
            }
        }
    }
}

struct Enc {
    encoder: Encoder,
    bps: u32,
    layout: Vec<PlaneInfo>,
    size: (u16, u16),
    start: Instant,
}

struct Stream {
    enc: Option<Enc>,
    last: Option<Arc<RawFrame>>,
    used: Instant,
    force_keyframe: bool,
}

impl Stream {
    fn new() -> Stream {
        Stream { enc: None, last: None, used: Instant::now(), force_keyframe: true }
    }

    /// Encodes a frame; the `KIND_VIDEO` payload and whether it is a keyframe.
    fn encode(&mut self, key: u64, raw: &RawFrame, quality: f64) -> Option<(Vec<u8>, bool)> {
        let layout: Vec<PlaneInfo> = raw.planes.iter().map(|(p, _)| *p).collect();
        let size = encoded_size(layout[0].width, layout[0].height);
        let bps = (size.0 as f64 * size.1 as f64 * 30.0 * BITS_PER_PIXEL * quality).clamp(200_000.0, 6_000_000.0) as u32;
        // A new bitrate takes a new encoder (and a keyframe).
        if self.enc.as_ref().is_some_and(|e| e.layout != layout || e.bps.abs_diff(bps) > e.bps / 8) {
            self.enc = None;
        }
        if self.enc.is_none() {
            let config = EncoderConfig::new()
                .bitrate(BitRate::from_bps(bps))
                .max_frame_rate(FrameRate::from_hz(60.0))
                .rate_control_mode(RateControlMode::Bitrate)
                .skip_frames(false);
            let encoder = match Encoder::with_api_config(OpenH264API::from_source(), config) {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("facet-server: video encoder: {e}");
                    return None;
                }
            };
            eprintln!("facet-server: video stream {}x{} -> {}x{} at {} kbit/s", layout[0].width, layout[0].height, size.0, size.1, bps / 1000);
            self.enc = Some(Enc { encoder, bps, layout: layout.clone(), size, start: Instant::now() });
            self.force_keyframe = true;
        }
        let enc = self.enc.as_mut().unwrap();
        let (w, h) = (enc.size.0 as usize, enc.size.1 as usize);
        let planes: Vec<(PlaneInfo, &[u8])> = raw.planes.iter().map(|(p, d)| (*p, &d[..])).collect();
        let i420 = planes_to_i420(&planes, w, h)?;
        if std::mem::take(&mut self.force_keyframe) {
            enc.encoder.force_intra_frame();
        }
        let at = Timestamp::from_millis(enc.start.elapsed().as_millis() as u64);
        let bits = match enc.encoder.encode_at(&YUVBuffer::from_vec(i420, w, h), at) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("facet-server: video encode: {e}");
                self.enc = None;
                return None;
            }
        };
        let keyframe = matches!(bits.frame_type(), FrameType::IDR | FrameType::I);
        let data = bits.to_vec();
        if data.is_empty() {
            return None;
        }
        let header = VideoHeader { stream: key, keyframe, width: enc.size.0, height: enc.size.1, planes: layout };
        Some((header.encode(&data), keyframe))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use facet_proto::video::{i420_to_plane, I420};
    use openh264::formats::YUVSource;

    fn plane_msg(key: u64, ext: u64, channel: u8, count: u8, w: u32, h: u32, fill: impl Fn(u32, u32) -> u8) -> Vec<u8> {
        let mut m = Vec::new();
        m.extend_from_slice(&key.to_le_bytes());
        m.extend_from_slice(&ext.to_le_bytes());
        m.extend_from_slice(&[channel, count, 1, 0]);
        m.extend_from_slice(&w.to_le_bytes());
        m.extend_from_slice(&h.to_le_bytes());
        for y in 0..h {
            for x in 0..w {
                m.push(fill(x, y));
            }
        }
        m
    }

    #[test]
    fn i420_frame_survives_encoding() {
        let video = Video { state: Mutex::default(), ready: Condvar::new() };
        let (w, h) = (321u32, 181u32);
        let (cw, ch) = (161u32, 91u32);
        video.push(1, &plane_msg(10, 99, 0, 3, w, h, |x, y| ((x + y) % 200 + 20) as u8));
        video.push(1, &plane_msg(11, 99, 1, 3, cw, ch, |_, _| 90));
        assert!(video.state.lock().unwrap().pending.is_empty(), "incomplete frame");
        video.push(1, &plane_msg(12, 99, 2, 3, cw, ch, |_, _| 170));
        let raw = video.state.lock().unwrap().pending.remove(&10).expect("assembled");

        let mut s = Stream::new();
        let (payload, keyframe) = s.encode(10, &raw, 1.0).unwrap();
        assert!(keyframe);
        let (head, h264) = VideoHeader::decode(&payload).unwrap();
        assert_eq!((head.width, head.height), (320, 180));
        assert_eq!(head.planes.iter().map(|p| p.key).collect::<Vec<_>>(), vec![10, 11, 12]);

        let mut dec = openh264::decoder::Decoder::new().unwrap();
        let pic = dec.decode(h264).unwrap().expect("picture");
        let (ys, us, _) = pic.strides();
        let i420 = I420 { width: 320, height: 180, y: pic.y(), u: pic.u(), v: pic.v(), y_stride: ys, uv_stride: us };
        let y = i420_to_plane(&i420, &head.planes[0], 0);
        let u = i420_to_plane(&i420, &head.planes[1], 1);
        let v = i420_to_plane(&i420, &head.planes[2], 2);
        assert_eq!((y.len(), u.len(), v.len()), ((w * h) as usize, (cw * ch) as usize, (cw * ch) as usize));
        let near = |a: u8, b: u8| (a as i32 - b as i32).abs() <= 12;
        assert!(near(u[500], 90) && near(v[500], 170), "chroma {} {}", u[500], v[500]);
        assert!(near(y[(50 * w + 60) as usize], 130), "luma {}", y[(50 * w + 60) as usize]);
        // A second frame is a P frame.
        let (_, keyframe) = s.encode(10, &raw, 1.0).unwrap();
        assert!(!keyframe);
    }
}
