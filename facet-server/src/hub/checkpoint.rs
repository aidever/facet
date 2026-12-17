//! One complete WebRender baseline followed by whole transactions.
//! Only writers serialize during a rebuild. Readers keep the previous history
//! until the new baseline and its absolute cursor are installed together.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

// Only complete, valid baselines may borrow space. Account the retained
// history, not transient compression buffers or per-connection output.
static USED: AtomicUsize = AtomicUsize::new(0);

fn pool_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("FACET_WORKSPACE_RESERVE_KIB")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(65536)
            .min(262144)
            << 10
    })
}

#[derive(Default)]
pub(super) struct Reserve(usize);

impl Reserve {
    fn resize(&mut self, bytes: usize) -> bool {
        if bytes > self.0 {
            let extra = bytes - self.0;
            let limit = pool_limit();
            if bytes > limit / 2
                || USED
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                        used.checked_add(extra).filter(|n| *n <= limit)
                    })
                    .is_err()
            {
                return false;
            }
        } else if bytes < self.0 {
            USED.fetch_sub(self.0 - bytes, Ordering::Relaxed);
        }
        self.0 = bytes;
        true
    }
}

impl Drop for Reserve {
    fn drop(&mut self) {
        self.resize(0);
    }
}

impl Hub {
    pub fn reserve_bytes(&self) -> usize {
        self.reserve.0
    }
}

impl Shared {
    pub fn workspace(cap: usize) -> Self {
        let mut shared = Self::new(cap);
        shared.workspace_writer = Some(Mutex::new(()));
        shared.set_budget(shared.ceiling(0));
        shared
    }

    pub fn target(&self) -> usize {
        self.checkpoint_target.load(Ordering::Relaxed)
    }

    pub fn set_budget(&self, bytes: usize) {
        // Exercise the synchronous fallback independently of worker timing.
        #[cfg(debug_assertions)]
        if std::env::var("FACET_TEST_HARD_LIMIT").as_deref() == Ok("1") {
            self.checkpoint_target
                .store(self.max_log + 1, Ordering::Relaxed);
            return;
        }
        self.checkpoint_target.store(bytes, Ordering::Relaxed);
    }

    pub fn ceiling(&self, level: u8) -> usize {
        let configured = std::env::var("FACET_WORKSPACE_CHECKPOINT_KIB")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(8192)
            .clamp(64, 32768)
            << 10;
        let bytes = (configured >> level.min(2)).max(64 << 10);
        bytes.min(self.max_log / 2)
    }

    pub fn transaction(&self, generation: u64, frames: Vec<Vec<u8>>) {
        let Some(writer) = &self.workspace_writer else {
            for f in frames {
                self.log(generation, f);
            }
            return;
        };
        let _writer = writer.lock().unwrap();
        let mut h = self.lock();
        if h.generation != generation || self.closed() || h.truncated {
            return;
        }
        let now = Instant::now();
        for frame in frames {
            h.bytes += frame.len();
            h.tail_bytes += frame.len();
            h.frames.push(Arc::new(frame));
            h.times.push(now);
        }
        let due = h.bytes > self.max_log + h.reserve_bytes();
        drop(h);
        self.notify();
        if due {
            self.rebuild(generation, true);
        }
    }

    pub fn schedule(self: &Arc<Self>, generation: u64) {
        let h = self.lock();
        if self.closed()
            || h.tail_bytes < self.target()
            || h.viewers
                .values()
                .any(|v| !v.needs_replay && v.next < h.tail_base + (h.frames.len() / 2).max(1))
            || self.rebuilding.swap(true, Ordering::AcqRel)
        {
            return;
        }
        drop(h);
        let shared = self.clone();
        if std::thread::Builder::new()
            .name("workspace-checkpoint".into())
            .spawn(move || {
                shared.rebuild(generation, false);
                shared.rebuilding.store(false, Ordering::Release);
            })
            .is_err()
        {
            self.rebuilding.store(false, Ordering::Release);
        }
    }

