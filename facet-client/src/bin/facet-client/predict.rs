/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Local echo of typing: edits in a text field (typing, deleting, moving
//! the caret) and the input method's text being composed are drawn at the
//! browser's caret right away, with the page's own font file (the client
//! has the font files the page uses), and removed once the page's picture
//! shows them (a round trip later). See `Typing`.
//!
//! The browser reports the focused field's font (`{"t":"caret", ...,
//! "font": {family, size, weight, italic, color, background, dpr}}`) and,
//! for plain text fields and the caret's text in rich text editors, the
//! caret's line (`"line": {b, a, w}`); fields
//! where the text would not look the same (password, text-transform,
//! letter-spacing, right-to-left, vertical) or with a selection report no
//! font, and nothing is predicted there.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use facet::Overlay;

use crate::diag::log;

struct Entry {
    family: String,
    weight: u16,
    italic: bool,
    data: Arc<Vec<u8>>,
}

static FONTS: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

/// Indexes a font file the page uses by its family name(s).
pub fn note_font(data: &Arc<Vec<u8>>) {
    let Ok(face) = ttf_parser::Face::parse(data, 0) else { return };
    let mut families: Vec<String> = face
        .names()
        .into_iter()
        .filter(|n| n.name_id == ttf_parser::name_id::TYPOGRAPHIC_FAMILY || n.name_id == ttf_parser::name_id::FAMILY)
        .filter_map(|n| n.to_string())
        .map(|f| f.to_lowercase())
        .collect();
    families.sort();
    families.dedup();
    let (weight, italic) = (face.weight().to_number(), face.is_italic());
    let mut fonts = FONTS.lock().unwrap_or_else(|e| e.into_inner());
    for family in families {
        if fonts.iter().any(|e| e.family == family && e.weight == weight && e.italic == italic) {
            continue;
        }
        fonts.push(Entry { family, weight, italic, data: data.clone() });
    }
}

/// How the focused field draws text (device pixels of the browser window).
#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    families: Vec<String>,
    size: f32,
    weight: u16,
    italic: bool,
    color: [u8; 3],
    /// The field's background where it is a solid color: guesses are drawn
    /// on it, which also hides the browser's caret where it still is.
    background: Option<[u8; 3]>,
    /// Which field (the browser numbers them), for pausing guesses there.
    field: Option<u64>,
}

/// The field style of a caret event, if typing there can be predicted.
pub fn style(caret: &serde_json::Value) -> Option<Style> {
    let f = caret.get("font")?;
    let families = f["family"]
        .as_str()?
        .split(',')
        .map(|s| s.trim().trim_matches(|c| c == '"' || c == '\'').to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let size = (f["size"].as_f64()? * f["dpr"].as_f64().unwrap_or(1.0)) as f32;
    let color = parse_color(f["color"].as_str()?)?;
    (size > 2.0 && size < 400.0).then_some(Style {
        families,
        size,
        weight: f["weight"].as_u64().unwrap_or(400) as u16,
        italic: f["italic"].as_bool().unwrap_or(false),
        color,
        background: f["background"].as_str().and_then(parse_color),
        field: f["field"].as_u64(),
    })
}

/// `rgb(r, g, b)` / `rgba(r, g, b, a)` (opaque enough to draw).
fn parse_color(s: &str) -> Option<[u8; 3]> {
    let inner = s.strip_prefix("rgba(").or_else(|| s.strip_prefix("rgb("))?.strip_suffix(')')?;
    let v: Vec<f32> = inner.split(|c| c == ',' || c == ' ' || c == '/').filter(|p| !p.is_empty()).filter_map(|p| p.parse().ok()).collect();
    if v.len() < 3 || v.get(3).is_some_and(|a| *a < 0.5) {
        return None;
    }
    Some([v[0] as u8, v[1] as u8, v[2] as u8])
}

fn find(style: &Style) -> Option<Arc<Vec<u8>>> {
    let fonts = FONTS.lock().unwrap_or_else(|e| e.into_inner());
    style.families.iter().find_map(|fam| {
        fonts
            .iter()
            .filter(|e| &e.family == fam)
            .min_by_key(|e| ((e.italic != style.italic) as u32, e.weight.abs_diff(style.weight)))
            .map(|e| e.data.clone())
    })
}

/// The line around the caret, as the browser last showed it (text fields
/// only: their text is plain).
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    before: Vec<char>,
    after: Vec<char>,
    /// The field's content width (device pixels): longer lines wrap or
    /// scroll, which is not predicted.
    limit: f32,
}

/// The caret's line in a caret event, if the browser sent it.
pub fn line(caret: &serde_json::Value) -> Option<Line> {
    let l = caret.get("line")?;
    Some(Line {
        before: plain(l["b"].as_str()?),
        after: plain(l["a"].as_str()?),
        limit: l["w"].as_f64()? as f32,
    })
}

