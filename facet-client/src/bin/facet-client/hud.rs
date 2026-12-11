/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! In-window HUD overlays: connecting/reconnecting card, transient toast
//! notifications, and a toggleable live latency/FPS diagnostics panel.
//!
//! Renders directly into premultiplied `0xAARRGGBB` `facet::Overlay` buffers
//! so both the GPU (`OverlayGl`) and SWGL (`softbuffer`) paths display crisp,
//! zero-dependency overlays even in fullscreen or before the first frame.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use facet::Overlay;

/// Accent color for status dots and toast highlights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Good,
    Warn,
}

impl Tone {
    fn rgb(self) -> (u8, u8, u8) {
        match self {
            Tone::Info => (0x4f, 0x9c, 0xf9),
            Tone::Good => (0x34, 0xd3, 0x99),
            Tone::Warn => (0xf5, 0x9e, 0x0b),
        }
    }
}

struct Toast {
    text: String,
    tone: Tone,
    until: Instant,
}

/// Action triggered by clicking a button on an interactive HUD widget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HudAction {
    OpenDownload(PathBuf),
    RevealDownload(PathBuf),
    DismissDownload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownloadBtn {
    Open,
    Folder,
    Close,
}

struct DownloadCard {
    path: PathBuf,
    name: String,
    size: u64,
    until: Instant,
    /// Clickable button hit rects in window physical pixels: `(btn, x, y, w, h)`.
    buttons: Vec<(DownloadBtn, i32, i32, u32, u32)>,
}

/// Snapshot of live client telemetry for the diagnostics HUD.
#[derive(Clone, Debug, Default)]
pub struct Telemetry {
    pub rtt_ms: Option<u32>,
    pub input_ms: Option<u32>,
    pub picture_age_ms: Option<u32>,
    pub fps: u32,
    pub gpu: bool,
    pub quic: bool,
    pub muted: bool,
    pub view_only: bool,
    pub has_frame: bool,
    pub status: Option<String>,
    pub server: String,
    /// Image dedup cache hit rate (0..=100%), when images have been received.
    pub img_hit_pct: Option<u8>,
    /// Number of view-stream segments won by QUIC datagrams ahead of TCP.
    pub dup_wins: u64,
}

/// Manages HUD state (toast lifetime, FPS counter, latency sparkline,
/// interactive download card) and builds window-space `facet::Overlay` layers.
pub struct Hud {
    pub visible: bool,
    toast: Option<Toast>,
    download: Option<DownloadCard>,
    last_download: Option<PathBuf>,
    hovered: Option<DownloadBtn>,
    frame_times: VecDeque<Instant>,
    samples_ms: VecDeque<u32>,
    last_render: Option<Instant>,
}

const MAX_SAMPLES: usize = 48;
const TOAST_FADE: Duration = Duration::from_millis(350);

impl Default for Hud {
    fn default() -> Self {
        Hud {
            visible: false,
            toast: None,
            download: None,
            last_download: None,
            hovered: None,
            frame_times: VecDeque::with_capacity(128),
            samples_ms: VecDeque::with_capacity(MAX_SAMPLES),
            last_render: None,
        }
    }
}

impl Hud {
    pub fn show_toast(&mut self, text: impl Into<String>, tone: Tone, dur: Duration) {
        self.toast = Some(Toast { text: text.into(), tone, until: Instant::now() + dur });
    }

    /// Shows an interactive download-complete card at the bottom-right with
    /// clickable `[Open]` and `[Folder]` buttons.
    pub fn show_download(&mut self, path: PathBuf, size: u64) {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        self.last_download = Some(path.clone());
        self.download = Some(DownloadCard {
            path,
            name,
            size,
            until: Instant::now() + Duration::from_secs(12),
            buttons: Vec::new(),
        });
        self.hovered = None;
    }

    pub fn dismiss_download(&mut self) {
        self.download = None;
        self.hovered = None;
    }

    pub fn last_download(&self) -> Option<&Path> {
        self.last_download.as_deref()
    }

    /// Updates button hover state from window physical cursor coordinates.
    /// Returns `(is_over_button, state_changed)`.
    pub fn hover(&mut self, x: f64, y: f64) -> (bool, bool) {
        let next = self.button_at(x, y);
        let changed = next != self.hovered;
        self.hovered = next;
        (next.is_some(), changed)
    }

