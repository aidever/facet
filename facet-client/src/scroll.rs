/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Local scroll prediction: a wheel turn scrolls the picture right away
//! instead of a round trip later. The browser scrolls with APZ, which shows
//! up in the records as scroll offsets per scroll frame (`SetScrollOffsets`).
//! From the first wheel turns the predictor learns which scroll frame the
//! wheel moves and how far per unit of wheel delta; afterwards each turn
//! moves that frame locally by the expected amount (`pending`). As the
//! server's offsets catch up, the pending part shrinks; when the server does
//! not follow (end of the page, another element scrolled), it is dropped.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use webrender::api::units::LayoutVector2D;
use webrender::api::{DocumentId, ExternalScrollId, SampledScrollOffset};

pub type Key = (DocumentId, ExternalScrollId);

/// Largest prediction ahead of the server, per axis (layout pixels).
/// Sized generously so fast continuous scrolling on 200+ ms cross-border links
/// does not hit an artificial wall before the server catches up.
const MAX_AHEAD: f32 = 2400.0;
/// The server has stopped moving the frame this long: what is still
/// pending will not come.
const SETTLE: Duration = Duration::from_millis(150);
/// Fraction of a discrete (`LineDelta`) wheel step applied immediately on the
/// first frame so motion-to-photon stays <= 1 frame while the rest eases in.
const DISCRETE_INITIAL_FRAC: f32 = 0.35;
/// Exponential ease-out time constant (seconds) for discrete mouse-wheel
/// interpolation (reaches ~95% in ~95 ms).
const SMOOTH_TAU_SECS: f32 = 0.032;
/// Snap threshold (layout pixels) below which remaining animation finishes.
const ANIM_EPS: f32 = 0.5;

struct Burst {
    /// Wheel delta mode: 0 pixels, 1 lines.
    mode: usize,
    sent: LayoutVector2D,
    /// Server movement per scroll frame during the burst.
    moved: HashMap<Key, LayoutVector2D>,
    last_wheel: Instant,
}

pub struct Predictor {
    /// The server's latest offsets per scroll frame.
    last: HashMap<Key, Vec<SampledScrollOffset>>,
    /// The frame the wheel scrolls (learned).
    target: Option<Key>,
    /// Server movement per unit of wheel delta, per delta mode (learned).
    gain: [Option<f32>; 2],
    /// Whether `gain[mode]` was estimated mid-burst (replaced on settle).
    provisional: [bool; 2],
    /// Shown locally right now, not yet reflected by the server.
    pending: LayoutVector2D,
    /// Remaining smooth-scroll delta for discrete (`LineDelta`) wheel steps,
    /// easing into `pending` across subsequent frames.
    anim: LayoutVector2D,
    /// Last time `anim` was stepped.
    last_anim: Option<Instant>,
    burst: Option<Burst>,
    last_server_move: Option<Instant>,
    /// Offsets to show now (with or without the pending part).
    updates: Vec<(Key, Vec<SampledScrollOffset>)>,
    pub enabled: bool,
}

impl Default for Predictor {
    fn default() -> Self {
        Predictor {
            last: HashMap::new(),
            target: None,
            gain: [None, None],
            provisional: [false, false],
            pending: LayoutVector2D::zero(),
            anim: LayoutVector2D::zero(),
            last_anim: None,
            burst: None,
            last_server_move: None,
            updates: Vec::new(),
            enabled: std::env::var_os("FACET_NO_SCROLL_PREDICT").is_none(),
        }
    }
}

fn shifted(o: &[SampledScrollOffset], by: LayoutVector2D) -> Vec<SampledScrollOffset> {
    o.iter().map(|s| SampledScrollOffset { offset: s.offset + by, generation: s.generation }).collect()
}

/// `p` moved toward zero by the part of `m` that goes the same way; returns
/// `(new_p, remaining_m)`.
fn consume_rem(p: f32, m: f32) -> (f32, f32) {
    if p == 0.0 || m == 0.0 || p.signum() != m.signum() {
        (p, m)
    } else if m.abs() + 0.5 >= p.abs() {
        let rem = if m.abs() > p.abs() { m - p } else { 0.0 };
        (0.0, rem)
    } else {
        (p - m, 0.0)
    }
}

