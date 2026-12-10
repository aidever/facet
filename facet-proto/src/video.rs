/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Video frames (`KIND_VIDEO`).
//!
//! A decoded `<video>` frame reaches WebRender as one image per plane (Y, U,
//! V or Y, UV), each under its own image key, updated every frame. The
//! recorder replaces their pixels with placeholders; the server encodes the
//! real planes as H.264 (4:2:0, 8 bit) and the client turns the decoded
//! picture back into planes of the original layout and updates the same
//! image keys.
//!
//! Payload layout (little endian):
//! `stream u64, flags u8 (bit 0: IDR), plane count u8, encoded width u16,
//! encoded height u16`, then per plane `key u64, width u32, height u32,
//! sample bytes u8, components u8`, then the H.264 data.

pub const FLAG_KEYFRAME: u8 = 1;
const PLANE_INFO: usize = 18;
const HEADER: usize = 14;

/// One image plane of a video frame as WebRender holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaneInfo {
    /// WebRender image key (`namespace << 32 | key`).
    pub key: u64,
    pub width: u32,
    pub height: u32,
    /// 1 (8 bit) or 2 (16 bit samples holding 10 bit values).
    pub sample_bytes: u8,
    /// 1 (Y, U or V) or 2 (interleaved UV).
    pub components: u8,
}

impl PlaneInfo {
    pub fn row_bytes(&self) -> usize {
        self.width as usize * self.components as usize * self.sample_bytes as usize
    }
    pub fn len(&self) -> usize {
        self.row_bytes() * self.height as usize
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoHeader {
    /// Identifies the stream (the key of its first plane).
    pub stream: u64,
    pub keyframe: bool,
    /// Size of the encoded picture (even; may be smaller than plane 0).
    pub width: u16,
    pub height: u16,
    pub planes: Vec<PlaneInfo>,
}

impl VideoHeader {
    pub fn encode(&self, h264: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(HEADER + PLANE_INFO * self.planes.len() + h264.len());
        v.extend_from_slice(&self.stream.to_le_bytes());
        v.push(if self.keyframe { FLAG_KEYFRAME } else { 0 });
        v.push(self.planes.len() as u8);
        v.extend_from_slice(&self.width.to_le_bytes());
        v.extend_from_slice(&self.height.to_le_bytes());
        for p in &self.planes {
            v.extend_from_slice(&p.key.to_le_bytes());
            v.extend_from_slice(&p.width.to_le_bytes());
            v.extend_from_slice(&p.height.to_le_bytes());
            v.push(p.sample_bytes);
            v.push(p.components);
        }
        v.extend_from_slice(h264);
        v
    }

    pub fn decode(b: &[u8]) -> Option<(VideoHeader, &[u8])> {
        let u64_at = |i: usize| Some(u64::from_le_bytes(b.get(i..i + 8)?.try_into().ok()?));
        let u32_at = |i: usize| Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?));
        let u16_at = |i: usize| Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?));
        let n = *b.get(9)? as usize;
        let mut planes = Vec::with_capacity(n);
        for i in 0..n {
            let o = HEADER + i * PLANE_INFO;
            let p = PlaneInfo {
                key: u64_at(o)?,
                width: u32_at(o + 8)?,
                height: u32_at(o + 12)?,
                sample_bytes: *b.get(o + 16)?,
                components: *b.get(o + 17)?,
            };
            if !matches!(p.sample_bytes, 1 | 2) || !matches!(p.components, 1 | 2) || p.width == 0 || p.height == 0 {
                return None;
            }
            planes.push(p);
        }
        let h = VideoHeader {
            stream: u64_at(0)?,
            keyframe: b[8] & FLAG_KEYFRAME != 0,
            width: u16_at(10)?,
            height: u16_at(12)?,
            planes,
        };
        if !matches!(n, 2 | 3) || h.width == 0 || h.height == 0 {
            return None;
        }
        Some((h, &b[HEADER + n * PLANE_INFO..]))
    }
}

/// Largest picture that is encoded at full size; bigger video is scaled
/// down (the client scales it back up).
pub const MAX_ENCODED_PIXELS: usize = 1920 * 1088;

/// Encoded size for a luma plane of `w` x `h`: even, within the cap.
pub fn encoded_size(w: u32, h: u32) -> (u16, u16) {
    let (mut w, mut h) = (w.max(2) as f64, h.max(2) as f64);
    let area = w * h;
    if area > MAX_ENCODED_PIXELS as f64 {
        let s = (MAX_ENCODED_PIXELS as f64 / area).sqrt();
        w *= s;
        h *= s;
    }
    let even = |v: f64| ((v as u32).clamp(2, 8190) & !1) as u16;
    (even(w), even(h))
}

