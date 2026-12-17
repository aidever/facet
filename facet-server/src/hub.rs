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

use std::time::{Duration, Instant};

pub type Frame = Arc<Vec<u8>>;

/// Raw log bytes collected before they are compressed into a segment.
const SEGMENT: usize = 4 << 20;

/// Compressed log frames, the first with absolute index `start`.
pub struct Segment {
    pub start: usize,
    pub data: Frame,
}

/// Growth of the stored log (beyond the size of the last compaction result)
/// that triggers a compaction.
const COMPACT_MIN: usize = 8 << 20;
/// Minimum time between compaction attempts.
const COMPACT_RETRY: Duration = Duration::from_secs(20);

/// Audio packets a viewer may fall behind by before old ones are dropped
/// (~1 s); late audio is worse than a gap.
const LIVE_QUEUE: usize = 50;

/// Video frames a viewer may fall behind by (~0.25 s). A viewer that falls
/// further behind skips to the next keyframe, which is then requested.
const VIDEO_QUEUE: usize = 8;

#[derive(Default)]
pub struct Viewer {
    pub needs_replay: bool,
    // Unsent range [next, tail_base) pinned across forced checkpoints.
    // Payloads share the original Arcs until the connection drains them.
    pub(super) pending_log: Vec<Out>,
    /// Frames that must arrive promptly (events, pongs).
    pub queue: VecDeque<Frame>,
    /// Low-priority download frames (`KIND_FILE`), sent when pictures are idle.
    pub files: VecDeque<Frame>,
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
    pub checkpoints: u64,
    pub forced_checkpoints: u64,
    reserve: checkpoint::Reserve,
    /// Browser run; bumped when the browser (re)starts. Viewers of an older
    /// run are disconnected (their scene belongs to a dead browser).
    pub generation: u64,
    /// Replay log of this run: the sealed segments, then the newest frames
    /// uncompressed (`frames[i]` has absolute index `tail_base + i`).
    pub segments: Vec<Segment>,
    pub frames: Vec<Frame>,
    /// When each frame of `frames` was logged (how long a viewer waits).
    times: Vec<Instant>,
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
    /// Bumped whenever the log is emptied (a running compaction is void).
    epoch: u64,
    /// The end of the log prefix being compacted; sealing does not cross it.
    compact_cut: Option<usize>,
    /// Stored bytes right after the last compaction.
    compacted_bytes: usize,
    last_compaction: Option<Instant>,
    /// Font files of this run by SHA-256, as `KIND_FONT_DATA` frames.
    pub fonts: HashMap<[u8; 32], Frame>,
}

impl Hub {
    pub fn end(&self) -> usize {
        self.tail_base + self.frames.len()
    }

