/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! A second copy of the view stream's small pieces, as QUIC datagrams.
//!
//! A lost TCP packet holds up the whole view stream for a round trip or
//! more. So the server also sends some of it on the client's input QUIC
//! connection (see [`crate::input`]; viewers with the cap `"dup"`): a lost
//! packet then costs nothing when the copy gets through.
//!
//! The view stream (its frames after `MAGIC`) is cut into **segments**:
//! every frame up to and including the next record (`KIND_RECORD` or
//! `KIND_RECORD_XOR`). Both ends number them from 0 in an **epoch**; the
//! server starts a new epoch (event `{"t":"epoch","e":n}`, which belongs to
//! no segment) when it sends something whose frames it does not see (a
//! sealed log segment). A copied segment is the exact bytes of its frames,
//! zstd compressed with the bytes of the previous segment (its last
//! [`DICT`] bytes) as dictionary, cut into datagrams of
//! `[epoch: u32 LE, segment: u32 LE, part: u8, parts: u8, data]`.
//!
//! The client applies every frame once: from TCP, or from the copy when the
//! copy completes first (then the rest of that segment and the frames TCP
//! brings again are skipped).

use std::collections::HashMap;

/// The previous segment's bytes used as dictionary: at most this many (its end).
pub const DICT: usize = 64 << 10;

pub const HEADER: usize = 10;

/// Whether a frame (`kind`) ends a segment.
pub fn ends_segment(kind: u8) -> bool {
    kind == crate::KIND_RECORD || kind == crate::KIND_RECORD_XOR || kind == crate::KIND_RECORD_VDIFF
}

/// A segment's bytes as both ends keep them: all of a small one, the last
/// [`DICT`] bytes of a big one (with its full length).
#[derive(Default, Clone)]
pub struct SegmentBytes {
    pub bytes: Vec<u8>,
    pub len: usize,
}

impl SegmentBytes {
    pub fn push(&mut self, data: &[u8]) {
        self.len += data.len();
        if data.len() >= DICT {
            self.bytes.clear();
            self.bytes.extend_from_slice(&data[data.len() - DICT..]);
            return;
        }
        self.bytes.extend_from_slice(data);
        if self.bytes.len() > 4 * DICT {
            self.bytes.drain(..self.bytes.len() - DICT);
        }
    }

    /// Pushes a framed `(kind, payload)` without allocating an intermediate buffer.
    pub fn push_frame(&mut self, kind: u8, payload: &[u8]) {
        let total = 5 + payload.len();
        self.len += total;
        if payload.len() >= DICT {
            // Only the tail of `payload` survives in the dictionary window.
            self.bytes.clear();
            self.bytes.extend_from_slice(&payload[payload.len() - DICT..]);
            return;
        }
        let mut hdr = [0u8; 5];
        hdr[0] = kind;
        hdr[1..5].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        self.bytes.extend_from_slice(&hdr);
        self.bytes.extend_from_slice(payload);
        if self.bytes.len() > 4 * DICT {
            self.bytes.drain(..self.bytes.len() - DICT);
        }
    }

    /// The whole segment is here (it was not cut).
    pub fn whole(&self) -> bool {
        self.bytes.len() == self.len
    }

    /// The dictionary for the next segment.
    pub fn dict(&self) -> &[u8] {
        &self.bytes[self.bytes.len().saturating_sub(DICT)..]
    }

    pub fn clear(&mut self) {
        self.bytes.clear();
        self.len = 0;
    }
}

/// Datagrams for a compressed segment, each at most `max` bytes; none if it
/// would take more than 255.
pub fn fragments(epoch: u32, segment: u32, data: &[u8], max: usize) -> Vec<Vec<u8>> {
    let room = max.saturating_sub(HEADER);
    if room == 0 {
        return Vec::new();
    }
    let parts = data.len().div_ceil(room).max(1);
    if parts > 255 {
        return Vec::new();
    }
    (0..parts)
        .map(|i| {
            let chunk = &data[i * room..((i + 1) * room).min(data.len())];
            let mut d = Vec::with_capacity(HEADER + chunk.len());
            d.extend_from_slice(&epoch.to_le_bytes());
            d.extend_from_slice(&segment.to_le_bytes());
            d.push(i as u8);
            d.push(parts as u8);
            d.extend_from_slice(chunk);
            d
        })
        .collect()
}