/// Rich text editors type spaces as no-break spaces (so that they show):
/// the same as typed spaces here.
fn plain(s: &str) -> Vec<char> {
    s.chars().map(|c| if c == '\u{a0}' { ' ' } else { c }).collect()
}

/// After the page did something else than guessed, no guesses in that
/// field for this long.
const PAUSE: Duration = Duration::from_secs(3);

/// An edit the user made in a text field.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Insert(String),
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
}

/// A line of text and the caret in it.
#[derive(Clone, Debug, PartialEq)]
struct Text {
    s: Vec<char>,
    c: usize,
}

impl Text {
    /// `op` applied, if it stays on this line (and the result is known).
    fn apply(&self, op: &Op) -> Option<Text> {
        let mut t = self.clone();
        match op {
            Op::Insert(s) => {
                let n = s.chars().count();
                t.s.splice(t.c..t.c, s.chars());
                t.c += n;
            }
            Op::Backspace if t.c > 0 => {
                t.s.remove(t.c - 1);
                t.c -= 1;
            }
            Op::Delete if t.c < t.s.len() => {
                t.s.remove(t.c);
            }
            Op::Left if t.c > 0 => t.c -= 1,
            Op::Right if t.c < t.s.len() => t.c += 1,
            Op::Home => t.c = 0,
            Op::End => t.c = t.s.len(),
            _ => return None,
        }
        Some(t)
    }
}

/// The browser's last consistent view of the caret's line.
struct Base {
    text: Text,
    /// The caret's top-left corner and height (browser window pixels).
    x: f64,
    y: f64,
    h: f64,
    limit: f32,
}

/// Edits drawn before the page shows them.
///
/// In text fields (the browser sends the caret's line), edits apply to
/// the line the browser last showed: each caret event is matched against
/// the states the edits lead through, so the edits the page has made are
/// known, and one matching none (the page did something else: autocomplete,
/// a script, a length limit) ends all guesses and pauses them in that
/// field. An edit goes once the browser has made it and a picture shows
/// it. What changed is redrawn on the field's background, so deleting,
/// moving the caret and inserting in the middle of a line look as they
/// will.
///
/// After an input whose effect is not guessed (another key, a click) and
/// while paused, edits are still recorded but not drawn: the line the
/// browser reports may already have some of them. Once a picture shows
/// that input (and the pause is over), the next two reports tell how many
/// (or, if typing stopped, a picture showing them all).
///
/// Elsewhere (rich text editors where the caret is not in plain text),
/// only typed characters are drawn, at the caret, until a picture shows
/// them.
///
/// The input method's text being composed (never sent to the page until
/// it is committed) is drawn after the edits, underlined.
#[derive(Default)]
pub struct Typing {
    style: Option<Style>,
    caret: Option<(f64, f64, f64, f64)>,
    base: Option<Base>,
    /// The state the edits start from (no newer than the picture shown).
    anchor: Option<Text>,
    /// (input number, edit, when), oldest first.
    ops: Vec<(u64, Op, Instant)>,
    /// How many of `ops` the browser has made (`base` is their result).
    confirmed: usize,
    preedit: String,
    /// The edits pending were guessed without the browser's line (they
    /// go when a picture shows them, even once the line is known).
    simple: bool,
    /// No guesses in this field until then.
    paused: Option<(u64, Instant)>,
    pauses: u32,
    /// The newest input whose effect is not guessed: edits are recorded,
    /// not drawn, until a picture shows it.
    hold: Option<u64>,
    /// `ops` were recorded while holding or paused.
    recorded: bool,
    /// `anchor` (a report) may already have made some of `ops`.
    loose: bool,
    /// Pictures say which input they show (the server sends input echoes;
    /// browsers without them leave guesses unconfirmed: none are made).
    echo: bool,
    /// Characters guessed, and how long the page took to show them (ms).
    guessed: u32,
    waits: Vec<u32>,
    typed_at: VecDeque<(u64, Instant)>,
    /// Start of the current local caret blink phase (resets to visible on any
    /// keystroke or caret movement; eliminates 500 ms server blink repaints).
    blink_since: Option<Instant>,
}

/// Half-period of the local client-driven caret blink (530 ms visible, 530 ms hidden).
const BLINK_HALF: Duration = Duration::from_millis(530);

impl Typing {
    /// Edits are matched against the browser's line (else only typing).
    fn lines(&self) -> bool {
        !self.simple && self.base.is_some() && self.style.as_ref().is_some_and(|s| s.background.is_some())
    }

    fn paused(&self) -> bool {
        matches!((self.paused, self.style.as_ref().and_then(|s| s.field)), (Some((f, until)), Some(g)) if f == g && Instant::now() < until)
    }

    /// Edits are recorded but not drawn (see `Typing`).
    fn unsure(&self) -> bool {
        self.hold.is_some() || self.paused() || self.recorded || self.loose
    }

    /// Whether anything is drawn.
    pub fn active(&self) -> bool {
        (!self.ops.is_empty() && !self.unsure()) || !self.preedit.is_empty()
    }