    /// Returns an action if `(x, y)` (window physical pixels) clicked an
    /// interactive HUD button.
    pub fn hit_test(&self, x: f64, y: f64) -> Option<HudAction> {
        let btn = self.button_at(x, y)?;
        let dl = self.download.as_ref()?;
        Some(match btn {
            DownloadBtn::Open => HudAction::OpenDownload(dl.path.clone()),
            DownloadBtn::Folder => HudAction::RevealDownload(dl.path.clone()),
            DownloadBtn::Close => HudAction::DismissDownload,
        })
    }

    fn button_at(&self, x: f64, y: f64) -> Option<DownloadBtn> {
        let dl = self.download.as_ref()?;
        let (xi, yi) = (x.round() as i32, y.round() as i32);
        dl.buttons
            .iter()
            .find(|&&(_, bx, by, bw, bh)| xi >= bx && xi < bx + bw as i32 && yi >= by && yi < by + bh as i32)
            .map(|&(b, ..)| b)
    }

    pub fn toggle_stats(&mut self) -> bool {
        self.visible = !self.visible;
        self.show_toast(
            if self.visible { "Performance HUD On" } else { "Performance HUD Off" },
            Tone::Info,
            Duration::from_millis(1800),
        );
        self.visible
    }

    /// Records a presented frame for rolling 1-second FPS calculation.
    pub fn note_frame(&mut self, now: Instant) -> u32 {
        self.frame_times.push_back(now);
        while self.frame_times.front().is_some_and(|t| now.saturating_duration_since(*t) > Duration::from_secs(1)) {
            self.frame_times.pop_front();
        }
        self.frame_times.len() as u32
    }

    /// Records a latency sample (ms) for the sparkline chart.
    pub fn note_sample(&mut self, ms: u32) {
        if self.samples_ms.len() >= MAX_SAMPLES {
            self.samples_ms.pop_front();
        }
        self.samples_ms.push_back(ms);
    }

    /// Next deadline when the HUD needs a redraw (for toast / download card expiration).
    pub fn next_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        let mut best: Option<Instant> = None;
        let mut push = |d: Instant| {
            best = Some(match best {
                Some(cur) => cur.min(d),
                None => d,
            });
        };
        if let Some(t) = &self.toast {
            if now >= t.until {
                push(now);
            } else {
                let fade_start = t.until.checked_sub(TOAST_FADE).unwrap_or(t.until);
                push(if now >= fade_start { now + Duration::from_millis(25) } else { fade_start });
            }
        }
        if let Some(dl) = &self.download {
            if now >= dl.until {
                push(now);
            } else {
                let fade_start = dl.until.checked_sub(TOAST_FADE).unwrap_or(dl.until);
                push(if now >= fade_start { now + Duration::from_millis(25) } else { fade_start });
            }
        }
        best
    }

    /// Expires finished toasts and download cards; returns true if state changed.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if self.toast.as_ref().is_some_and(|t| now >= t.until) {
            self.toast = None;
            changed = true;
        } else if self.toast.as_ref().is_some_and(|t| t.until.saturating_duration_since(now) <= TOAST_FADE) {
            changed = true;
        }
        if self.download.as_ref().is_some_and(|d| now >= d.until) {
            self.download = None;
            self.hovered = None;
            changed = true;
        } else if self.download.as_ref().is_some_and(|d| d.until.saturating_duration_since(now) <= TOAST_FADE) {
            changed = true;
        }
        changed
    }

    /// Builds window-space overlays for the current state and window size.
    pub fn render(&mut self, win_w: u32, win_h: u32, dpr: f64, info: &Telemetry) -> Vec<Overlay> {
        let now = Instant::now();
        self.expire(now);
        self.last_render = Some(now);
        if win_w < 160 || win_h < 100 {
            return Vec::new();
        }
        let s = (dpr.round() as u32).clamp(1, 3);
        let mut out = Vec::with_capacity(4);

        // 1. Connecting / Loading / Reconnecting card or top banner.
        if !info.has_frame {
            let msg = info.status.as_deref().unwrap_or("Connecting...");
            let tone = if msg.starts_with("reconnecting") { Tone::Warn } else { Tone::Info };
            out.push(render_center_card(win_w, win_h, s, &info.server, msg, tone));
        } else if let Some(status) = info.status.as_deref() {
            let tone = if status.starts_with("reconnecting") { Tone::Warn } else { Tone::Info };
            out.push(render_pill(win_w, 16 * s, s, status, tone, 1.0));
        }

        // 2. Transient toast notification (top-center, offset below status banner if present).
        if let Some(toast) = &self.toast {
            let duplicate_status = info.has_frame && info.status.as_deref() == Some(toast.text.as_str());
            if !duplicate_status {
                let rem = toast.until.saturating_duration_since(now);
                let alpha = if rem < TOAST_FADE {
                    (rem.as_secs_f32() / TOAST_FADE.as_secs_f32()).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if alpha > 0.02 {
                    let top_y = if info.has_frame && info.status.is_some() { 56 * s } else { 16 * s };
                    out.push(render_pill(win_w, top_y, s, &toast.text, toast.tone, alpha));
                }
            }
        }

        // 3. Performance & latency diagnostics HUD (top-right).
        if self.visible {
            out.push(render_stats_panel(win_w, s, info, &self.samples_ms));
        }

        // 4. Interactive download complete card (bottom-right) with clickable Open / Folder / X.
        let hovered = self.hovered;
        if let Some(dl) = &mut self.download {
            let rem = dl.until.saturating_duration_since(now);
            let alpha = if rem < TOAST_FADE {
                (rem.as_secs_f32() / TOAST_FADE.as_secs_f32()).clamp(0.0, 1.0)
            } else {
                1.0
            };
            if alpha > 0.02 {
                let (ov, buttons) = render_download_card(win_w, win_h, s, &dl.name, dl.size, hovered, alpha);
                dl.buttons = buttons;
                out.push(ov);
            } else {
                dl.buttons.clear();
            }
        }

        out
    }
}