    /// How long the oldest frame a viewer at `next` has not been sent has
    /// been waiting; `None` when it has everything or is inside the sealed
    /// part (a joining viewer's replay).
    pub fn lag(&self, next: usize) -> Option<Duration> {
        let i = next.checked_sub(self.tail_base)?;
        self.times.get(i).map(|t| t.elapsed())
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

    pub fn read_for(&mut self, id: u64, next: usize, out: &mut Vec<Out>) -> Option<usize> {
        let viewer = self.viewers.get_mut(&id)?;
        if viewer.needs_replay || viewer.next != next {
            return None;
        }
        let from = if viewer.pending_log.is_empty() {
            next
        } else {
            out.append(&mut viewer.pending_log);
            self.tail_base
        };
        self.read_from(from, out)
    }

    fn clear_log(&mut self, base: usize) {
        for v in self.viewers.values_mut() {
            v.pending_log.clear();
        }
        self.segments.clear();
        self.reserve = Default::default();
        self.frames.clear();
        self.times.clear();
        self.base = base;
        self.tail_base = base;
        self.bytes = 0;
        self.tail_bytes = 0;
        self.epoch += 1;
        self.compact_cut = None;
        self.compacted_bytes = 0;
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
    workspace_writer: Option<Mutex<()>>,
    checkpoint_target: std::sync::atomic::AtomicUsize,
    rebuilding: std::sync::atomic::AtomicBool,
    /// Set when some viewer needs a keyframe of every video stream.
    pub want_keyframe: std::sync::atomic::AtomicBool,
    /// The browser was closed: its sound and video threads end.
    closed: std::sync::atomic::AtomicBool,
    /// Times a viewer fell so far behind that its queued video was dropped
    /// (the encoder lowers the quality when this goes up).
    pub video_fps_limit: std::sync::atomic::AtomicU32,
    pub video_encoders: std::sync::atomic::AtomicUsize,
    pub video_drops: std::sync::atomic::AtomicU32,
}

mod checkpoint;

impl Shared {
    pub fn new(max_log: usize) -> Self {
        Shared {
            hub: Mutex::new(Hub::default()),
            changed: Condvar::new(),
            max_log,
            workspace_writer: None,
            rebuilding: Default::default(),
            checkpoint_target: std::sync::atomic::AtomicUsize::new(max_log),
            want_keyframe: Default::default(),
            closed: Default::default(),
            video_fps_limit: Default::default(),
            video_encoders: Default::default(),
            video_drops: Default::default(),
        }
    }

    pub fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify();
    }

    pub fn closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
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
        if self.workspace_writer.is_some() { return self.transaction(generation, vec![frame]); }
        let mut hub = self.lock();
        if hub.generation != generation {
            return;
        }
        hub.bytes += frame.len();
        hub.tail_bytes += frame.len();
        hub.frames.push(Arc::new(frame));
        hub.times.push(Instant::now());
        let max_log = self.max_log;
        if hub.tail_bytes >= SEGMENT {
            // Seal what every viewer already has (a viewer sent part of the
            // tail must get the rest as frames, not as a segment).
            let mut cut = hub.viewers.values().map(|v| v.next).min().unwrap_or(usize::MAX).clamp(hub.tail_base, hub.end());
            // A segment must not straddle the end of a prefix being compacted.
            if let Some(c) = hub.compact_cut.filter(|c| *c > hub.tail_base) {
                cut = cut.min(c);
            }
            let n = cut - hub.tail_base;
            let raw_len: usize = hub.frames[..n].iter().map(|f| f.len()).sum();
            if raw_len >= SEGMENT / 2 {
                // Drain the slice under the lock and compress outside the lock so
                // live viewers and incoming frames never stall on zstd sealing.
                let drained_frames: Vec<Frame> = hub.frames.drain(..n).collect();
                let drained_times: Vec<Instant> = hub.times.drain(..n).collect();
                let start = hub.tail_base;
                hub.tail_bytes -= raw_len;
                hub.tail_base = cut;
                let gen_now = hub.generation;
                drop(hub);

                let mut raw = Vec::with_capacity(raw_len);
                for f in &drained_frames {
                    raw.extend_from_slice(f);
                }
                match zstd::bulk::compress(&raw, 1) {
                    Ok(data) => {
                        let mut hub = self.lock();
                        if hub.generation == gen_now && !hub.truncated && hub.tail_base >= cut {
                            hub.segments.push(Segment { start, data: Arc::new(data) });
                            hub.bytes = hub.segments.iter().map(|s| s.data.len()).sum::<usize>() + hub.tail_bytes;
                            if hub.bytes > max_log {
                                eprintln!(
                                    "facet-server: replay log reached {} MiB; dropped (connected clients continue, a new one restarts the browser)",
                                    hub.bytes >> 20
                                );
                                let end = hub.end();
                                hub.clear_log(end);
                                hub.truncated = true;
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("facet-server: compressing the replay log: {e}");
                        let mut hub = self.lock();
                        if hub.generation == gen_now && !hub.truncated && hub.tail_base == cut {
                            let old_tail = std::mem::take(&mut hub.frames);
                            let old_times = std::mem::take(&mut hub.times);
                            let mut restored = drained_frames;
                            restored.extend(old_tail);
                            let mut restored_times = drained_times;
                            restored_times.extend(old_times);
                            hub.frames = restored;
                            hub.times = restored_times;
                            hub.tail_base = start;
                            hub.tail_bytes += raw_len;
                            hub.bytes = hub.segments.iter().map(|s| s.data.len()).sum::<usize>() + hub.tail_bytes;
                        }
                    }
                }
                self.notify();
                return;
            }
        }
        if hub.bytes > max_log {
            eprintln!(
                "facet-server: replay log reached {} MiB; dropped (connected clients continue, a new one restarts the browser)",
                hub.bytes >> 20
            );
            let end = hub.end();
            hub.clear_log(end);
            hub.truncated = true;
        }
        drop(hub);
        self.notify();
    }

    /// Keeps a font file of browser run `generation` for the viewers.
    pub fn add_font(&self, generation: u64, hash: [u8; 32], data: Vec<u8>) {
        let mut hub = self.lock();
        if hub.generation == generation {
            hub.fonts.entry(hash).or_insert_with(|| {
                let mut p = hash.to_vec();
                p.extend_from_slice(&data);
                Arc::new(facet_proto::frame(facet_proto::KIND_FONT_DATA, &p))
            });
        }
    }

    /// Starts compacting the log in the background once it has grown enough
    /// since the last compaction (see `compact`). Only the part every viewer
    /// already has is compacted, so nobody's position moves.
    pub fn maybe_compact(self: &Arc<Self>, generation: u64) {
        if std::env::var_os("FACET_NO_COMPACT").is_some() {
            return;
        }
        let mut hub = self.lock();
        let grown = hub.bytes > hub.compacted_bytes + COMPACT_MIN.max(hub.compacted_bytes);
        if hub.generation != generation
            || hub.truncated
            || hub.compact_cut.is_some()
            || !grown
            || hub.last_compaction.is_some_and(|t| t.elapsed() < COMPACT_RETRY)
        {
            return;
        }
        let cut = hub.viewers.values().map(|v| v.next).min().unwrap_or(usize::MAX).min(hub.end());
        let at_boundary = cut >= hub.tail_base || hub.segments.iter().any(|s| s.start == cut);
        if cut < hub.base + 2 || !at_boundary {
            return;
        }
        let segments: Vec<Frame> = hub.segments.iter().filter(|s| s.start < cut).map(|s| s.data.clone()).collect();
        let tail: Vec<Frame> = hub.frames[..cut.saturating_sub(hub.tail_base)].to_vec();
        let (epoch, base) = (hub.epoch, hub.base);
        hub.compact_cut = Some(cut);
        hub.last_compaction = Some(Instant::now());
        drop(hub);

        let shared = self.clone();
        std::thread::spawn(move || {
            let t = Instant::now();
            let result = (|| -> std::io::Result<Vec<Vec<u8>>> {
                let mut c = crate::compact::Compactor::default();
                for z in &segments {
                    c.frames(&zstd::decode_all(&z[..])?)?;
                }
                for f in &tail {
                    c.frame(f)?;
                }
                Ok(c.finish())
            })();
            let frames = match result {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("facet-server: compacting the replay log: {e}");
                    let mut hub = shared.lock();
                    if hub.epoch == epoch {
                        hub.compact_cut = None;
                    }
                    return;
                }
            };
            let k = frames.len();
            let data = match zstd::bulk::compress(&frames.concat(), 3) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("facet-server: compressing the compacted log: {e}");
                    Vec::new()
                }
            };
            let mut hub = shared.lock();
            if hub.epoch != epoch {
                return;
            }
            hub.compact_cut = None;
            // Someone joined meanwhile (and is reading the old prefix), or
            // compaction did not pay off.
            if data.is_empty() || hub.base != base || hub.viewers.values().any(|v| v.next < cut) || k >= cut - base {
                return;
            }
            let before = hub.bytes;
            hub.segments.retain(|s| s.start >= cut);
            if hub.tail_base < cut {
                let n = cut - hub.tail_base;
                let removed: usize = hub.frames[..n].iter().map(|f| f.len()).sum();
                hub.tail_bytes -= removed;
                hub.frames.drain(..n);
                hub.times.drain(..n);
                hub.tail_base = cut;
            }
            hub.segments.insert(0, Segment { start: cut - k, data: Arc::new(data) });
            hub.base = cut - k;
            hub.bytes = hub.segments.iter().map(|s| s.data.len()).sum::<usize>() + hub.tail_bytes;
            hub.compacted_bytes = hub.bytes;
            eprintln!(
                "facet-server: compacted the replay log ({} frames): {} -> {} MiB in {:.1} s",
                cut - base,
                before >> 20,
                hub.bytes >> 20,
                t.elapsed().as_secs_f32()
            );
        });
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
                self.video_drops.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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