    /// The page did something else than guessed: all guesses go, and none
    /// are made in this field for a while.
    fn mismatch(&mut self, why: &str) {
        if let Some(f) = self.style.as_ref().and_then(|s| s.field) {
            self.paused = Some((f, Instant::now() + PAUSE));
            self.pauses += 1;
            if self.pauses <= 3 || self.pauses % 50 == 0 {
                log(&format!("typing: {why}; no guesses in this field for {} s ({} times so far)", PAUSE.as_secs(), self.pauses));
            }
        }
        // Edits on their way still change the line.
        let last = self.ops.last().map(|o| o.0);
        self.unknown(last);
    }

    /// Holding and the pause are over: from the line the browser last
    /// reported, which may have made some of the recorded edits.
    fn settle(&mut self) {
        if self.recorded && self.hold.is_none() && !self.paused() {
            self.recorded = false;
            self.anchor = self.base.as_ref().map(|b| b.text.clone());
            self.confirmed = 0;
            self.loose = !self.ops.is_empty() && self.anchor.is_some();
            if self.anchor.is_none() {
                self.ops.clear();
            }
        }
    }

    /// A caret event: where the caret is, the field's style, and (from the
    /// browser's text field reports) its line.
    pub fn caret(&mut self, rect: Option<(f64, f64, f64, f64)>, style: Option<Style>, line: Option<Line>) {
        if rect != self.caret {
            self.blink_since = rect.map(|_| Instant::now());
        }
        self.caret = rect;
        self.style = style;
        let (Some((x, y, _, h)), Some(_)) = (rect, &self.style) else {
            self.base = None;
            self.preedit.clear();
            self.clear();
            return;
        };
        let Some(line) = line else { return };
        self.settle();
        // Guesses made without it stay as they are until they go.
        let keep = self.simple && !self.ops.is_empty();
        let mut s = line.before;
        let c = s.len();
        s.extend(line.after);
        let text = Text { s, c };
        self.base = Some(Base { text: text.clone(), x, y, h, limit: line.limit });
        if keep || self.recorded || self.hold.is_some() {
            return;
        }
        if self.loose {
            // The earlier report made ops[..j], this one ops[..k] (the
            // fewest, as below); the same text again tells nothing.
            let a = self.anchor.clone().unwrap();
            if a == text {
                return;
            }
            let found = (0..self.ops.len()).find_map(|j| {
                let mut t = a.clone();
                for k in j..self.ops.len() {
                    t = t.apply(&self.ops[k].1)?;
                    if t == text {
                        return Some((j, k + 1));
                    }
                }
                None
            });
            match found {
                Some((j, k)) => {
                    self.ops.drain(..j);
                    self.confirmed = k - j;
                    self.loose = false;
                }
                // Not after it (the earlier report was older than thought):
                // from this one.
                None => self.anchor = Some(text),
            }
            return;
        }
        let states = self.states();
        // The edits the browser has made (in order). Edits can lead back to
        // an earlier state (typing and deleting a character): the fewest,
        // as reports come in order; pictures tell when it made more.
        match (self.confirmed..states.len()).find(|&k| states[k] == text) {
            Some(k) if self.anchor.is_some() => self.confirmed = k,
            _ if !self.ops.is_empty() && self.anchor.is_some() => self.mismatch("the page changed the text differently"),
            _ => self.clear(),
        }
    }

    /// The states the edits lead through, from `anchor` (empty if unknown).
    fn states(&self) -> Vec<Text> {
        let Some(a) = &self.anchor else { return Vec::new() };
        let mut v = vec![a.clone()];
        for (_, op, _) in &self.ops {
            match v.last().unwrap().apply(op) {
                Some(t) => v.push(t),
                None => break,
            }
        }
        v
    }

    /// An edit made (input number `q`): drawn if it can be.
    pub fn op(&mut self, q: u64, op: Op) {
        self.blink_since = Some(Instant::now());
        if self.style.is_none() || self.caret.is_none() || !self.echo {
            return self.unknown(Some(q));
        }
        self.settle();
        // Recorded edits no report told about (two round trips after the
        // last): they changed nothing there is to see (End at the end, an
        // input with no picture), so the browser's line has them.
        let rtt = facet::RTT_MS.load(std::sync::atomic::Ordering::Relaxed).max(20);
        if self.loose && self.ops.last().is_some_and(|o| o.2.elapsed() > Duration::from_millis(2 * rtt + 50)) {
            self.clear();
        }
        if self.hold.is_some() || self.paused() {
            // Recorded where the browser's line will tell (see `Typing`).
            if self.base.is_none() || self.style.as_ref().is_some_and(|s| s.background.is_none()) {
                return self.unknown(Some(q));
            }
            self.recorded = true;
            self.simple = false;
        } else if !self.loose {
            let ok = if self.lines() {
                self.states().last().and_then(|t| t.apply(&op)).is_some()
            } else {
                matches!(op, Op::Insert(_))
            };
            if !ok {
                return self.unknown(Some(q));
            }
            if self.ops.is_empty() {
                self.simple = !self.lines();
            }
        }
        if let Op::Insert(s) = &op {
            for _ in s.chars() {
                self.typed_at.push_back((q, Instant::now()));
            }
        }
        self.ops.push((q, op, Instant::now()));
    }

