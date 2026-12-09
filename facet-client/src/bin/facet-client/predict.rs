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
//! for plain text fields, the caret's line (`"line": {b, a, w}`); fields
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
        before: l["b"].as_str()?.chars().collect(),
        after: l["a"].as_str()?.chars().collect(),
        limit: l["w"].as_f64()? as f32,
    })
}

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
/// a script, a length limit) ends all guesses. An edit goes once the
/// browser has made it and a picture shows it. What changed is redrawn on
/// the field's background, so deleting, moving the caret and inserting in
/// the middle of a line look as they will.
///
/// Elsewhere (rich text editors), only typed characters are drawn, at the
/// caret, until a picture shows them.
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
    /// Characters guessed, and how long the page took to show them (ms).
    guessed: u32,
    waits: Vec<u32>,
    typed_at: VecDeque<(u64, Instant)>,
}

impl Typing {
    /// Edits are matched against the browser's line (else only typing).
    fn lines(&self) -> bool {
        self.base.is_some() && self.style.as_ref().is_some_and(|s| s.background.is_some())
    }

    /// Whether anything is drawn.
    pub fn active(&self) -> bool {
        !self.ops.is_empty() || !self.preedit.is_empty()
    }

    /// A caret event: where the caret is, the field's style, and (from the
    /// browser's text field reports) its line.
    pub fn caret(&mut self, rect: Option<(f64, f64, f64, f64)>, style: Option<Style>, line: Option<Line>) {
        self.caret = rect;
        self.style = style;
        let (Some((x, y, _, h)), Some(_)) = (rect, &self.style) else {
            self.base = None;
            self.preedit.clear();
            self.clear();
            return;
        };
        let Some(line) = line else { return };
        let mut s = line.before;
        let c = s.len();
        s.extend(line.after);
        let text = Text { s, c };
        self.base = Some(Base { text: text.clone(), x, y, h, limit: line.limit });
        let states = self.states();
        // The most edits the browser may have made (it makes them in order).
        match (self.confirmed..states.len()).rev().find(|&k| states[k] == text) {
            Some(k) if self.anchor.is_some() => self.confirmed = k,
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
        if self.style.is_none() || self.caret.is_none() {
            return self.clear();
        }
        let ok = if self.lines() {
            self.states().last().and_then(|t| t.apply(&op)).is_some()
        } else {
            matches!(op, Op::Insert(_))
        };
        if !ok {
            return self.clear();
        }
        if let Op::Insert(s) = &op {
            for _ in s.chars() {
                self.typed_at.push_back((q, Instant::now()));
            }
        }
        self.ops.push((q, op, Instant::now()));
    }

    /// No guesses: what the browser last showed is what there is.
    pub fn clear(&mut self) {
        self.ops.clear();
        self.confirmed = 0;
        self.anchor = self.base.as_ref().map(|b| b.text.clone());
    }

    /// The input method's text being composed ("" when none).
    pub fn preedit(&mut self, s: String) {
        self.preedit = s;
    }

    /// The picture now shows input up to `shown`: true if guesses went.
    pub fn presented(&mut self, shown: u64) -> bool {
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
        let before = self.ops.len();
        // A guess the page never confirms (it refused the edit) goes too.
        if self.ops.first().is_some_and(|o| o.2.elapsed() > Duration::from_secs(2)) {
            self.clear();
        } else if self.lines() {
            // Made by the browser and in the picture: the new anchor.
            let r = self.ops.iter().take(self.confirmed).take_while(|o| o.0 <= shown).count();
            if r > 0 {
                self.anchor = self.states().get(r).cloned();
                self.ops.drain(..r);
                self.confirmed -= r;
            }
        } else {
            self.ops.retain(|o| o.0 > shown);
        }
        self.ops.len() != before
    }

    /// The guesses drawn, or None (nothing to draw, or it cannot be drawn
    /// as the page would: then the page's own picture is left as is).
    pub fn overlay(&self) -> Option<Overlay> {
        if !self.active() {
            return None;
        }
        let style = self.style.as_ref()?;
        let data = find(style)?;
        let font = FontRef::try_from_slice(&data).ok()?;
        let m = Metrics::new(&font, style)?;
        let pre: Vec<char> = self.preedit.chars().collect();
        if self.lines() {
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
            let mut s: Vec<char> = self.ops.iter().filter_map(|o| if let Op::Insert(t) = &o.1 { Some(t.chars()) } else { None }).flatten().collect();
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
        let style = Style { families: vec![], size: 12.0, weight: 400, italic: false, color: [0; 3], background: Some([255; 3]) };
        t.caret(Some((10.0, 10.0, 1.0, 14.0)), Some(style), Some(line));
    }

    #[test]
    fn browser_catches_up() {
        let mut t = Typing::default();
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
        let mut t = Typing::default();
        event(&mut t, "ab|");
        t.op(1, Op::Insert("c".into()));
        // Autocomplete: no guess matches, all go.
        event(&mut t, "abcdef|");
        assert!(!t.active());
        assert_eq!(t.states(), vec![text("abcdef|")]);
        // Edits that leave the line are not guessed.
        t.op(2, Op::Right);
        assert!(!t.active());
    }

    #[test]
    fn drawn() {
        // Needs a font file; DejaVu where the system has it.
        let Ok(data) = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf") else { return };
        note_font(&Arc::new(data));
        let style = Style { families: vec!["dejavu sans mono".into()], size: 16.0, weight: 400, italic: false, color: [0; 3], background: Some([255; 3]) };
        let mut t = Typing::default();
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
        t.caret(Some((100.0, 20.0, 1.0, 19.0)), Some(style.clone()), Some(Line { before: "abcd".chars().collect(), after: vec![], limit: 3.0 * ch }));
        t.op(2, Op::Insert("e".into()));
        assert!(t.overlay().is_none());
    }

    #[test]
    fn without_lines_only_typing() {
        let mut t = Typing::default();
        let style = Style { families: vec![], size: 12.0, weight: 400, italic: false, color: [0; 3], background: None };
        t.caret(Some((10.0, 10.0, 1.0, 14.0)), Some(style), None);
        t.op(1, Op::Insert("a".into()));
        assert!(t.active());
        t.op(2, Op::Backspace);
        assert!(!t.active());
        t.op(3, Op::Insert("b".into()));
        assert!(t.presented(3));
        assert!(!t.active());
    }
}