/// Data fragments per XOR FEC parity group.
pub const FEC_GROUP: usize = 4;

/// Datagrams for a compressed segment, each at most `max` bytes, plus one XOR
/// parity datagram per group of [`FEC_GROUP`] data fragments (when `parts >= 3`).
/// Parity datagrams use `part = parts + group_idx` and payload `[len_xor: u16 LE, xor_data]`,
/// so older clients without FEC safely ignore them while newer clients recover
/// any single lost fragment per group instantaneously.
pub fn fragments_with_fec(epoch: u32, segment: u32, data: &[u8], max: usize) -> Vec<Vec<u8>> {
    let room = max.saturating_sub(HEADER + 2);
    if room == 0 {
        return Vec::new();
    }
    let parts = data.len().div_ceil(room).max(1);
    let groups = if parts >= 3 { parts.div_ceil(FEC_GROUP) } else { 0 };
    if parts + groups > 255 {
        return fragments(epoch, segment, data, max);
    }
    let mut out = Vec::with_capacity(parts + groups);
    for i in 0..parts {
        let chunk = &data[i * room..((i + 1) * room).min(data.len())];
        let mut d = Vec::with_capacity(HEADER + chunk.len());
        d.extend_from_slice(&epoch.to_le_bytes());
        d.extend_from_slice(&segment.to_le_bytes());
        d.push(i as u8);
        d.push(parts as u8);
        d.extend_from_slice(chunk);
        out.push(d);
    }
    if parts >= 3 {
        for g in 0..groups {
            let start = g * FEC_GROUP;
            let end = (start + FEC_GROUP).min(parts);
            if end - start < 2 {
                continue;
            }
            let mut max_len = 0usize;
            let mut len_xor = 0u16;
            for i in start..end {
                let l = ((i + 1) * room).min(data.len()) - i * room;
                max_len = max_len.max(l);
                len_xor ^= l as u16;
            }
            let mut parity = vec![0u8; max_len];
            for i in start..end {
                let chunk = &data[i * room..((i + 1) * room).min(data.len())];
                for (p, &b) in parity.iter_mut().zip(chunk.iter()) {
                    *p ^= b;
                }
            }
            let mut d = Vec::with_capacity(HEADER + 2 + parity.len());
            d.extend_from_slice(&epoch.to_le_bytes());
            d.extend_from_slice(&segment.to_le_bytes());
            d.push((parts + g) as u8);
            d.push(parts as u8);
            d.extend_from_slice(&len_xor.to_le_bytes());
            d.extend_from_slice(&parity);
            out.push(d);
        }
    }
    out
}

struct SegSlot {
    parts: Vec<Option<Vec<u8>>>,
    /// `(group_idx, len_xor, parity_bytes)`
    parity: Vec<(usize, u16, Vec<u8>)>,
}

impl SegSlot {
    fn new(n: usize) -> Self {
        SegSlot { parts: vec![None; n], parity: Vec::new() }
    }

    fn try_recover(&mut self) {
        let n = self.parts.len();
        for &(g, len_xor, ref parity) in &self.parity {
            let start = g * FEC_GROUP;
            let end = (start + FEC_GROUP).min(n);
            if end - start < 2 {
                continue;
            }
            let mut missing = None;
            let mut missing_count = 0usize;
            for i in start..end {
                if self.parts[i].is_none() {
                    missing = Some(i);
                    missing_count += 1;
                }
            }
            if missing_count == 1 {
                let m = missing.unwrap();
                let mut rec_len = len_xor;
                let mut rec = parity.clone();
                for i in start..end {
                    if let Some(chunk) = &self.parts[i] {
                        rec_len ^= chunk.len() as u16;
                        if rec.len() < chunk.len() {
                            rec.resize(chunk.len(), 0);
                        }
                        for (r, &b) in rec.iter_mut().zip(chunk.iter()) {
                            *r ^= b;
                        }
                    }
                }
                let rec_len = rec_len as usize;
                if rec_len <= rec.len() {
                    rec.truncate(rec_len);
                    self.parts[m] = Some(rec);
                }
            }
        }
    }
}

/// Puts datagrams back together (including XOR FEC recovery): complete
/// segments as (epoch, segment, compressed bytes).
#[derive(Default)]
pub struct Reassembly {
    parts: HashMap<(u32, u32), SegSlot>,
}