fn render_center_card(win_w: u32, win_h: u32, s: u32, server: &str, status: &str, tone: Tone) -> Overlay {
    let scale = s.max(1);
    let hint = if cfg!(target_os = "macos") {
        "F11 Fullscreen  |  Cmd+Opt+H HUD  |  Cmd+Opt+M Mute"
    } else {
        "F11 Fullscreen  |  Ctrl+Alt+H HUD  |  Ctrl+Alt+M Mute"
    };
    let status_clean = sanitize_ascii(status, 48);
    let server_clean = sanitize_ascii(server, 42);
    let pad_x = 24 * scale;
    let pad_y = 20 * scale;
    let w_content = text_width(&status_clean, scale * 2)
        .max(text_width(&server_clean, scale))
        .max(text_width(hint, scale))
        .max(240 * scale);
    let w = (w_content + pad_x * 2).min(win_w.saturating_sub(32));
    let h = (118 * scale).min(win_h.saturating_sub(32));
    let mut c = Canvas::new(w, h);
    c.rounded_rect(0, 0, w, h, 12 * scale, (22, 24, 31, 238), Some((255, 255, 255, 36)));

    // Header: colored dot + "FACET"
    let dot_r = 4 * scale;
    let (dr, dg, db) = tone.rgb();
    c.circle(pad_x + dot_r, pad_y + 7 * scale, dot_r, (dr, dg, db, 255));
    c.text(pad_x + 16 * scale, pad_y, "FACET", scale * 2, (240, 244, 252, 255));

    // Server address (muted)
    if !server_clean.is_empty() {
        c.text(pad_x + 16 * scale + text_width("FACET  ", scale * 2), pad_y + 6 * scale, &server_clean, scale, (148, 163, 184, 220));
    }

    // Status message
    c.text(pad_x, pad_y + 34 * scale, &status_clean, scale * 2, (226, 232, 240, 255));

    // Subtle divider + shortcut hints
    c.hline(pad_x, pad_y + 66 * scale, w.saturating_sub(pad_x * 2), (255, 255, 255, 24));
    c.text(pad_x, pad_y + 78 * scale, hint, scale, (148, 163, 184, 210));

    let x = (win_w.saturating_sub(w) / 2) as i32;
    let y = (win_h.saturating_sub(h) / 2) as i32;
    c.into_overlay(x, y)
}

