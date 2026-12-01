/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! What viewers are sent: the replay log of the current browser run, plus
//! per-viewer queues for things that are not replayed (audio, files, one-off
//! events).
//!
//! The log is kept compressed: every `SEGMENT` bytes of frames become one
//! independent zstd frame ("sealed segment"), which a joining viewer gets
//! as is (a zstd stream may consist of several frames). Only the newest
//! frames are kept uncompressed. The cap applies to what is stored, so it
//! lasts ~20-30 times longer than raw frames would.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use std::time::Duration;

pub type Frame = Arc<Vec<u8>>;

/// Raw log bytes collected before they are compressed into a segment.
const SEGMENT: usize = 4 << 20;

/// Compressed log frames, the first with absolute index `start`.
pub struct Segment {
    pub start: usize,
    pub data: Frame,
}

/// Audio packets a viewer may fall behind by before old ones are dropped
/// (~1 s); late audio is worse than a gap.
const LIVE_QUEUE: usize = 50;

/// Video frames a viewer may fall behind by (~0.25 s). A viewer that falls
/// further behind skips to the next keyframe, which is then requested.
const VIDEO_QUEUE: usize = 8;

#[derive(Default)]
pub struct Viewer {
    /// Frames that must arrive (events, files).
    pub queue: VecDeque<Frame>,
    /// Frames that may be dropped when the viewer is slow (audio).
    pub live: VecDeque<Frame>,
    /// Video frames (dropped up to a keyframe when the viewer is slow).
    pub video: VecDeque<Frame>,
    /// Video streams this viewer can decode (it got their last keyframe).
    pub video_synced: std::collections::HashSet<u64>,
    /// Log position up to which this viewer has been sent everything;
    /// only frames all viewers have are sealed into segments.
    pub next: usize,
}

#[derive(Default)]
pub struct Hub {
    /// Browser run; bumped when the browser (re)starts. Viewers of an older
    /// run are disconnected (their scene belongs to a dead browser).
    pub generation: u64,
    /// Replay log of this run: the sealed segments, then the newest frames
    /// uncompressed (`frames[i]` has absolute index `tail_base + i`).
    pub segments: Vec<Segment>,
    pub frames: Vec<Frame>,
    pub tail_base: usize,
    /// Absolute index of the first frame of the log.
    pub base: usize,
    /// Stored bytes (compressed segments + raw tail), against the cap.
    pub bytes: usize,
    tail_bytes: usize,
    /// The log outgrew its cap and was dropped: connected viewers continue,
    /// a new one needs a fresh browser run.
    pub truncated: bool,
    pub viewers: HashMap<u64, Viewer>,
}

impl Hub {
    pub fn end(&self) -> usize {
        self.tail_base + self.frames.len()
    }

    /// The log from absolute index `next` on, appended to `out`; `None` if
    /// that position is no longer (or not as such) available: dropped, or
    /// inside a segment sealed since (a viewer that far behind reconnects).
    pub fn read_from(&self, next: usize, out: &mut Vec<Out>) -> Option<usize> {
        if next < self.base {
            return None;
        }
        if next < self.tail_base {
            let i = self.segments.iter().position(|s| s.start == next)?;
            out.extend(self.segments[i..].iter().map(|s| Out::Sealed(s.data.clone())));
        }
        let from = next.max(self.tail_base) - self.tail_base;
        out.extend(self.frames[from..].iter().cloned().map(Out::Raw));
        Some(self.end())
    }

    fn clear_log(&mut self, base: usize) {
        self.segments.clear();
        self.frames.clear();
        self.base = base;
        self.tail_base = base;
        self.bytes = 0;
        self.tail_bytes = 0;
    }
}

/// What a viewer's connection writes: frames (into its zstd stream) or
/// sealed log segments (complete zstd frames, written as they are).
pub enum Out {
    Raw(Frame),
    Sealed(Frame),
}

pub struct Shared {
    hub: Mutex<Hub>,
    changed: Condvar,
    max_log: usize,
    /// Set when some viewer needs a keyframe of every video stream.
    pub want_keyframe: std::sync::atomic::AtomicBool,
}

impl Shared {
    pub fn new(max_log: usize) -> Self {
        Shared { hub: Mutex::new(Hub::default()), changed: Condvar::new(), max_log, want_keyframe: Default::default() }
    }