    // Soft checkpoints take a snapshot and allow concurrent appends. At
    // the hard limit a writer may supersede an unfinished background job.
    // A viewer cursor always ends on
    // a transaction boundary since images and their record are appended together.
    fn rebuild(&self, generation: u64, forced: bool) {
        let h = self.lock();
        if h.generation != generation || h.truncated || h.frames.is_empty() {
            return;
        }
        let end = h.end();
        let cut = h
            .viewers
            .values()
            .filter(|v| !v.needs_replay)
            .map(|v| v.next)
            .min()
            .unwrap_or(end)
            .clamp(h.tail_base, end);
        if forced && h.bytes <= self.max_log + h.reserve_bytes() {
            return;
        }
        if !forced && (cut == h.tail_base || cut - h.tail_base < h.frames.len() / 2) {
            return;
        }
        let prefix = h.segments.first().map(|s| s.data.clone());
        let tail = h.frames.clone();
        let snapshot_bytes = h.tail_bytes;
        let start = h.tail_base;
        let epoch = h.epoch;
        drop(h);
        let build = |to: usize| -> std::io::Result<Vec<u8>> {
            let mut c = crate::compact::Compactor::default();
            if let Some(z) = &prefix {
                c.frames(&zstd::decode_all(&z[..])?)?;
            }
            for frame in &tail[..to - start] {
                c.frame(frame)?;
            }
            let mut z = zstd::stream::write::Encoder::new(Vec::new(), 1)?;
            for frame in c.finish() {
                std::io::Write::write_all(&mut z, &frame)?;
            }
            z.finish()
        };
        let mut boundary = cut;
        let mut result = build(cut);
        let mut remaining: usize = tail[cut - start..].iter().map(|f| f.len()).sum();
        if cut < end
            && result
                .as_ref()
                .is_ok_and(|z| z.len() + remaining > self.max_log)
        {
            if !forced {
                return;
            }
            boundary = end;
            remaining = 0;
            result = build(end);
        }
        let mut h = self.lock();
        if h.generation != generation || h.epoch != epoch || self.closed() {
            return;
        }
        remaining += h.tail_bytes - snapshot_bytes;
        // A new viewer may have joined while compression was in progress.
        if !forced
            && h.viewers
                .values()
                .any(|v| !v.needs_replay && v.next < boundary)
        {
            return;
        }
        // Borrow only after a full forced rebuild proves the baseline alone
        // exceeds the budget. Leave room for deltas to avoid a rebuild per paint.
        let fits = |h: &mut Hub, size: usize| {
            if size == 0 {
                return false;
            }
            if size + remaining <= self.max_log {
                return h.reserve.resize(0);
            }
            if forced && remaining == 0 && size > self.max_log {
                let headroom = (self.max_log / 2).min(1 << 20);
                return h.reserve.resize(size - self.max_log + headroom);
            }
            // A background rebuild may reuse but never expand a reservation.
            size + remaining <= self.max_log + h.reserve_bytes()
        };
        let data = match result {
            Ok(z) if fits(&mut h, z.len()) => z,
            _ if !forced => return,
            _ => {
                match result {
                    Ok(z) => eprintln!(
                        "workspace replay unavailable: generation={generation} baseline={} suffix={remaining} budget={}",
                        z.len(), self.max_log
                    ),
                    Err(err) => eprintln!("workspace replay rebuild failed: generation={generation} kind={:?}", err.kind()),
                }
                // Never let an incomplete prefix masquerade as a full replay.
                h.clear_log(end);
                h.truncated = true;
                drop(h);
                self.close();
                return;
            }
        };
        // A live viewer can be temporarily held by transport credit. Keep
        // the displaced suffix separate from the baseline for late joiners.
        let limit = if h.reserve_bytes() > 0 {
            2 << 20
        } else {
            self.max_log.saturating_mul(4).min(2 << 20)
        };
        for v in h.viewers.values_mut() {
            if v.needs_replay || v.next >= boundary {
                continue;
            }
            if v.pending_log.is_empty() && v.next < start {
                // Initial replay has not been read yet.
                let Some(z) = &prefix else {
                    v.needs_replay = true;
                    continue;
                };
                v.pending_log.push(Out::Sealed(z.clone()));
            }
            let from = v.next.max(start) - start;
            let extra = &tail[from..boundary - start];
            let held: usize = v
                .pending_log
                .iter()
                .map(|o| match o {
                    Out::Sealed(f) | Out::Raw(f) => f.len(),
                })
                .sum();
            if held + extra.iter().map(|f| f.len()).sum::<usize>() > limit
                || v.pending_log.len() + extra.len() > 8192
            {
                eprintln!("workspace viewer backlog exceeded: held={held} extra={} limit={limit} baseline={}",extra.iter().map(|f| f.len()).sum::<usize>(),data.len());
                v.pending_log.clear();
                v.needs_replay = true;
            } else {
                v.pending_log.extend(extra.iter().cloned().map(Out::Raw));
            }
        }
        h.frames.drain(..boundary - start);
        h.times.drain(..boundary - start);
        h.base = boundary - 1;
        h.tail_base = boundary;
        h.tail_bytes = remaining;
        h.bytes = data.len() + remaining;
        h.segments = vec![Segment {
            start: boundary - 1,
            data: Arc::new(data),
        }];
        h.epoch += 1;
        h.checkpoints += 1;
        if forced {
            h.forced_checkpoints += 1;
        }
        drop(h);
        self.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use facet_proto::{frame, KIND_EVENT};

    fn title(i: usize) -> Vec<u8> {
        frame(
            KIND_EVENT,
            format!(r#"{{"t":"title","s":"page-{i}"}}"#).as_bytes(),
        )
    }

    #[test]
    fn pressure_replaces_pinned_history_without_resetting_the_browser() {
        let shared = Shared::workspace(512);
        shared.new_generation(42);
        shared.lock().viewers.insert(1, Viewer::default());
        for i in 0..200 {
            shared.log(42, title(i));
        }
        let h = shared.lock();
        assert_eq!(h.generation, 42);
        assert!(h.checkpoints > 1 && h.bytes <= 512 && !h.truncated);
        assert!(h.viewers[&1].needs_replay);
        assert!(h.viewers[&1].pending_log.is_empty());
        assert_eq!(h.end(), 200);
        let mut replay = vec![];
        assert_eq!(h.read_from(h.base, &mut replay), Some(200));
        let mut current = crate::compact::Compactor::default();
        current
            .frames(&super::super::tests::collect(&replay))
            .unwrap();
        assert_eq!(current.finish(), vec![title(199)]);
    }

    #[test]
    fn live_cursor_keeps_its_unsent_suffix_and_stale_job_cannot_reset_generation() {
        let shared = Shared::workspace(4096);
        shared.new_generation(7);
        for i in 0..10 {
            shared.log(7, title(i));
        }
        shared.lock().viewers.insert(
            1,
            Viewer {
                next: 8,
                ..Default::default()
            },
        );
        shared.rebuild(7, false);
        shared.log(7, title(10));
        let h = shared.lock();
        let mut out = vec![];
        assert_eq!(h.read_from(8, &mut out), Some(11));
        assert_eq!(
            super::super::tests::collect(&out),
            [title(8), title(9), title(10)].concat()
        );
        assert!(!h.viewers[&1].needs_replay);
        drop(h);
        shared.new_generation(8);
        shared.log(8, title(11));
        shared.rebuild(7, true);
        assert_eq!(shared.lock().end(), 1);
        assert!(!shared.closed());
    }

    #[test]
    fn live_reader_gets_displaced_frames_once_across_multiple_checkpoints() {
        let shared = Shared::workspace(512);
        shared.new_generation(4);
        for i in 0..5 {
            shared.log(4, title(i));
        }
        shared.lock().viewers.insert(
            1,
            Viewer {
                next: 5,
                ..Default::default()
            },
        );
        for i in 5..48 {
            shared.log(4, title(i));
        }
        let mut h = shared.lock();
        assert!(h.forced_checkpoints >= 2);
        let mut out = vec![];
        assert_eq!(h.read_for(1, 5, &mut out), Some(48));
        assert_eq!(
            super::super::tests::collect(&out),
            (5..48).flat_map(title).collect::<Vec<_>>()
        );
        assert!(h.viewers[&1].pending_log.is_empty());
    }

    #[test]
    fn joining_reader_keeps_its_sealed_prefix_when_checkpoint_moves() {
        let shared = Shared::workspace(512);
        shared.new_generation(7);
        for i in 0..10 {
            shared.log(7, title(i));
        }
        shared.rebuild(7, false);
        let base = shared.lock().base;
        shared.lock().viewers.insert(
            2,
            Viewer {
                next: base,
                ..Default::default()
            },
        );
        for i in 10..45 {
            shared.log(7, title(i));
        }
        let mut out = vec![];
        assert_eq!(shared.lock().read_for(2, base, &mut out), Some(45));
        assert_eq!(
            super::super::tests::collect(&out),
            (9..45).flat_map(title).collect::<Vec<_>>()
        );
    }

    #[test]
    fn oversized_baseline_replays_and_returns_reserve_after_shrink_or_reset() {
        let shared = Shared::workspace(128);
        let payload: String = (0..500).map(|n| format!("{n:04}")).collect();
        let big = frame(
            KIND_EVENT,
            format!(r#"{{"t":"title","s":"{payload}"}}"#).as_bytes(),
        );
        shared.log(0, big.clone());
        {
            let h = shared.lock();
            assert!(h.bytes > 128 && h.bytes <= 128 + h.reserve_bytes());
            let mut out = Vec::new();
            assert_eq!(h.read_from(h.base, &mut out), Some(1));
            assert_eq!(super::super::tests::collect(&out), big);
        }
        shared.log(0, title(1));
        assert_eq!(shared.lock().forced_checkpoints, 1);
        shared.rebuild(0, false);
        assert_eq!(shared.lock().reserve_bytes(), 0);
        shared.log(0, big);
        assert!(shared.lock().reserve_bytes() > 0);
        shared.new_generation(1);
        assert_eq!(shared.lock().reserve_bytes(), 0);
        assert!(!shared.closed());
    }

    #[test]
    fn rejected_reserve_growth_does_not_lose_existing_credit() {
        let mut reserve = Reserve::default();
        assert!(reserve.resize(32));
        assert!(!reserve.resize(pool_limit() / 2 + 1));
        assert_eq!(reserve.0, 32);
        assert!(reserve.resize(0));
    }

    #[test]
    fn unrecoverable_input_closes_only_its_stream() {
        let bad = Shared::workspace(16);
        let other = Shared::workspace(4096);
        bad.log(0, vec![255; 32]);
        assert!(bad.closed() && bad.lock().truncated);
        other.log(0, title(1));
        assert!(!other.closed());
        assert_eq!(other.lock().end(), 1);
    }
}