fn render_pill(win_w: u32, top_y: u32, s: u32, text: &str, tone: Tone, alpha: f32) -> Overlay {
    let scale = s.max(1);
    let clean = sanitize_ascii(text, 56);
    let text_scale = (scale * 2).min(4);
    let pad_x = 14 * scale;
    let dot_r = 3 * scale;
    let dot_gap = 10 * scale;
    let tw = text_width(&clean, text_scale);
    let w = (pad_x * 2 + dot_r * 2 + dot_gap + tw).min(win_w.saturating_sub(24));
    let h = 30 * scale;
    let mut c = Canvas::new(w, h);
    let a = |v: u8| ((v as f32 * alpha).round() as u8).min(255);
    c.rounded_rect(0, 0, w, h, h / 2, (18, 20, 27, a(224)), Some((255, 255, 255, a(42))));
    let (dr, dg, db) = tone.rgb();
    c.circle(pad_x + dot_r, h / 2, dot_r, (dr, dg, db, a(255)));
    let ty = (h.saturating_sub(7 * text_scale)) / 2;
    c.text(pad_x + dot_r * 2 + dot_gap, ty, &clean, text_scale, (241, 245, 249, a(255)));
    let x = (win_w.saturating_sub(w) / 2) as i32;
    c.into_overlay(x, top_y as i32)
}

fn render_stats_panel(win_w: u32, s: u32, info: &Telemetry, samples: &VecDeque<u32>) -> Overlay {
    let scale = s.max(1);
    let w = (248 * scale).min(win_w.saturating_sub(24));
    let h = 116 * scale;
    let mut c = Canvas::new(w, h);
    c.rounded_rect(0, 0, w, h, 10 * scale, (15, 17, 23, 218), Some((255, 255, 255, 36)));

    let pad = 12 * scale;
    // Row 1: Header + transport/renderer badges
    c.text(pad, pad, "FACET", scale, (148, 163, 184, 240));
    let mut badges = String::new();
    badges.push_str(if info.gpu { "GPU" } else { "SWGL" });
    badges.push_str(if info.quic { "  QUIC" } else { "  TCP" });
    if info.muted {
        badges.push_str("  MUTE");
    }
    if info.view_only {
        badges.push_str("  RO");
    }
    if let Some(pct) = info.img_hit_pct {
        badges.push_str(&format!("  IMG {pct}%"));
    }
    if info.dup_wins > 0 {
        badges.push_str(&format!("  DUP {}", info.dup_wins));
    }
    if let Some(age) = info.picture_age_ms {
        if age > info.rtt_ms.unwrap_or(0) + 100 {
            badges.push_str(&format!("  AGE {age}ms"));
        }
    }
    let bw = text_width(&badges, scale);
    let bx = w.saturating_sub(pad + bw);
    c.text(bx, pad, &badges, scale, (96, 165, 250, 245));

    // Row 2: Key metrics (RTT, INPUT, FPS)
    let rtt_str = info.rtt_ms.map_or_else(|| "--".into(), |m| format!("{m}ms"));
    let inp_str = info.input_ms.map_or_else(|| "--".into(), |m| format!("{m}ms"));
    let fps_str = format!("{}", info.fps);

    let y_lbl = pad + 16 * scale;
    let y_val = pad + 26 * scale;
    let col2 = pad + 78 * scale;
    let col3 = pad + 164 * scale;

    c.text(pad, y_lbl, "RTT", scale, (148, 163, 184, 210));
    c.text(pad, y_val, &rtt_str, scale * 2, latency_color(info.rtt_ms));

    c.text(col2, y_lbl, "INPUT", scale, (148, 163, 184, 210));
    c.text(col2, y_val, &inp_str, scale * 2, latency_color(info.input_ms));

    c.text(col3, y_lbl, "FPS", scale, (148, 163, 184, 210));
    c.text(col3, y_val, &fps_str, scale * 2, (241, 245, 249, 255));

    // Row 3: Sparkline graph (48 bars)
    let gx = pad;
    let gy = pad + 52 * scale;
    let gw = w.saturating_sub(pad * 2);
    let gh = 42 * scale;
    c.rounded_rect(gx, gy, gw, gh, 4 * scale, (255, 255, 255, 14), None);

    // Subtle 100ms reference line
    c.hline(gx + 2 * scale, gy + gh / 2, gw.saturating_sub(4 * scale), (255, 255, 255, 20));

    let max_bars = MAX_SAMPLES as u32;
    let bar_w = (gw.saturating_sub(4 * scale) / max_bars).max(1);
    let inner_h = gh.saturating_sub(6 * scale);
    let start_slot = max_bars.saturating_sub(samples.len() as u32);
    for (i, &ms) in samples.iter().enumerate() {
        let frac = (ms as f32 / 200.0).clamp(0.06, 1.0);
        let bh = ((inner_h as f32 * frac).round() as u32).max(2 * scale);
        let x0 = gx + 2 * scale + (start_slot + i as u32) * bar_w;
        let y0 = gy + gh - 3 * scale - bh;
        let (r, g, b, _) = latency_color(Some(ms));
        c.fill_rect(x0, y0, bar_w.saturating_sub(1).max(1), bh, (r, g, b, 215));
    }

    let x = win_w.saturating_sub(w + 16 * scale) as i32;
    c.into_overlay(x, (16 * scale) as i32)
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64)
    } else if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / (1u64 << 20) as f64)
    } else if bytes >= 1 << 10 {
        format!("{:.0} KB", bytes as f64 / (1u64 << 10) as f64)
    } else {
        format!("{bytes} B")
    }
}