impl Predictor {
    fn push_target_update(&mut self, target: Key) {
        let Some(base) = self.last.get(&target) else { return };
        let next = shifted(base, self.pending);
        if let Some((_, existing)) = self.updates.iter_mut().rev().find(|(k, _)| *k == target) {
            *existing = next;
        } else {
            self.updates.push((target, next));
        }
    }

    /// The user turned the wheel (the same deltas as sent to the browser).
    pub fn wheel(&mut self, dx: f32, dy: f32, mode: usize, now: Instant) {
        let mode = mode.min(1);
        if self.burst.as_ref().is_some_and(|b| b.mode != mode) {
            self.calibrate();
        }
        let b = self.burst.get_or_insert_with(|| Burst { mode, sent: LayoutVector2D::zero(), moved: HashMap::new(), last_wheel: now });
        let d = LayoutVector2D::new(dx, dy);
        b.sent += d;
        b.last_wheel = now;
        let (Some(target), Some(gain)) = (self.target, self.gain[mode]) else { return };
        if !self.enabled {
            return;
        }
        if !self.last.contains_key(&target) {
            return;
        }
        let step = d * gain;
        if mode == 1 {
            // Reversing scroll direction cancels any stale opposite-direction animation
            // immediately so direction changes feel crisp.
            if step.x != 0.0 && self.anim.x != 0.0 && step.x.signum() != self.anim.x.signum() {
                self.anim.x = 0.0;
            }
            if step.y != 0.0 && self.anim.y != 0.0 && step.y.signum() != self.anim.y.signum() {
                self.anim.y = 0.0;
            }
            // Discrete notched mouse wheel: apply an immediate initial impulse
            // so response stays <= 1 frame, then ease the remainder smoothly.
            let immediate = step * DISCRETE_INITIAL_FRAC;
            let rest = step - immediate;
            self.pending += immediate;
            self.anim += rest;
            // Clamp total predicted lead to [-MAX_AHEAD, MAX_AHEAD].
            let total_x = (self.pending.x + self.anim.x).clamp(-MAX_AHEAD, MAX_AHEAD);
            let total_y = (self.pending.y + self.anim.y).clamp(-MAX_AHEAD, MAX_AHEAD);
            self.pending.x = self.pending.x.clamp(-MAX_AHEAD, MAX_AHEAD);
            self.pending.y = self.pending.y.clamp(-MAX_AHEAD, MAX_AHEAD);
            self.anim.x = total_x - self.pending.x;
            self.anim.y = total_y - self.pending.y;
            self.last_anim = Some(now);
        } else {
            // Pixel-delta trackpad: 1:1 immediate tracking with zero lag.
            self.pending += step + self.anim;
            self.anim = LayoutVector2D::zero();
            self.last_anim = None;
            self.pending.x = self.pending.x.clamp(-MAX_AHEAD, MAX_AHEAD);
            self.pending.y = self.pending.y.clamp(-MAX_AHEAD, MAX_AHEAD);
        }
        self.push_target_update(target);
    }

    /// Keyboard scroll prediction (PageUp/PageDown/Space/Arrows) in layout pixels,
    /// applied immediately with smooth ease-out when a scroll frame is known.
    /// Does not alter wheel-gain calibration.
    pub fn key_scroll(&mut self, dy: f32, now: Instant) {
        if !self.enabled || dy == 0.0 {
            return;
        }
        let target = match self.target {
            Some(t) if self.last.contains_key(&t) => t,
            _ => return,
        };
        if self.anim.y != 0.0 && dy.signum() != self.anim.y.signum() {
            self.anim.y = 0.0;
        }
        let immediate = dy * DISCRETE_INITIAL_FRAC;
        let rest = dy - immediate;
        self.pending.y = (self.pending.y + immediate).clamp(-MAX_AHEAD, MAX_AHEAD);
        let total_y = (self.pending.y + self.anim.y + rest).clamp(-MAX_AHEAD, MAX_AHEAD);
        self.anim.y = total_y - self.pending.y;
        self.last_anim = Some(now);
        // Ensure tick() settles/drops pending if the page is at top/bottom or ignores the key.
        if let Some(b) = self.burst.as_mut() {
            b.last_wheel = now;
        } else {
            self.burst = Some(Burst { mode: 1, sent: LayoutVector2D::zero(), moved: HashMap::new(), last_wheel: now });
        }
        self.push_target_update(target);
    }