    pub fn lock(&self) -> MutexGuard<'_, Hub> {
        self.hub.lock().unwrap()
    }

    pub fn wait<'a>(&self, g: MutexGuard<'a, Hub>, timeout: Duration) -> MutexGuard<'a, Hub> {
        self.changed.wait_timeout(g, timeout).unwrap().0
    }

    pub fn notify(&self) {
        self.changed.notify_all();
    }

    /// Appends to the log of browser run `generation` (ignored for an older run).
    pub fn log(&self, generation: u64, frame: Vec<u8>) {
        let mut hub = self.lock();
        if hub.generation != generation {
            return;
        }
        hub.bytes += frame.len();
        hub.tail_bytes += frame.len();
        hub.frames.push(Arc::new(frame));
        if hub.tail_bytes >= SEGMENT {
            // Seal what every viewer already has (a viewer sent part of the
            // tail must get the rest as frames, not as a segment).
            let cut = hub.viewers.values().map(|v| v.next).min().unwrap_or(usize::MAX).clamp(hub.tail_base, hub.end());
            let n = cut - hub.tail_base;
            let raw_len: usize = hub.frames[..n].iter().map(|f| f.len()).sum();
            if raw_len >= SEGMENT / 2 {
                let mut raw = Vec::with_capacity(raw_len);
                for f in &hub.frames[..n] {
                    raw.extend_from_slice(f);
                }
                match zstd::bulk::compress(&raw, 3) {
                    Ok(data) => {
                        let start = hub.tail_base;
                        hub.bytes = hub.bytes - raw_len + data.len();
                        hub.tail_bytes -= raw_len;
                        hub.segments.push(Segment { start, data: Arc::new(data) });
                        hub.frames.drain(..n);
                        hub.tail_base = cut;
                    }
                    Err(e) => eprintln!("nvr-server: compressing the replay log: {e}"),
                }
            }
        }
        if hub.bytes > self.max_log {
            eprintln!(
                "nvr-server: replay log reached {} MiB; dropped (connected clients continue, a new one restarts the browser)",
                hub.bytes >> 20
            );
            let end = hub.end();
            hub.clear_log(end);
            hub.truncated = true;
        }
        drop(hub);
        self.notify();
    }

    /// Sends `frame` to every connected viewer; `live` frames may be dropped.
    pub fn broadcast(&self, frame: Frame, live: bool) {
        let mut hub = self.lock();
        for v in hub.viewers.values_mut() {
            if live {
                if v.live.len() >= LIVE_QUEUE {
                    v.live.pop_front();
                }
                v.live.push_back(frame.clone());
            } else {
                v.queue.push_back(frame.clone());
            }
        }
        drop(hub);
        self.notify();
    }

    /// Sends a frame of video stream `stream` to the viewers that can decode
    /// it; a viewer too far behind drops its queued video and waits for a
    /// keyframe (requested through `want_keyframe`).
    pub fn broadcast_video(&self, stream: u64, frame: Frame, keyframe: bool) {
        let mut hub = self.lock();
        let mut want = false;
        for v in hub.viewers.values_mut() {
            if keyframe {
                v.video_synced.insert(stream);
            } else if !v.video_synced.contains(&stream) {
                want = true;
                continue;
            }
            if v.video.len() >= VIDEO_QUEUE {
                v.video.clear();
                v.video_synced.clear();
                want = true;
                if !keyframe {
                    continue;
                }
                v.video_synced.insert(stream);
            }
            v.video.push_back(frame.clone());
        }
        drop(hub);
        if want {
            self.want_keyframe.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.notify();
    }

    /// Waits until every viewer's must-arrive queue is short (file transfers
    /// must not buffer a whole file per slow viewer).
    pub fn wait_for_queues(&self, max: usize) {
        let mut hub = self.lock();
        while hub.viewers.values().any(|v| v.queue.len() > max) {
            hub = self.wait(hub, Duration::from_millis(100));
        }
    }

    /// Starts browser run `generation`: empties the log, which disconnects
    /// the viewers of the previous run.
    pub fn new_generation(&self, generation: u64) {
        let mut hub = self.lock();
        hub.generation = generation;
        hub.clear_log(0);
        hub.truncated = false;
        drop(hub);
        self.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(n: usize) -> Vec<Vec<u8>> {
        // Compressible but not trivial: ~10 MiB in total.
        (0..n).map(|i| (0..20_000u32).map(|j| ((i as u32 * 7 + j / 13) % 251) as u8).collect()).collect()
    }

    fn collect(out: &[Out]) -> Vec<u8> {
        let mut all = Vec::new();
        for o in out {
            match o {
                Out::Raw(f) => all.extend_from_slice(f),
                Out::Sealed(z) => all.extend(zstd::decode_all(&z[..]).unwrap()),
            }
        }
        all
    }

    #[test]
    fn sealed_log_reads_back() {
        let shared = Shared::new(1 << 30);
        shared.new_generation(1);
        let fs = frames(500);
        for f in &fs {
            shared.log(1, f.clone());
        }
        let hub = shared.lock();
        assert!(hub.segments.len() >= 2, "segments: {}", hub.segments.len());
        assert!(hub.bytes < fs.iter().map(Vec::len).sum::<usize>() / 4);
        // From the start: everything, in order.
        let mut out = Vec::new();
        assert_eq!(hub.read_from(0, &mut out), Some(500));
        assert_eq!(collect(&out), fs.concat());
        // From a segment boundary and from inside the raw tail.
        let s1 = hub.segments[1].start;
        let mut out = Vec::new();
        hub.read_from(s1, &mut out).unwrap();
        assert_eq!(collect(&out), fs[s1..].concat());
        let mut out = Vec::new();
        hub.read_from(499, &mut out).unwrap();
        assert_eq!(collect(&out), fs[499]);
        // Inside a sealed segment: not available.
        assert!(hub.read_from(1, &mut Vec::new()).is_none());
    }

    #[test]
    fn viewer_position_is_not_sealed_away() {
        let shared = Shared::new(1 << 30);
        shared.new_generation(1);
        let fs = frames(500);
        for f in &fs[..10] {
            shared.log(1, f.clone());
        }
        shared.lock().viewers.insert(1, Viewer { next: 7, ..Default::default() });
        for f in &fs[10..] {
            shared.log(1, f.clone());
        }
        let hub = shared.lock();
        assert!(hub.segments.is_empty() || hub.segments.iter().all(|s| s.start < 7));
        let mut out = Vec::new();
        assert_eq!(hub.read_from(7, &mut out), Some(500));
        assert_eq!(collect(&out), fs[7..].concat());
    }

    #[test]
    fn cap_drops_the_log() {
        let shared = Shared::new(1 << 20);
        shared.new_generation(1);
        for f in frames(200) {
            shared.log(1, f);
        }
        let hub = shared.lock();
        assert!(hub.truncated);
        assert!(hub.read_from(0, &mut Vec::new()).is_none());
    }
}