/// Resamples component `c` of a plane into a `dw` x `dh` 8 bit buffer
/// (nearest neighbour).
fn resample_from(p: &PlaneInfo, data: &[u8], c: usize, dw: usize, dh: usize, out: &mut Vec<u8>) {
    let (sw, sh) = (p.width as usize, p.height as usize);
    let (comps, sb) = (p.components as usize, p.sample_bytes as usize);
    let rb = p.row_bytes();
    if comps == 1 && sb == 1 && sw == dw && sh == dh {
        out.extend_from_slice(&data[..rb * sh]);
        return;
    }
    let xs: Vec<usize> = (0..dw).map(|x| ((x * sw / dw).min(sw - 1) * comps + c) * sb).collect();
    for y in 0..dh {
        let row = &data[(y * sh / dh).min(sh - 1) * rb..][..rb];
        if sb == 2 {
            out.extend(xs.iter().map(|&i| (u16::from_le_bytes([row[i], row[i + 1]]) >> 2).min(255) as u8));
        } else {
            out.extend(xs.iter().map(|&i| row[i]));
        }
    }
}

/// Converts the planes of a frame (tightly packed rows) to I420 of
/// `w` x `h` (both even): Y, then U and V of `w/2` x `h/2`.
/// `None` if the planes are not a known layout or too short.
pub fn planes_to_i420(planes: &[(PlaneInfo, &[u8])], w: usize, h: usize) -> Option<Vec<u8>> {
    if planes.iter().any(|(p, d)| d.len() < p.len() || p.width == 0 || p.height == 0) {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 3 / 2);
    match planes {
        [(y, yd), (uv, uvd)] if y.components == 1 && uv.components == 2 => {
            resample_from(y, yd, 0, w, h, &mut out);
            resample_from(uv, uvd, 0, w / 2, h / 2, &mut out);
            resample_from(uv, uvd, 1, w / 2, h / 2, &mut out);
        }
        [(y, yd), (u, ud), (v, vd)] if y.components == 1 && u.components == 1 && v.components == 1 => {
            resample_from(y, yd, 0, w, h, &mut out);
            resample_from(u, ud, 0, w / 2, h / 2, &mut out);
            resample_from(v, vd, 0, w / 2, h / 2, &mut out);
        }
        _ => return None,
    }
    Some(out)
}

/// A decoded I420 picture (with strides, as a decoder returns it).
pub struct I420<'a> {
    pub width: usize,
    pub height: usize,
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub uv_stride: usize,
}