    /// An input whose effect is not guessed (number `q`, if numbered): no
    /// guesses until a picture shows it.
    pub fn unknown(&mut self, q: Option<u64>) {
        self.clear();
        if let Some(q) = q {
            self.hold = Some(self.hold.map_or(q, |h| h.max(q)));
        }
    }

    /// No guesses: what the browser last showed is what there is.
    pub fn clear(&mut self) {
        self.ops.clear();
        self.confirmed = 0;
        self.simple = false;
        self.recorded = false;
        self.loose = false;
        self.anchor = self.base.as_ref().map(|b| b.text.clone());
    }

    /// The input method's text being composed ("" when none).
    pub fn preedit(&mut self, s: String) {
        self.preedit = s;
    }

    /// The picture now shows input up to `shown`: true if what is drawn
    /// changed.
    pub fn presented(&mut self, shown: u64) -> bool {
        self.echo |= shown > 0;
        while let Some(&(q, at)) = self.typed_at.front() {
            if q > shown {
                break;
            }
            self.typed_at.pop_front();
            self.guessed += 1;
            self.waits.push(at.elapsed().as_millis() as u32);
        }
        if self.waits.len() >= 50 {
            self.waits.sort_unstable();
            log(&format!(
                "typing: {} edits drawn at once; the page showed them {} ms later (median, p95 {} ms)",
                self.guessed,
                self.waits[self.waits.len() / 2],
                self.waits[self.waits.len() * 95 / 100]
            ));
            self.waits.clear();
        }
        let was = self.active();
        let before = self.ops.len();
        if self.hold.is_some_and(|q| q <= shown) {
            self.hold = None;
        }
        self.settle();
        let late = self.ops.first().is_some_and(|o| o.2.elapsed() > Duration::from_secs(2));
        if self.loose || self.recorded {
            // A picture shows them all: the browser's last report has them.
            if self.ops.last().is_some_and(|o| o.0 <= shown) && !self.recorded {
                self.clear();
            } else if late {
                let last = self.ops.last().map(|o| o.0);
                self.unknown(last);
            }
        } else if late {
            // A guess the page never shows (it refused the edit).
            self.mismatch("the page did not show an edit in 2 s");
        } else if self.lines() {
            // In the picture, so made by the browser: where its last report
            // is that state, the report was after them.
            let done = self.ops.iter().take_while(|o| o.0 <= shown).count();
            if done > self.confirmed && self.base.as_ref().map(|b| &b.text) == self.states().get(done) {
                self.confirmed = done;
            }
            // Made by the browser and in the picture: the new anchor.
            let r = self.ops.iter().take(self.confirmed).take_while(|o| o.0 <= shown).count();
            if r > 0 {
                self.anchor = self.states().get(r).cloned();
                self.ops.drain(..r);
                self.confirmed -= r;
            }
        } else {
            self.ops.retain(|o| o.0 > shown);
            if self.ops.is_empty() {
                // From the browser's line from now on, where it sends it.
                self.clear();
            }
        }
        self.ops.len() != before || self.active() != was
    }

    /// Next instant when the local caret blink toggles phase (used to wake the
    /// window event loop without polling when an editable field has focus).
    pub fn next_blink_deadline(&self, now: Instant) -> Option<Instant> {
        if self.active() {
            return None;
        }
        let since = self.blink_since?;
        let style = self.style.as_ref()?;
        style.background?;
        self.caret?;
        let elapsed_ms = now.saturating_duration_since(since).as_millis() as u64;
        let half_ms = BLINK_HALF.as_millis() as u64;
        let next_step = (elapsed_ms / half_ms + 1) * half_ms;
        Some(since + Duration::from_millis(next_step))
    }

    /// Solid-background patch covering the server's static caret during the
    /// hidden half of the local 530 ms blink cycle.
    fn blink_hide_overlay(&self) -> Option<Overlay> {
        let since = self.blink_since?;
        let elapsed_ms = since.elapsed().as_millis() as u64;
        if (elapsed_ms / BLINK_HALF.as_millis() as u64) % 2 == 0 {
            return None; // visible phase: show the browser's static caret
        }
        let (x, y, cw, ch) = self.caret?;
        let bg = self.style.as_ref()?.background?;
        let w = (cw.ceil().max(2.0) as u32) + 2;
        let h = ch.ceil().max(1.0) as u32;
        let px = 0xff00_0000 | (bg[0] as u32) << 16 | (bg[1] as u32) << 8 | (bg[2] as u32);
        Some(Overlay {
            x: (x.floor() as i32) - 1,
            y: y.round() as i32,
            w,
            h,
            pixels: vec![px; (w * h) as usize],
        })
    }