fn render_download_card(
    win_w: u32,
    win_h: u32,
    s: u32,
    name: &str,
    size: u64,
    hovered: Option<DownloadBtn>,
    alpha: f32,
) -> (Overlay, Vec<(DownloadBtn, i32, i32, u32, u32)>) {
    let scale = s.max(1);
    let w = (296 * scale).min(win_w.saturating_sub(24));
    let h = (82 * scale).min(win_h.saturating_sub(24));
    let mut c = Canvas::new(w, h);
    let bg_a = (234.0 * alpha).round() as u8;
    let bd_a = (44.0 * alpha).round() as u8;
    let fg_a = (255.0 * alpha).round() as u8;
    let sub_a = (195.0 * alpha).round() as u8;

    c.rounded_rect(0, 0, w, h, 10 * scale, (18, 21, 28, bg_a), Some((255, 255, 255, bd_a)));
    let pad = 12 * scale;
    let dot_r = 4 * scale;
    let (dr, dg, db) = Tone::Good.rgb();
    c.circle(pad + dot_r, pad + 7 * scale, dot_r, (dr, dg, db, fg_a));

    let clean_name = sanitize_ascii(name, 26);
    let title = if clean_name.trim().is_empty() { "File saved".to_string() } else { clean_name };
    c.text(pad + 14 * scale, pad + 2 * scale, &title, scale * 2, (241, 245, 249, fg_a));

    let sub = format!("Saved  {}  (Alt+O / Alt+F)", fmt_bytes(size));
    c.text(pad, pad + 22 * scale, &sub, scale, (148, 163, 184, sub_a));

    // Close button [X] at top-right of card
    let close_sz = 18 * scale;
    let close_x = w.saturating_sub(pad + close_sz);
    let close_y = pad;
    let close_bg = if hovered == Some(DownloadBtn::Close) { (255, 255, 255, (48.0 * alpha).round() as u8) } else { (255, 255, 255, (14.0 * alpha).round() as u8) };
    c.rounded_rect(close_x, close_y, close_sz, close_sz, 4 * scale, close_bg, None);
    c.text(close_x + 6 * scale, close_y + 5 * scale, "X", scale, (203, 213, 225, fg_a));

    // Action buttons: [Open] and [Folder]
    let btn_y = pad + 40 * scale;
    let btn_h = 24 * scale;
    let open_w = 78 * scale;
    let folder_w = 92 * scale;
    let gap = 8 * scale;

    let open_bg = if hovered == Some(DownloadBtn::Open) {
        (59, 130, 246, fg_a)
    } else {
        (37, 99, 235, (235.0 * alpha).round() as u8)
    };
    c.rounded_rect(pad, btn_y, open_w, btn_h, 6 * scale, open_bg, None);
    let open_tw = text_width("Open", scale * 2);
    c.text(pad + open_w.saturating_sub(open_tw) / 2, btn_y + 5 * scale, "Open", scale * 2, (255, 255, 255, fg_a));

    let fx = pad + open_w + gap;
    let folder_bg = if hovered == Some(DownloadBtn::Folder) {
        (255, 255, 255, (52.0 * alpha).round() as u8)
    } else {
        (255, 255, 255, (24.0 * alpha).round() as u8)
    };
    c.rounded_rect(fx, btn_y, folder_w, btn_h, 6 * scale, folder_bg, Some((255, 255, 255, bd_a)));
    let folder_tw = text_width("Folder", scale * 2);
    c.text(fx + folder_w.saturating_sub(folder_tw) / 2, btn_y + 5 * scale, "Folder", scale * 2, (226, 232, 240, fg_a));

    let ox = win_w.saturating_sub(w + 16 * scale) as i32;
    let oy = win_h.saturating_sub(h + 16 * scale) as i32;
    let buttons = vec![
        (DownloadBtn::Open, ox + pad as i32, oy + btn_y as i32, open_w, btn_h),
        (DownloadBtn::Folder, ox + fx as i32, oy + btn_y as i32, folder_w, btn_h),
        (DownloadBtn::Close, ox + close_x as i32, oy + close_y as i32, close_sz, close_sz),
    ];
    (c.into_overlay(ox, oy), buttons)
}