    /// The server's offsets of a scroll frame; returns what to show.
    pub fn server(&mut self, key: Key, offsets: Vec<SampledScrollOffset>, now: Instant) -> Vec<SampledScrollOffset> {
        let moved = match (self.last.get(&key).and_then(|o| o.last()), offsets.last()) {
            (Some(a), Some(b)) => b.offset - a.offset,
            _ => LayoutVector2D::zero(),
        };
        if moved != LayoutVector2D::zero() {
            self.last_server_move = Some(now);
            if let Some(b) = self.burst.as_mut() {
                *b.moved.entry(key).or_insert_with(LayoutVector2D::zero) += moved;
                // Online warm-start: learn target & initial gain during the
                // very first burst instead of waiting 600 ms for it to settle.
                if self.target.is_none() || self.gain[b.mode].is_none() {
                    let sent2 = b.sent.x * b.sent.x + b.sent.y * b.sent.y;
                    let total = b.moved[&key];
                    if sent2 > 0.0 && total.length() >= 20.0 {
                        let g = (total.x * b.sent.x + total.y * b.sent.y) / sent2;
                        if (0.05..=100.0).contains(&g.abs()) {
                            self.target = Some(key);
                            self.gain[b.mode] = Some(g);
                            self.provisional[b.mode] = true;
                        }
                    }
                }
            }
            if Some(key) == self.target {
                let (px, rx) = consume_rem(self.pending.x, moved.x);
                let (py, ry) = consume_rem(self.pending.y, moved.y);
                let (ax, _) = consume_rem(self.anim.x, rx);
                let (ay, _) = consume_rem(self.anim.y, ry);
                self.pending = LayoutVector2D::new(px, py);
                self.anim = LayoutVector2D::new(ax, ay);
            } else if (self.pending != LayoutVector2D::zero() || self.anim != LayoutVector2D::zero())
                && self.burst.is_some()
                && moved.x * (self.pending.x + self.anim.x) + moved.y * (self.pending.y + self.anim.y) > 0.0
            {
                // The wheel scrolls another frame now (a nested scroller):
                // undo the prediction and follow that one from now on.
                self.drop_pending();
                self.target = Some(key);
            }
        }
        let show = if Some(key) == self.target && self.pending != LayoutVector2D::zero() {
            shifted(&offsets, self.pending)
        } else {
            offsets.clone()
        };
        self.last.insert(key, offsets);
        show
    }

    fn drop_pending(&mut self) {
        self.anim = LayoutVector2D::zero();
        self.last_anim = None;
        if self.pending == LayoutVector2D::zero() {
            return;
        }
        self.pending = LayoutVector2D::zero();
        if let Some(t) = self.target {
            if let Some(o) = self.last.get(&t) {
                self.updates.push((t, o.clone()));
            }
        }
    }

    /// Learns target and gain from a finished burst.
    fn calibrate(&mut self) {
        let Some(b) = self.burst.take() else { return };
        let sent2 = b.sent.x * b.sent.x + b.sent.y * b.sent.y;
        if sent2 == 0.0 {
            return;
        }
        let Some((key, m)) = b.moved.iter().max_by(|a, c| a.1.length().total_cmp(&c.1.length())) else { return };
        if m.length() < 2.0 {
            return;
        }
        let gain = (m.x * b.sent.x + m.y * b.sent.y) / sent2;
        if !(0.05..=100.0).contains(&gain.abs()) {
            return;
        }
        self.gain[b.mode] = Some(match self.gain[b.mode] {
            Some(g) if !self.provisional[b.mode] && g.signum() == gain.signum() && Some(*key) == self.target => 0.6 * g + 0.4 * gain,
            _ => gain,
        });
        self.provisional[b.mode] = false;
        self.target = Some(*key);
    }