/// Rebuilds plane `p` (tightly packed, in its own size and sample format)
/// from a decoded picture; `index` is the plane's position in the frame.
pub fn i420_to_plane(pic: &I420, p: &PlaneInfo, index: usize) -> Vec<u8> {
    let (dw, dh) = (p.width as usize, p.height as usize);
    let (cw, ch) = (pic.width / 2, pic.height / 2);

    // Fast paths for the common 1:1 8-bit cases (avoid intermediate row buffer & index tables).
    if p.sample_bytes == 1 {
        if p.components == 1 {
            let (data, stride, sw, sh) = match index {
                0 => (pic.y, pic.y_stride, pic.width, pic.height),
                1 => (pic.u, pic.uv_stride, cw, ch),
                _ => (pic.v, pic.uv_stride, cw, ch),
            };
            if sw == dw && sh == dh && dh > 0 && (dh - 1) * stride + dw <= data.len() {
                if stride == dw {
                    return data[..dw * dh].to_vec();
                }
                let mut out = vec![0u8; dw * dh];
                for y in 0..dh {
                    let s = y * stride;
                    out[y * dw..(y + 1) * dw].copy_from_slice(&data[s..s + dw]);
                }
                return out;
            }
        } else if index > 0 && p.components == 2 && cw == dw && ch == dh && dh > 0 {
            let need = (dh - 1) * pic.uv_stride + dw;
            if need <= pic.u.len() && need <= pic.v.len() {
                let mut out = vec![0u8; dw * 2 * dh];
                for y in 0..dh {
                    let s = y * pic.uv_stride;
                    let u_row = &pic.u[s..s + dw];
                    let v_row = &pic.v[s..s + dw];
                    let dst = &mut out[y * dw * 2..(y + 1) * dw * 2];
                    for ((d, &u), &v) in dst.chunks_exact_mut(2).zip(u_row).zip(v_row) {
                        d[0] = u;
                        d[1] = v;
                    }
                }
                return out;
            }
        }
    }

    // Source planes for this plane's components: (data, stride, w, h).
    let sources: Vec<(&[u8], usize, usize, usize)> = match (index, p.components) {
        (0, _) => vec![(pic.y, pic.y_stride, pic.width, pic.height)],
        (_, 2) => vec![(pic.u, pic.uv_stride, cw, ch), (pic.v, pic.uv_stride, cw, ch)],
        (1, _) => vec![(pic.u, pic.uv_stride, cw, ch)],
        _ => vec![(pic.v, pic.uv_stride, cw, ch)],
    };
    let comps = sources.len();
    let row_bytes = dw * comps * p.sample_bytes as usize;
    let mut out = vec![0u8; row_bytes * dh];
    // Source column per destination column, per component (nearest).
    let xs: Vec<Vec<usize>> = sources.iter().map(|&(_, _, sw, _)| (0..dw).map(|x| (x * sw / dw).min(sw.max(1) - 1)).collect()).collect();
    let mut row8 = vec![0u8; dw * comps];
    for y in 0..dh {
        for (c, &(data, stride, sw, sh)) in sources.iter().enumerate() {
            let sy = (y * sh / dh).min(sh.max(1) - 1);
            let start = (sy * stride).min(data.len());
            let src = &data[start..(start + sw).min(data.len())];
            if comps == 1 && sw == dw && src.len() == dw {
                row8.copy_from_slice(src);
            } else {
                for (x, &sx) in xs[c].iter().enumerate() {
                    row8[x * comps + c] = src.get(sx).copied().unwrap_or(128);
                }
            }
        }
        let dst = &mut out[y * row_bytes..(y + 1) * row_bytes];
        if p.sample_bytes == 2 {
            for (d, &v) in dst.chunks_exact_mut(2).zip(&row8) {
                d.copy_from_slice(&((v as u16) << 2).to_le_bytes());
            }
        } else {
            dst.copy_from_slice(&row8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip() {
        let h = VideoHeader {
            stream: 7 << 32 | 3,
            keyframe: true,
            width: 640,
            height: 360,
            planes: vec![
                PlaneInfo { key: 1, width: 641, height: 361, sample_bytes: 1, components: 1 },
                PlaneInfo { key: 2, width: 321, height: 181, sample_bytes: 1, components: 2 },
            ],
        };
        let b = h.encode(b"h264");
        let (d, rest) = VideoHeader::decode(&b).unwrap();
        assert_eq!(d, h);
        assert_eq!(rest, b"h264");
        assert!(VideoHeader::decode(&b[..20]).is_none());
    }

    #[test]
    fn sizes() {
        assert_eq!(encoded_size(1281, 721), (1280, 720));
        let (w, h) = encoded_size(3840, 2160);
        assert!((w as usize) * (h as usize) <= MAX_ENCODED_PIXELS && w % 2 == 0 && h % 2 == 0 && w > 1800);
    }

    #[test]
    fn nv12_and_p010_round_trip() {
        let (w, h) = (6usize, 4usize);
        let y = PlaneInfo { key: 1, width: w as u32, height: h as u32, sample_bytes: 2, components: 1 };
        let uv = PlaneInfo { key: 2, width: 3, height: 2, sample_bytes: 2, components: 2 };
        let yd: Vec<u8> = (0..w * h).flat_map(|i| ((i as u16 * 10) << 2).to_le_bytes()).collect();
        let uvd: Vec<u8> = (0..6u16).flat_map(|i| [((100 + i) << 2).to_le_bytes(), ((200 + i) << 2).to_le_bytes()]).flatten().collect();
        let i420 = planes_to_i420(&[(y, &yd), (uv, &uvd)], w, h).unwrap();
        assert_eq!(i420.len(), w * h * 3 / 2);
        assert_eq!(&i420[..3], &[0, 10, 20]);
        assert_eq!(i420[w * h], 100);
        assert_eq!(i420[w * h + 6], 200);
        let pic = I420 { width: w, height: h, y: &i420[..w * h], u: &i420[w * h..w * h + 6], v: &i420[w * h + 6..], y_stride: w, uv_stride: 3 };
        assert_eq!(i420_to_plane(&pic, &y, 0), yd);
        assert_eq!(i420_to_plane(&pic, &uv, 1), uvd);
    }

    #[test]
    fn fast_8bit_y_and_nv12_with_stride() {
        // 4x2 Y with stride 6, 2x1 U/V with stride 4
        let y_src = [1, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99];
        let u_src = [10, 20, 88, 88];
        let v_src = [30, 40, 77, 77];
        let pic = I420 { width: 4, height: 2, y: &y_src, u: &u_src, v: &v_src, y_stride: 6, uv_stride: 4 };
        let y_info = PlaneInfo { key: 1, width: 4, height: 2, sample_bytes: 1, components: 1 };
        let uv_info = PlaneInfo { key: 2, width: 2, height: 1, sample_bytes: 1, components: 2 };
        assert_eq!(i420_to_plane(&pic, &y_info, 0), vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(i420_to_plane(&pic, &uv_info, 1), vec![10, 30, 20, 40]);
    }
}