fn latency_color(ms: Option<u32>) -> (u8, u8, u8, u8) {
    match ms {
        None => (148, 163, 184, 220),
        Some(0..=55) => (52, 211, 153, 255),   // emerald
        Some(56..=120) => (251, 191, 36, 255), // amber
        Some(_) => (248, 113, 113, 255),       // coral red
    }
}

fn sanitize_ascii(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars));
    for ch in s.chars() {
        if out.len() >= max_chars {
            if max_chars >= 3 {
                out.truncate(max_chars - 3);
                out.push_str("...");
            }
            break;
        }
        match ch {
            ' '..='~' => out.push(ch),
            '…' => {
                if out.len() + 3 <= max_chars {
                    out.push_str("...");
                }
            }
            '·' => out.push('|'),
            '—' | '–' => out.push('-'),
            _ => out.push(' '),
        }
    }
    out
}

fn text_width(s: &str, scale: u32) -> u32 {
    let n = s.len() as u32;
    if n == 0 {
        0
    } else {
        (n * 6 - 1) * scale
    }
}

/// Premultiplied 0xAARRGGBB software canvas for crisp HUD widgets.
struct Canvas {
    w: u32,
    h: u32,
    px: Vec<u32>,
}

impl Canvas {
    fn new(w: u32, h: u32) -> Self {
        Canvas { w, h, px: vec![0; (w * h) as usize] }
    }

    fn into_overlay(self, x: i32, y: i32) -> Overlay {
        Overlay { x, y, w: self.w, h: self.h, pixels: self.px }
    }

    #[inline]
    fn blend_pixel(&mut self, x: u32, y: u32, rgba: (u8, u8, u8, u8)) {
        if x >= self.w || y >= self.h || rgba.3 == 0 {
            return;
        }
        let idx = (y * self.w + x) as usize;
        let sa = rgba.3 as u32;
        let sr = (rgba.0 as u32 * sa + 127) / 255;
        let sg = (rgba.1 as u32 * sa + 127) / 255;
        let sb = (rgba.2 as u32 * sa + 127) / 255;
        let dst = self.px[idx];
        let da = dst >> 24;
        if da == 0 || sa == 255 {
            self.px[idx] = sa << 24 | sr << 16 | sg << 8 | sb;
            return;
        }
        let inv = 255 - sa;
        let oa = (sa + (da * inv + 127) / 255).min(255);
        let or = (sr + (((dst >> 16) & 0xff) * inv + 127) / 255).min(oa);
        let og = (sg + (((dst >> 8) & 0xff) * inv + 127) / 255).min(oa);
        let ob = (sb + ((dst & 0xff) * inv + 127) / 255).min(oa);
        self.px[idx] = oa << 24 | or << 16 | og << 8 | ob;
    }