    /// Sends a low-priority download frame (`KIND_FILE`) to every connected viewer.
    pub fn broadcast_file(&self, frame: Frame) {
        let mut hub = self.lock();
        for v in hub.viewers.values_mut() {
            v.files.push_back(frame.clone());
        }
        drop(hub);
        self.notify();
    }

    /// Waits until every viewer's low-priority file queue is short (file transfers
    /// must not buffer a whole file per slow viewer).
    pub fn wait_for_file_queues(&self, max: usize) {
        let mut hub = self.lock();
        while !self.closed() && hub.viewers.values().any(|v| v.files.len() > max) {
            hub = self.wait(hub, Duration::from_millis(50));
        }
    }

    /// Starts browser run `generation`: empties the log, which disconnects
    /// the viewers of the previous run.
    pub fn new_generation(&self, generation: u64) {
        let mut hub = self.lock();
        hub.generation = generation;
        hub.clear_log(0);
        hub.checkpoints=0;
        hub.forced_checkpoints=0;
        hub.fonts.clear();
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

    pub(super) fn collect(out: &[Out]) -> Vec<u8> {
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
    fn compaction_keeps_positions() {
        let shared = Arc::new(Shared::new(1 << 30));
        shared.new_generation(1);
        // Events only: the compacted log is the newest of each type.
        let ev = |t: &str, i: usize| {
            let mut x = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) + 1;
            let pad: String = (0..4000)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    char::from(b'a' + (x % 26) as u8)
                })
                .collect();
            facet_proto::frame(facet_proto::KIND_EVENT, serde_json::json!({"t": t, "s": i, "pad": pad}).to_string().as_bytes())
        };
        for i in 0..4000 {
            shared.log(1, ev(if i % 2 == 0 { "title" } else { "popups" }, i));
        }
        // A viewer partway in (at a segment start, where viewers' positions
        // are): only what it has is compacted.
        let p = shared.lock().segments.last().unwrap().start;
        assert!(p > 1000);
        shared.lock().viewers.insert(1, Viewer { next: p, ..Default::default() });
        shared.lock().compacted_bytes = 0;
        let before = shared.lock().bytes;
        assert!(before > COMPACT_MIN, "{before}");
        shared.maybe_compact(1);
        let t = Instant::now();
        while shared.lock().compact_cut.is_some() {
            assert!(t.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
        }
        let hub = shared.lock();
        assert_eq!(hub.base, p - 2, "two frames: newest title and popups");
        let mut out = Vec::new();
        assert_eq!(hub.read_from(hub.base, &mut out), Some(4000));
        let all = collect(&out);
        let mut c = crate::compact::Compactor::default();
        c.frames(&all).unwrap();
        assert_eq!(c.frames_in, 2 + 4000 - p);
        // The viewer goes on where it was.
        let mut out = Vec::new();
        assert_eq!(hub.read_from(p, &mut out), Some(4000));
        assert_eq!(collect(&out), (p..4000).flat_map(|i| ev(if i % 2 == 0 { "title" } else { "popups" }, i)).collect::<Vec<u8>>());
        // Newest of each, in log order.
        let first: serde_json::Value = serde_json::from_slice(&all[5..5 + u32::from_le_bytes(all[1..5].try_into().unwrap()) as usize]).unwrap();
        assert_eq!(first["s"], p - 2);
    }

    #[test]
    fn lag_is_the_age_of_the_oldest_unsent_frame() {
        let shared = Shared::new(1 << 30);
        shared.new_generation(1);
        shared.log(1, vec![1u8; 10]);
        std::thread::sleep(Duration::from_millis(30));
        shared.log(1, vec![2u8; 10]);
        let hub = shared.lock();
        assert!(hub.lag(0).unwrap() >= Duration::from_millis(30));
        assert!(hub.lag(1).unwrap() < Duration::from_millis(30));
        assert!(hub.lag(2).is_none(), "nothing unsent");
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
