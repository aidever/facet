/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Rich clipboard: text, HTML and an image, between the local clipboard and
//! the browser's (the "clip" message both ways: `s`, and `html` and `png`
//! (base64) when there).
//!
//! Only what the user copies moves: the local clipboard is read when the
//! window gets focus or before a paste, never in the background.

use std::borrow::Cow;

use base64::Engine;
use sha2::{Digest, Sha256};

const MAX_TEXT: usize = 1 << 20;
const MAX_HTML: usize = 4 << 20;
const MAX_PNG: usize = 16 << 20;

/// What a clipboard holds.
#[derive(Default)]
pub struct Contents {
    pub text: String,
    pub html: Option<String>,
    /// PNG file.
    pub png: Option<Vec<u8>>,
}

/// What was last exchanged, to tell a new copy from one already sent (or
/// just received): text, HTML and a hash of the image's pixels.
#[derive(Clone, PartialEq, Default)]
pub struct Seen {
    text: String,
    html: Option<String>,
    pixels: Option<[u8; 32]>,
}

fn pixels_hash(width: usize, height: usize, rgba: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update((width as u64).to_le_bytes());
    h.update((height as u64).to_le_bytes());
    h.update(rgba);
    h.finalize().into()
}

/// Reads the local clipboard. None if it holds nothing we carry, or what
/// it holds is what `last` says was exchanged already.
pub fn read(cb: &mut arboard::Clipboard, last: &Seen) -> Option<(Contents, Seen)> {
    let text = cb.get_text().unwrap_or_default();
    let html = cb.get().html().ok().filter(|h| !h.is_empty() && h.len() <= MAX_HTML);
    let image = cb.get_image().ok();
    let pixels = image.as_ref().map(|i| pixels_hash(i.width, i.height, &i.bytes));
    let seen = Seen { text, html, pixels };
    if seen == *last || (seen.text.is_empty() && seen.html.is_none() && seen.pixels.is_none()) || seen.text.len() > MAX_TEXT {
        return None;
    }
    // Encoded only now that it is news (big screenshots take a while).
    let png = image.and_then(|i| encode_png(i.width, i.height, &i.bytes)).filter(|p| p.len() <= MAX_PNG);
    Some((Contents { text: seen.text.clone(), html: seen.html.clone(), png }, seen))
}

/// Puts `c` on the local clipboard. An image wins over HTML (one format
/// per write on some systems): copying an image in the browser also gives
/// HTML pointing at it, which is of little use locally.
pub fn write(cb: &mut arboard::Clipboard, c: &Contents) -> Result<Seen, String> {
    let mut seen = Seen { text: c.text.clone(), html: c.html.clone(), pixels: None };
    if let Some((width, height, rgba)) = c.png.as_deref().and_then(decode_png) {
        seen.pixels = Some(pixels_hash(width, height, &rgba));
        cb.set_image(arboard::ImageData { width, height, bytes: Cow::Owned(rgba) }).map_err(|e| e.to_string())?;
        // The image replaced the rest: what a read finds now.
        seen.text = cb.get_text().unwrap_or_default();
        seen.html = cb.get().html().ok().filter(|h| !h.is_empty());
    } else if let Some(html) = &c.html {
        cb.set().html(html.clone(), Some(c.text.clone())).map_err(|e| e.to_string())?;
    } else {
        cb.set_text(c.text.clone()).map_err(|e| e.to_string())?;
    }
    Ok(seen)
}

pub fn to_json(c: &Contents) -> serde_json::Value {
    let mut v = serde_json::json!({"t": "clip", "s": c.text});
    if let Some(h) = &c.html {
        v["html"] = h.clone().into();
    }
    if let Some(p) = &c.png {
        v["png"] = base64::engine::general_purpose::STANDARD.encode(p).into();
    }
    v
}

pub fn from_json(v: &serde_json::Value) -> Contents {
    Contents {
        text: v["s"].as_str().unwrap_or("").to_owned(),
        html: v["html"].as_str().filter(|h| !h.is_empty()).map(str::to_owned),
        png: v["png"].as_str().and_then(|p| base64::engine::general_purpose::STANDARD.decode(p).ok()),
    }
}

impl Contents {
    pub fn describe(&self) -> String {
        let mut s = format!("{} chars", self.text.chars().count());
        if let Some(h) = &self.html {
            s += &format!(", HTML {} chars", h.chars().count());
        }
        if let Some(p) = &self.png {
            s += &format!(", image {} KiB", p.len() >> 10);
        }
        s
    }
}

fn encode_png(width: usize, height: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || rgba.len() != width * height * 4 {
        return None;
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, width as u32, height as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    enc.write_header().ok()?.write_image_data(rgba).ok()?;
    Some(out)
}

/// PNG -> (width, height, RGBA8).
fn decode_png(data: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let mut dec = png::Decoder::new(data);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width as usize, info.height as usize);
    let px = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => px.to_vec(),
        png::ColorType::Rgb => px.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => px.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => px.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None, // expanded above
    };
    (rgba.len() == w * h * 4).then_some((w, h, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_round_trip_and_json() {
        let rgba: Vec<u8> = (0..4 * 3 * 4).map(|i| i as u8).collect();
        let png = encode_png(4, 3, &rgba).unwrap();
        assert_eq!(decode_png(&png).unwrap(), (4, 3, rgba));
        let c = Contents { text: "a".into(), html: Some("<b>a</b>".into()), png: Some(png.clone()) };
        let back = from_json(&to_json(&c));
        assert_eq!((back.text.as_str(), back.html.as_deref(), back.png.as_deref()), ("a", Some("<b>a</b>"), Some(&png[..])));
    }
}