    fn fill_rect(&mut self, x: u32, y: u32, w: u32, h: u32, rgba: (u8, u8, u8, u8)) {
        let x1 = (x + w).min(self.w);
        let y1 = (y + h).min(self.h);
        for py in y..y1 {
            for px in x..x1 {
                self.blend_pixel(px, py, rgba);
            }
        }
    }

    fn hline(&mut self, x: u32, y: u32, w: u32, rgba: (u8, u8, u8, u8)) {
        self.fill_rect(x, y, w, 1, rgba);
    }

    fn circle(&mut self, cx: u32, cy: u32, r: u32, rgba: (u8, u8, u8, u8)) {
        let rf = r as f32;
        let x0 = cx.saturating_sub(r + 1);
        let y0 = cy.saturating_sub(r + 1);
        let x1 = (cx + r + 2).min(self.w);
        let y1 = (cy + r + 2).min(self.h);
        for py in y0..y1 {
            for px in x0..x1 {
                let dx = px as f32 - cx as f32;
                let dy = py as f32 - cy as f32;
                let d = (dx * dx + dy * dy).sqrt() - rf;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_pixel(px, py, (rgba.0, rgba.1, rgba.2, (rgba.3 as f32 * cov).round() as u8));
                }
            }
        }
    }

    fn rounded_rect(
        &mut self,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        radius: u32,
        fill: (u8, u8, u8, u8),
        border: Option<(u8, u8, u8, u8)>,
    ) {
        if w == 0 || h == 0 {
            return;
        }
        let r = (radius as f32).min(w as f32 * 0.5).min(h as f32 * 0.5);
        let bx = w as f32 * 0.5 - r;
        let by = h as f32 * 0.5 - r;
        let cx = x as f32 + w as f32 * 0.5;
        let cy = y as f32 + h as f32 * 0.5;
        let x1 = (x + w).min(self.w);
        let y1 = (y + h).min(self.h);
        for py in y..y1 {
            for px in x..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - bx;
                let dy = (py as f32 + 0.5 - cy).abs() - by;
                let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - r;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                self.blend_pixel(px, py, (fill.0, fill.1, fill.2, (fill.3 as f32 * cov).round() as u8));
                if let Some(bc) = border {
                    // 1px inner ring along the rounded boundary.
                    let ring = (0.5 - (dist + 0.5).abs()).clamp(0.0, 1.0);
                    if ring > 0.0 {
                        self.blend_pixel(px, py, (bc.0, bc.1, bc.2, (bc.3 as f32 * ring).round() as u8));
                    }
                }
            }
        }
    }

    fn text(&mut self, mut x: u32, y: u32, s: &str, scale: u32, rgba: (u8, u8, u8, u8)) {
        let scale = scale.max(1);
        for b in s.bytes() {
            let rows = glyph_5x7(b);
            for (ry, &bits) in rows.iter().enumerate() {
                for rx in 0..5u32 {
                    if (bits >> (4 - rx)) & 1 != 0 {
                        self.fill_rect(x + rx * scale, y + ry as u32 * scale, scale, scale, rgba);
                    }
                }
            }
            x += 6 * scale;
            if x >= self.w {
                break;
            }
        }
    }
}