impl Reassembly {
    pub fn add(&mut self, d: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
        if d.len() < HEADER {
            return None;
        }
        let epoch = u32::from_le_bytes(d[0..4].try_into().unwrap());
        let segment = u32::from_le_bytes(d[4..8].try_into().unwrap());
        let (i, n) = (d[8] as usize, d[9] as usize);
        if n == 0 {
            return None;
        }
        let is_parity = i >= n;
        if is_parity {
            let g = i - n;
            if g >= n.div_ceil(FEC_GROUP) || d.len() < HEADER + 2 {
                return None;
            }
            let slot = self.parts.entry((epoch, segment)).or_insert_with(|| SegSlot::new(n));
            if slot.parts.len() != n {
                return None;
            }
            let len_xor = u16::from_le_bytes(d[HEADER..HEADER + 2].try_into().unwrap());
            if !slot.parity.iter().any(|(eg, _, _)| *eg == g) {
                slot.parity.push((g, len_xor, d[HEADER + 2..].to_vec()));
            }
            slot.try_recover();
        } else {
            let slot = self.parts.entry((epoch, segment)).or_insert_with(|| SegSlot::new(n));
            if slot.parts.len() != n {
                return None;
            }
            slot.parts[i] = Some(d[HEADER..].to_vec());
            if !slot.parity.is_empty() {
                slot.try_recover();
            }
        }
        let complete = self.parts.get(&(epoch, segment)).is_some_and(|s| s.parts.iter().all(Option::is_some));
        if complete {
            let data = self.parts.remove(&(epoch, segment)).unwrap().parts.into_iter().flatten().flatten().collect();
            return Some((epoch, segment, data));
        }
        // Incomplete ones of older segments will not complete any more.
        if self.parts.len() > 64 {
            let newest = *self.parts.keys().max().unwrap();
            self.parts.retain(|k, _| k.0 == newest.0 && k.1 + 32 > newest.1);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragments_reassemble_in_any_order() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
        let mut f = fragments(3, 9, &data, 1200);
        assert_eq!(f.len(), 5);
        assert!(f.iter().all(|d| d.len() <= 1200));
        f.reverse();
        let mut r = Reassembly::default();
        let mut out = None;
        for d in &f {
            assert!(out.is_none());
            out = r.add(d);
        }
        assert_eq!(out, Some((3, 9, data)));
    }

    #[test]
    fn segment_bytes_keep_the_end() {
        let mut s = SegmentBytes::default();
        s.push(&[1; 100]);
        assert!(s.whole());
        assert_eq!(s.dict(), &[1; 100][..]);
        s.push(&vec![2; 5 * DICT]);
        assert!(!s.whole());
        assert_eq!(s.len, 100 + 5 * DICT);
        assert_eq!(s.dict(), &vec![2; DICT][..]);
    }

    #[test]
    fn push_frame_matches_push() {
        let mut a = SegmentBytes::default();
        let mut b = SegmentBytes::default();
        let small = vec![7u8; 123];
        a.push(&crate::frame(3, &small));
        b.push_frame(3, &small);
        assert_eq!(a.len, b.len);
        assert_eq!(a.dict(), b.dict());

        let big: Vec<u8> = (0..DICT * 2 + 17).map(|i| (i % 251) as u8).collect();
        a.push(&crate::frame(0, &big));
        b.push_frame(0, &big);
        assert_eq!(a.len, b.len);
        assert_eq!(a.dict(), b.dict());
    }

    #[test]
    fn fec_recovers_lost_fragments_including_short_tail() {
        // 7500 bytes at max=1200 -> 7 data fragments (groups [0..4] and [4..7]) + 2 parity packets.
        let data: Vec<u8> = (0..7500u32).map(|i| ((i * 31) ^ (i >> 3)) as u8).collect();
        let pkts = fragments_with_fec(1, 42, &data, 1200);
        assert!(pkts.iter().all(|d| d.len() <= 1200));
        assert_eq!(pkts.len(), 9);
        // Drop fragment 1 (from group 0) and fragment 6 (short trailing fragment from group 1).
        let mut r = Reassembly::default();
        let mut out = None;
        for (idx, d) in pkts.iter().enumerate() {
            if idx == 1 || idx == 6 {
                continue;
            }
            if let Some(res) = r.add(d) {
                out = Some(res);
            }
        }
        assert_eq!(out, Some((1, 42, data)));
    }
}