    /// The guesses drawn, or None (nothing to draw, or it cannot be drawn
    /// as the page would: then the page's own picture is left as is).
    pub fn overlay(&self) -> Option<Overlay> {
        if !self.active() {
            return self.blink_hide_overlay();
        }
        let style = self.style.as_ref()?;
        let data = find(style)?;
        let font = FontRef::try_from_slice(&data).ok()?;
        let m = Metrics::new(&font, style)?;
        let pre: Vec<char> = self.preedit.chars().collect();
        if self.lines() && !self.unsure() {
            let base = self.base.as_ref()?;
            let states = self.states();
            if states.len() != self.ops.len() + 1 {
                return None;
            }
            let target = states.last()?;
            let mut s = target.s.clone();
            s.splice(target.c..target.c, pre.iter().copied());
            let caret = target.c + pre.len();
            // From where any state that may be on screen differs.
            let p = states
                .iter()
                .map(|t| common(&t.s, &s).min(t.c))
                .chain([target.c])
                .min()?
                .min(base.text.c);
            let w = |chars: &[char]| m.width(chars);
            let start = base.x - w(&base.text.s[p..base.text.c]) as f64;
            let line_start = base.x - w(&base.text.s[..base.text.c]) as f64;
            if w(&s) > base.limit + 1.0 || w(&base.text.s) > base.limit + 1.0 || line_start < 0.0 {
                return None; // wraps or scrolls
            }
            let clear = states.iter().map(|t| w(&t.s[p..])).fold(0.0, f32::max);
            draw(&m, style, &s[p..], caret - p, (target.c - p)..(target.c - p + pre.len()), start, base.y, base.h, clear)
        } else {
            let (x, y, _, h) = self.caret?;
            // (Edits not drawn while unsure: the composition only.)
            let guessed = if self.unsure() { &[][..] } else { &self.ops[..] };
            let mut s: Vec<char> = guessed.iter().filter_map(|o| if let Op::Insert(t) = &o.1 { Some(t.chars()) } else { None }).flatten().collect();
            let n = s.len();
            s.extend(pre.iter().copied());
            draw(&m, style, &s, s.len(), n..s.len(), x, y, h, 0.0)
        }
    }
}

/// How many leading characters `a` and `b` share.
fn common(a: &[char], b: &[char]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// A font at the field's size.
struct Metrics<'a> {
    font: &'a FontRef<'a>,
    scale: PxScale,
}

impl<'a> Metrics<'a> {
    fn new(font: &'a FontRef<'a>, style: &Style) -> Option<Self> {
        let upem = font.units_per_em()?;
        Some(Metrics { font, scale: PxScale::from(style.size * font.height_unscaled() / upem) })
    }

    /// Glyphs for `text` (None if one is missing: the page would fall
    /// back to another font) and where each starts, after `pen`.
    fn layout(&self, text: &[char], mut pen: f32) -> Option<(Vec<ab_glyph::GlyphId>, Vec<f32>, f32)> {
        let sf = self.font.as_scaled(self.scale);
        let (mut ids, mut xs) = (Vec::new(), Vec::new());
        let mut last = None;
        for &c in text {
            let id = self.font.glyph_id(c);
            if id.0 == 0 && !c.is_whitespace() {
                return None;
            }
            if let Some(prev) = last {
                pen += sf.kern(prev, id);
            }
            ids.push(id);
            xs.push(pen);
            pen += sf.h_advance(id);
            last = Some(id);
        }
        Some((ids, xs, pen))
    }

    fn width(&self, text: &[char]) -> f32 {
        self.layout(text, 0.0).map_or(f32::INFINITY, |l| l.2)
    }
}