/// Minimal 5x7 bitmap font for ASCII 32..=126 (5 bits wide, 7 rows tall).
fn glyph_5x7(b: u8) -> [u8; 7] {
    match b {
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        b'b' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x1E],
        b'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x11, 0x0E],
        b'd' => [0x01, 0x01, 0x0F, 0x11, 0x11, 0x11, 0x0F],
        b'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        b'f' => [0x06, 0x09, 0x08, 0x1C, 0x08, 0x08, 0x08],
        b'g' => [0x00, 0x0F, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        b'h' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x11],
        b'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        b'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        b'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        b'l' => [0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x15, 0x15],
        b'n' => [0x00, 0x00, 0x1E, 0x11, 0x11, 0x11, 0x11],
        b'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        b'p' => [0x00, 0x00, 0x1E, 0x11, 0x1E, 0x10, 0x10],
        b'q' => [0x00, 0x00, 0x0F, 0x11, 0x0F, 0x01, 0x01],
        b'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        b's' => [0x00, 0x00, 0x0F, 0x10, 0x0E, 0x01, 0x1E],
        b't' => [0x08, 0x08, 0x1C, 0x08, 0x08, 0x09, 0x06],
        b'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        b'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0A],
        b'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        b'y' => [0x00, 0x00, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        b'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        b'3' => [0x1F, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        b',' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x08],
        b':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b'+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        b'/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        b'|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        b')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        b'[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        b']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        b'!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        b'?' => [0x0E, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
        b'%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        b'_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        b'=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        b'@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
        _ => [0x00; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_renders_valid_premultiplied_overlays() {
        let mut hud = Hud::default();
        hud.visible = true;
        hud.show_toast("Audio Muted", Tone::Warn, Duration::from_secs(2));
        hud.note_sample(32);
        hud.note_sample(88);
        hud.note_sample(165);
        let info = Telemetry {
            rtt_ms: Some(42),
            input_ms: Some(58),
            fps: 60,
            gpu: true,
            quic: true,
            muted: true,
            has_frame: true,
            server: "10.0.0.1:7878".into(),
            ..Default::default()
        };
        let layers = hud.render(1280, 720, 1.0, &info);
        assert_eq!(layers.len(), 2, "expected toast + stats panel");
        for o in &layers {
            assert!(o.w > 0 && o.h > 0);
            assert_eq!(o.pixels.len(), (o.w * o.h) as usize);
            // Every pixel must satisfy premultiplied alpha invariant: r,g,b <= a.
            for &px in &o.pixels {
                let a = px >> 24;
                let r = (px >> 16) & 0xff;
                let g = (px >> 8) & 0xff;
                let b = px & 0xff;
                assert!(r <= a && g <= a && b <= a, "non-premultiplied pixel {px:#010x}");
            }
        }
    }

    #[test]
    fn center_card_shown_before_first_frame() {
        let mut hud = Hud::default();
        let info = Telemetry {
            has_frame: false,
            status: Some("connecting…".into()),
            server: "203.0.113.7:7878".into(),
            ..Default::default()
        };
        let layers = hud.render(1280, 720, 1.0, &info);
        assert_eq!(layers.len(), 1);
        assert!(layers[0].x > 0 && layers[0].y > 0);
    }

    #[test]
    fn download_card_hit_test_triggers_actions() {
        let mut hud = Hud::default();
        let path = PathBuf::from("/tmp/report.pdf");
        hud.show_download(path.clone(), 2_500_000);
        let info = Telemetry { has_frame: true, ..Default::default() };
        let layers = hud.render(1280, 720, 1.0, &info);
        assert_eq!(layers.len(), 1);
        let btns = hud.download.as_ref().unwrap().buttons.clone();
        assert_eq!(btns.len(), 3);
        let (_, ox, oy, ow, oh) = btns[0];
        assert_eq!(hud.hit_test((ox + ow as i32 / 2) as f64, (oy + oh as i32 / 2) as f64), Some(HudAction::OpenDownload(path.clone())));
        let (_, fx, fy, fw, fh) = btns[1];
        assert_eq!(hud.hit_test((fx + fw as i32 / 2) as f64, (fy + fh as i32 / 2) as f64), Some(HudAction::RevealDownload(path)));
        let (_, cx, cy, cw, ch) = btns[2];
        assert_eq!(hud.hit_test((cx + cw as i32 / 2) as f64, (cy + ch as i32 / 2) as f64), Some(HudAction::DismissDownload));
    }

    #[test]
    fn duplicate_toast_suppressed_when_matching_status() {
        let mut hud = Hud::default();
        hud.show_toast("Downloading file.tar.gz (22% 134 KB/s)", Tone::Info, Duration::from_secs(2));
        let info = Telemetry {
            has_frame: true,
            status: Some("Downloading file.tar.gz (22% 134 KB/s)".into()),
            ..Default::default()
        };
        let layers = hud.render(1280, 720, 1.0, &info);
        assert_eq!(layers.len(), 1, "duplicate toast pill should be suppressed when matching status");
    }
}