    /// Call regularly while `active`; `rtt` is the measured round trip.
    pub fn tick(&mut self, now: Instant, rtt: Duration) {
        if self.anim != LayoutVector2D::zero() {
            let dt = self.last_anim.map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f32());
            self.last_anim = Some(now);
            if dt > 0.0 {
                let alpha = (1.0 - (-dt / SMOOTH_TAU_SECS).exp()).clamp(0.0, 1.0);
                let step_axis = |rem: &mut f32| -> f32 {
                    if rem.abs() <= ANIM_EPS {
                        std::mem::take(rem)
                    } else {
                        let s = *rem * alpha;
                        *rem -= s;
                        if rem.abs() <= ANIM_EPS {
                            s + std::mem::take(rem)
                        } else {
                            s
                        }
                    }
                };
                let dx = step_axis(&mut self.anim.x);
                let dy = step_axis(&mut self.anim.y);
                self.pending.x = (self.pending.x + dx).clamp(-MAX_AHEAD, MAX_AHEAD);
                self.pending.y = (self.pending.y + dy).clamp(-MAX_AHEAD, MAX_AHEAD);
                if let Some(target) = self.target {
                    self.push_target_update(target);
                }
            }
        }
        let Some(b) = &self.burst else { return };
        let since_wheel = now.saturating_duration_since(b.last_wheel);
        let since_move = self.last_server_move.map_or(Duration::MAX, |t| now.saturating_duration_since(t));
        if (self.pending != LayoutVector2D::zero() || self.anim != LayoutVector2D::zero())
            && since_wheel > rtt + SETTLE
            && since_move > SETTLE
        {
            self.drop_pending();
        }
        if since_wheel > (rtt + Duration::from_millis(300)).max(Duration::from_millis(600)) && since_move > Duration::from_millis(300) {
            self.calibrate();
        }
    }

    /// Whether `tick` has work (a burst or prediction in progress).
    pub fn active(&self) -> bool {
        self.burst.is_some() || self.anim != LayoutVector2D::zero()
    }

    /// Whether a smooth discrete-wheel animation is actively stepping.
    pub fn animating(&self) -> bool {
        self.anim != LayoutVector2D::zero()
    }

    /// Offsets to send to WebRender now.
    pub fn take_updates(&mut self) -> Vec<(Key, Vec<SampledScrollOffset>)> {
        std::mem::take(&mut self.updates)
    }

    /// A new browser run: nothing learned applies any more.
    pub fn reset(&mut self) {
        *self = Predictor { enabled: self.enabled, ..Default::default() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrender::api::{IdNamespace, PipelineId};

    fn key(n: u64) -> Key {
        (DocumentId::new(IdNamespace(1), 1), ExternalScrollId(n, PipelineId(1, 1)))
    }

    fn off(y: f32) -> Vec<SampledScrollOffset> {
        vec![SampledScrollOffset { offset: LayoutVector2D::new(0.0, y), generation: 3 }]
    }

    #[test]
    fn learns_then_predicts() {
        let mut p = Predictor { enabled: true, ..Default::default() };
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        p.server(key(1), off(0.0), ms(0));
        p.server(key(2), off(0.0), ms(0));
        // First turn: nothing predicted, the server moves frame 1 by 120.
        p.wheel(0.0, 100.0, 0, ms(10));
        assert!(p.take_updates().is_empty());
        p.server(key(1), off(60.0), ms(60));
        p.server(key(1), off(120.0), ms(90));
        p.tick(ms(1000), Duration::from_millis(50));
        assert!(!p.active());
        assert_eq!(p.target, Some(key(1)));
        assert!((p.gain[0].unwrap() - 1.2).abs() < 1e-4);
        // Second turn: shown at once.
        p.wheel(0.0, 100.0, 0, ms(2000));
        let u = p.take_updates();
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].0, key(1));
        assert_eq!(u[0].1[0].offset.y, 240.0);
        assert_eq!(u[0].1[0].generation, 3);
        // The server catches up: what is shown stays where it was.
        assert_eq!(p.server(key(1), off(180.0), ms(2050))[0].offset.y, 240.0);
        assert_eq!(p.server(key(1), off(240.0), ms(2080))[0].offset.y, 240.0);
        assert_eq!(p.pending, LayoutVector2D::zero());
        // End of the page: the server does not follow; the prediction is dropped.
        p.wheel(0.0, 100.0, 0, ms(3000));
        assert_eq!(p.take_updates()[0].1[0].offset.y, 360.0);
        p.tick(ms(3100), Duration::from_millis(50));
        assert!(p.take_updates().is_empty());
        p.tick(ms(3300), Duration::from_millis(50));
        assert_eq!(p.take_updates()[0].1[0].offset.y, 240.0);
    }

    #[test]
    fn follows_another_frame() {
        let mut p = Predictor { enabled: true, target: Some(key(1)), gain: [Some(1.0), None], ..Default::default() };
        let now = Instant::now();
        p.server(key(1), off(0.0), now);
        p.server(key(2), off(0.0), now);
        p.wheel(0.0, 50.0, 0, now);
        assert_eq!(p.take_updates()[0].1[0].offset.y, 50.0);
        // Frame 2 scrolls instead: frame 1 goes back, frame 2 is followed.
        p.server(key(2), off(30.0), now);
        let u = p.take_updates();
        assert_eq!((u[0].0, u[0].1[0].offset.y), (key(1), 0.0));
        assert_eq!(p.target, Some(key(2)));
    }

    #[test]
    fn warm_starts_mid_first_burst() {
        let mut p = Predictor { enabled: true, ..Default::default() };
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        p.server(key(1), off(0.0), ms(0));
        p.wheel(0.0, 100.0, 0, ms(10));
        assert!(p.take_updates().is_empty());
        // First server scroll response arrives mid-burst: warm-starts target & gain.
        p.server(key(1), off(100.0), ms(60));
        // Second wheel turn predicts immediately without waiting 600 ms to settle.
        p.wheel(0.0, 100.0, 0, ms(80));
        let u = p.take_updates();
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].1[0].offset.y, 200.0);
    }

    #[test]
    fn smooth_discrete_wheel_interpolates() {
        let mut p = Predictor { enabled: true, target: Some(key(1)), gain: [None, Some(30.0)], ..Default::default() };
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        p.server(key(1), off(0.0), ms(0));
        // Discrete wheel notch (mode 1): immediate impulse + smooth ease-out.
        p.wheel(0.0, 3.0, 1, ms(10));
        let u0 = p.take_updates();
        assert_eq!(u0.len(), 1);
        let y0 = u0[0].1[0].offset.y;
        assert!(y0 > 25.0 && y0 < 40.0, "expected immediate impulse ~31.5, got {y0}");
        assert!(p.animating());
        // Stepping forward advances smoothly toward 90.0.
        p.tick(ms(26), Duration::from_millis(50));
        let y1 = p.take_updates()[0].1[0].offset.y;
        assert!(y1 > y0 && y1 < 90.0, "expected progress from {y0}, got {y1}");
        // Server catches up to full 90.0: pending & anim are both consumed cleanly.
        let shown = p.server(key(1), off(90.0), ms(40));
        assert_eq!(shown[0].offset.y, 90.0);
        assert!(!p.animating());
    }

    #[test]
    fn reverse_wheel_cancels_stale_anim_and_key_scroll_predicts() {
        let mut p = Predictor { enabled: true, target: Some(key(1)), gain: [None, Some(30.0)], ..Default::default() };
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        p.server(key(1), off(500.0), ms(0));
        // Scroll down, then immediately reverse upward: opposite anim clears immediately.
        p.wheel(0.0, 3.0, 1, ms(10));
        assert!(p.anim.y > 0.0);
        p.wheel(0.0, -3.0, 1, ms(15));
        assert!(p.anim.y < 0.0, "expected anim.y to flip negative, got {}", p.anim.y);
        let _ = p.take_updates();
        // Reset and test keyboard scroll prediction (e.g., PageDown +600px).
        p.pending = LayoutVector2D::zero();
        p.anim = LayoutVector2D::zero();
        p.key_scroll(600.0, ms(100));
        let u = p.take_updates();
        assert_eq!(u.len(), 1);
        assert!(u[0].1[0].offset.y > 700.0 && u[0].1[0].offset.y < 720.0);
        assert!(p.animating());
    }
}