/// `text` drawn from (`x`, `y`) (the caret's top, the baseline one ascent
/// below) with the caret before character `caret` and `underline`d
/// characters; at least `clear` wide on a solid background.
#[allow(clippy::too_many_arguments)]
fn draw(m: &Metrics, style: &Style, text: &[char], caret: usize, underline: std::ops::Range<usize>, x: f64, y: f64, caret_h: f64, clear: f32) -> Option<Overlay> {
    let sf = m.font.as_scaled(m.scale);
    let (ascent, descent) = (sf.ascent(), sf.descent());
    // At least as tall as the browser's caret, to cover all of it.
    let h = (ascent - descent).max(caret_h as f32).ceil().max(1.0) as usize;
    let caret_w = (style.size / 16.0).round().max(1.0) as usize;
    // On a solid background, a strip left of the text too: the browser's
    // caret may be drawn about there, and is covered.
    let pad = if style.background.is_some() { caret_w } else { 0 };
    let ox = x.floor();
    let (ids, xs, end) = m.layout(text, pad as f32 + (x - ox) as f32)?;
    let w = (end.max(pad as f32 + clear)).ceil() as usize + caret_w + 1;
    let mut cov = vec![0f32; w * h];
    for (id, &gx0) in ids.iter().zip(&xs) {
        let Some(o) = m.font.outline_glyph(id.with_scale_and_position(m.scale, ab_glyph::point(gx0, ascent))) else { continue };
        let b = o.px_bounds();
        o.draw(|gx, gy, c| {
            let (px, py) = (b.min.x as i64 + gx as i64, b.min.y as i64 + gy as i64);
            if px >= 0 && py >= 0 && (px as usize) < w && (py as usize) < h {
                let i = py as usize * w + px as usize;
                cov[i] = (cov[i] + c).min(1.0);
            }
        });
    }
    let at = |i: usize| xs.get(i).copied().unwrap_or(end);
    // The composition's underline, a pixel under the baseline.
    if !underline.is_empty() {
        let row = ((ascent + 1.0).round() as usize).min(h - 1);
        for col in at(underline.start).round() as usize..(at(underline.end).round() as usize).min(w) {
            cov[row * w + col] = 1.0;
        }
    }
    // The caret, where the browser will draw it.
    let cx = at(caret).round() as usize;
    for row in 0..h {
        for col in cx..(cx + caret_w).min(w) {
            cov[row * w + col] = 1.0;
        }
    }
    let fg = style.color.map(|c| c as f32);
    let pixels = cov
        .iter()
        .map(|&a| match style.background {
            Some(bg) => {
                let p = |i: usize| (fg[i] * a + bg[i] as f32 * (1.0 - a) + 0.5) as u32;
                0xff00_0000 | p(0) << 16 | p(1) << 8 | p(2)
            }
            None => {
                let p = |i: usize| (fg[i] * a + 0.5) as u32;
                ((a * 255.0 + 0.5) as u32) << 24 | p(0) << 16 | p(1) << 8 | p(2)
            }
        })
        .collect();
    Some(Overlay { x: ox as i32 - pad as i32, y: y.round() as i32, w: w as u32, h: h as u32, pixels })
}

