/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Local echo of typing: characters typed into a text field are drawn at
//! the browser's caret right away, with the page's own font file (the
//! client has the font files the page uses), and removed once the page's
//! picture shows them (a round trip later).
//!
//! The browser reports the focused field's font (`{"t":"caret", ...,
//! "font": {family, size, weight, italic, color, dpr}}`); fields where the
//! text would not look the same (password, text-transform, letter-spacing,
//! right-to-left, vertical) report none, and nothing is predicted there.

use std::sync::{Arc, Mutex};

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use facet::Overlay;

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

/// `text` drawn in `style` with its top-left corner at the caret's top
/// (`x`, `y`), the baseline one ascent below; with a caret after it, as
/// tall as the browser's (`caret_h`) or the font's line.
pub fn render(style: &Style, text: &str, x: f64, y: f64, caret_h: f64) -> Option<Overlay> {
    let data = find(style)?;
    let font = FontRef::try_from_slice(&data).ok()?;
    let upem = font.units_per_em()?;
    let scale = PxScale::from(style.size * font.height_unscaled() / upem);
    let sf = font.as_scaled(scale);
    let (ascent, descent) = (sf.ascent(), sf.descent());
    // At least as tall as the browser's caret, to cover all of it.
    let h = (ascent - descent).max(caret_h as f32).ceil().max(1.0) as usize;
    // On a solid background, a strip left of the text too: the browser's
    // caret is drawn about there, and is covered.
    let caret_w = (style.size / 16.0).round().max(1.0) as usize;
    let pad = if style.background.is_some() { caret_w } else { 0 };
    let mut glyphs = Vec::new();
    let mut pen = pad as f32;
    let mut last = None;
    for c in text.chars() {
        let id = font.glyph_id(c);
        if id.0 == 0 && !c.is_whitespace() {
            return None; // not in this font: the page would fall back to another
        }
        if let Some(prev) = last {
            pen += sf.kern(prev, id);
        }
        glyphs.push(id.with_scale_and_position(scale, ab_glyph::point(pen, ascent)));
        pen += sf.h_advance(id);
        last = Some(id);
    }
    let w = pen.ceil() as usize + caret_w + 1;
    let mut cov = vec![0f32; w * h];
    for g in glyphs {
        let Some(o) = font.outline_glyph(g) else { continue };
        let b = o.px_bounds();
        o.draw(|gx, gy, c| {
            let (px, py) = (b.min.x as i64 + gx as i64, b.min.y as i64 + gy as i64);
            if px >= 0 && py >= 0 && (px as usize) < w && (py as usize) < h {
                let i = py as usize * w + px as usize;
                cov[i] = (cov[i] + c).min(1.0);
            }
        });
    }
    // The caret, where the browser will draw it.
    let cx = pen.round() as usize;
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
    Some(Overlay { x: x.round() as i32 - pad as i32, y: y.round() as i32, w: w as u32, h: h as u32, pixels })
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
}