/// Draws `o` (premultiplied 0xAARRGGBB) over `buf` (`bw` wide, 0x00RRGGBB)
/// with its corner at (`x`, `y`).
pub fn blend(buf: &mut [u32], bw: usize, bh: usize, o: &Overlay, x: i32, y: i32) {
    for oy in 0..o.h as i32 {
        let by = y + oy;
        if by < 0 || by as usize >= bh {
            continue;
        }
        for ox in 0..o.w as i32 {
            let bx = x + ox;
            if bx < 0 || bx as usize >= bw {
                continue;
            }
            let s = o.pixels[(oy as u32 * o.w + ox as u32) as usize];
            let d = &mut buf[by as usize * bw + bx as usize];
            *d = facet::blend_premultiplied(s, *d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session whose server sends input echoes.
    fn typing() -> Typing {
        Typing { echo: true, ..Default::default() }
    }

    #[test]
    fn no_guesses_without_echoes() {
        let mut t = Typing::default();
        event(&mut t, "ab|");
        t.op(1, Op::Insert("c".into()));
        assert!(!t.active());
        // The first picture with an echo: guesses once it shows the input.
        t.presented(1);
        event(&mut t, "abc|");
        t.op(2, Op::Insert("d".into()));
        assert!(t.active());
    }

    #[test]
    fn colors_and_families() {
        assert_eq!(parse_color("rgb(10, 20, 30)"), Some([10, 20, 30]));
        assert_eq!(parse_color("rgba(10, 20, 30, 0.1)"), None);
        let v = serde_json::json!({"t":"caret","x":1,"y":2,"w":1,"h":16,
            "font":{"family":"\"Segoe UI\", Arial, sans-serif","size":13.0,"weight":400,"italic":false,"color":"rgb(0, 0, 0)","dpr":1.5}});
        let s = style(&v).unwrap();
        assert_eq!(s.families, ["segoe ui", "arial", "sans-serif"]);
        assert_eq!(s.size, 19.5);
        assert_eq!(s.background, None);
        let mut v = v;
        v["font"]["background"] = "rgb(255, 255, 255)".into();
        assert_eq!(style(&v).unwrap().background, Some([255, 255, 255]));
        assert!(style(&serde_json::json!({"t":"caret","x":1})).is_none());
    }

    fn text(s: &str) -> Text {
        let c = s.find('|').unwrap();
        Text { s: s.replace('|', "").chars().collect(), c: s[..c].chars().count() }
    }

    #[test]
    fn edits() {
        let t = text("ab|c");
        assert_eq!(t.apply(&Op::Insert("xy".into())), Some(text("abxy|c")));
        assert_eq!(t.apply(&Op::Backspace), Some(text("a|c")));
        assert_eq!(t.apply(&Op::Delete), Some(text("ab|")));
        assert_eq!(t.apply(&Op::Left), Some(text("a|bc")));
        assert_eq!(t.apply(&Op::Home), Some(text("|abc")));
        assert_eq!(text("|ab").apply(&Op::Backspace), None, "joins lines");
        assert_eq!(text("ab|").apply(&Op::Right), None, "next line");
    }

    fn event(t: &mut Typing, s: &str) {
        let (b, a) = s.split_once('|').unwrap();
        let line = Line { before: b.chars().collect(), after: a.chars().collect(), limit: 500.0 };
        let style = Style { families: vec![], size: 12.0, weight: 400, italic: false, color: [0; 3], background: Some([255; 3]), field: Some(1) };
        t.caret(Some((10.0, 10.0, 1.0, 14.0)), Some(style), Some(line));
    }

    #[test]
    fn browser_catches_up() {
        let mut t = typing();
        event(&mut t, "ab|");
        t.op(1, Op::Insert("c".into()));
        t.op(2, Op::Backspace);
        t.op(3, Op::Left);
        assert_eq!(t.states().last(), Some(&text("a|b")));
        // The browser made the first edit; the picture does not show it yet.
        event(&mut t, "abc|");
        assert_eq!((t.confirmed, t.ops.len()), (1, 3));
        assert!(!t.presented(0));
        // Now it does: the edit goes, the rest still apply.
        assert!(t.presented(1));
        assert_eq!((t.confirmed, t.ops.len()), (0, 2));
        assert_eq!(t.states().last(), Some(&text("a|b")));
        // Shown before the browser's caret report arrives: kept until then.
        assert!(!t.presented(3));
        event(&mut t, "a|b");
        assert!(t.presented(3));
        assert!(!t.active());
    }

    #[test]
    fn page_does_something_else() {
        let mut t = typing();
        event(&mut t, "ab|");
        t.op(1, Op::Insert("c".into()));
        // Autocomplete: no guess matches, all go.
        event(&mut t, "abcdef|");
        assert!(!t.active());
        assert_eq!(t.states(), vec![text("abcdef|")]);
        // And none for a while in this field.
        t.op(2, Op::Insert("g".into()));
        assert!(!t.active());
        // Another field is not paused (once the browser caught up).
        t.clear();
        t.hold = None;
        t.style.as_mut().unwrap().field = Some(2);
        t.op(3, Op::Insert("g".into()));
        assert!(t.active());
        t.clear();
        // Edits that leave the line are not guessed.
        t.op(4, Op::Right);
        assert!(!t.active());
    }

    #[test]
    fn after_an_unknown_key() {
        let mut t = typing();
        event(&mut t, "ab|");
        // Down: where the caret goes is not guessed.
        t.unknown(Some(1));
        t.op(2, Op::End);
        assert!(!t.active());
        // A picture shows Down; the browser reported the new line, with
        // End made or not: recorded, not drawn.
        event(&mut t, "Bo|ld");
        assert!(t.presented(1) || !t.active());
        t.op(3, Op::Insert("e".into()));
        assert!(!t.active());
        // The next report tells: End made, "e" too.
        event(&mut t, "Bolde|");
        assert!(t.active() || t.ops.is_empty());
        assert_eq!(t.states().last(), Some(&text("Bolde|")));
        t.op(4, Op::Insert("r".into()));
        assert!(t.active());
        assert_eq!(t.states().last(), Some(&text("Bolder|")));
        assert!(t.paused.is_none());
    }

    #[test]
    fn recorded_edits_that_show_nothing() {
        let mut t = typing();
        event(&mut t, "Hello|");
        // Down puts the caret at the end already; End then changes nothing,
        // and no picture shows it.
        t.unknown(Some(1));
        t.op(2, Op::End);
        event(&mut t, "Bold|");
        t.presented(1);
        assert!(t.loose);
        // Typing much later: guessed from the line.
        t.ops[0].2 -= Duration::from_secs(1);
        t.op(3, Op::Insert("e".into()));
        assert!(t.active());
        assert_eq!(t.states().last(), Some(&text("Bolde|")));
    }

    #[test]
    fn typing_on_through_a_hold() {
        let mut t = typing();
        event(&mut t, "ab|");
        // Enter, then typing faster than pictures come.
        t.unknown(Some(1));
        for (q, c) in [(2, "c"), (3, "d"), (4, "e")] {
            t.op(q, Op::Insert(c.into()));
        }
        assert!(!t.active());
        // A picture shows Enter; the browser's report had "c" already.
        event(&mut t, "c|");
        t.presented(1);
        t.op(5, Op::Insert("f".into()));
        assert!(!t.active());
        // The next one has "cd": from there, guessed.
        event(&mut t, "cd|");
        assert!(t.active());
        assert_eq!(t.states().last(), Some(&text("cdef|")));
        // Typing stops after a hold: the picture showing all settles it.
        t.unknown(Some(6));
        t.op(7, Op::Insert("x".into()));
        event(&mut t, "x|");
        assert!(t.presented(7) || !t.active());
        assert!(t.ops.is_empty() && !t.unsure());
        t.op(8, Op::Insert("y".into()));
        assert_eq!(t.states().last(), Some(&text("xy|")));
    }

    #[test]
    fn back_to_an_earlier_state() {
        let mut t = typing();
        event(&mut t, "brw|");
        t.op(1, Op::Insert("n".into()));
        t.op(2, Op::Backspace);
        // Before or after both edits: taken as before.
        event(&mut t, "brw|");
        assert_eq!(t.confirmed, 0);
        event(&mut t, "brwn|");
        assert_eq!(t.confirmed, 1);
        event(&mut t, "brw|");
        assert_eq!(t.confirmed, 2);
        assert!(t.presented(2));
        assert!(!t.active());
        // No report after: the picture tells.
        t.op(3, Op::Insert("n".into()));
        t.op(4, Op::Backspace);
        event(&mut t, "brw|");
        assert!(t.presented(4));
        assert!(!t.active());
        assert!(t.paused.is_none());
    }

    #[test]
    fn guesses_made_before_the_line_is_known() {
        let mut t = typing();
        let style = Style { families: vec![], size: 12.0, weight: 400, italic: false, color: [0; 3], background: Some([255; 3]), field: Some(1) };
        // An empty paragraph: no line.
        t.caret(Some((10.0, 10.0, 1.0, 14.0)), Some(style), None);
        t.op(1, Op::Insert("a".into()));
        t.op(2, Op::Insert("b".into()));
        // The line comes with the first edit made: the guesses stay.
        event(&mut t, "a|");
        assert_eq!(t.ops.len(), 2);
        assert!(t.presented(1));
        assert!(t.active());
        // Once they went, edits are matched against the line.
        event(&mut t, "ab|");
        assert!(t.presented(2));
        assert!(!t.active());
        t.op(3, Op::Left);
        assert_eq!(t.states().last(), Some(&text("a|b")));
    }

    #[test]
    fn no_break_spaces() {
        let l = line(&serde_json::json!({"line": {"b": "a\u{a0}", "a": "", "w": 100.0}})).unwrap();
        assert_eq!(l.before, ['a', ' ']);
    }

    #[test]
    fn drawn() {
        // Needs a font file; DejaVu where the system has it.
        let Ok(data) = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf") else { return };
        note_font(&Arc::new(data));
        let style = Style { families: vec!["dejavu sans mono".into()], size: 16.0, weight: 400, italic: false, color: [0; 3], background: Some([255; 3]), field: Some(1) };
        let mut t = typing();
        let line = |b: &str, a: &str| Some(Line { before: b.chars().collect(), after: a.chars().collect(), limit: 500.0 });
        // Monospace: each character is the same width.
        t.caret(Some((100.0, 20.0, 1.0, 19.0)), Some(style.clone()), line("abcd", "ef"));
        assert!(t.overlay().is_none());
        // Backspace: redrawn from the deleted character on, over what was
        // there (the old tail), with the caret one character left.
        t.op(1, Op::Backspace);
        let o = t.overlay().unwrap();
        let data = find(&style).unwrap();
        let font = FontRef::try_from_slice(&data).unwrap();
        let m = Metrics::new(&font, &style).unwrap();
        let ch = m.width(&['a']);
        let start = (100.0 - ch).floor() as i32;
        assert_eq!(o.x, start - 1, "starts at the deleted character, less the pad");
        assert!(o.w as f32 >= 3.0 * ch, "covers the old \"def\"");
        assert!(o.pixels.iter().all(|p| p >> 24 == 0xff), "opaque on the background");
        // Composing: drawn after the edits, underlined.
        t.preedit("xy".into());
        let o2 = t.overlay().unwrap();
        assert_eq!(o2.x, o.x);
        assert!(o2.w > o.w);
        // A line too long for the field is left to the page.
        let mut t = typing();
        t.caret(Some((100.0, 20.0, 1.0, 19.0)), Some(style.clone()), Some(Line { before: "abcd".chars().collect(), after: vec![], limit: 3.0 * ch }));
        t.op(2, Op::Insert("e".into()));
        assert!(t.overlay().is_none());
    }

    #[test]
    fn without_lines_only_typing() {
        let mut t = typing();
        let style = Style { families: vec![], size: 12.0, weight: 400, italic: false, color: [0; 3], background: None, field: Some(1) };
        t.caret(Some((10.0, 10.0, 1.0, 14.0)), Some(style), None);
        t.op(1, Op::Insert("a".into()));
        assert!(t.active());
        t.op(2, Op::Backspace);
        assert!(!t.active());
        // Guessed again once the browser made the backspace.
        t.presented(2);
        t.caret(Some((10.0, 10.0, 1.0, 14.0)), t.style.clone(), None);
        t.op(3, Op::Insert("b".into()));
        assert!(t.presented(3));
        assert!(!t.active());
    }
}
