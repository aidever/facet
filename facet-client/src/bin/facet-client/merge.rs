/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! The view stream from TCP merged with its copies sent as datagrams (see
//! `facet_proto::dup`): every frame is handed on once, in order, from
//! whichever arrives first.

use std::collections::BTreeMap;

use facet_proto::dup::{ends_segment, SegmentBytes};
use facet_proto::KIND_EVENT;

/// A frame position: segment, frame within it.
type Pos = (u32, u32);

#[derive(Default)]
pub struct Merge {
    epoch: u32,
    /// The next frame TCP brings, and the next one to hand on.
    tcp: Pos,
    applied: Pos,
    /// The segment being handed on, and the one before (the dictionary).
    cur: SegmentBytes,
    prev: SegmentBytes,
    /// Copies not usable yet, by (epoch, segment).
    pending: BTreeMap<(u32, u32), Vec<u8>>,
    /// Segments (partly) handed on from a copy.
    pub from_copies: u64,
}

pub type Frames = Vec<(u8, Vec<u8>)>;

fn frame_bytes(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(5 + payload.len());
    f.push(kind);
    f.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    f.extend_from_slice(payload);
    f
}

fn advance(p: Pos, kind: u8) -> Pos {
    if ends_segment(kind) {
        (p.0.wrapping_add(1), 0)
    } else {
        (p.0, p.1 + 1)
    }
}

/// The epoch an event starts, if it is `{"t":"epoch","e":n}`.
fn epoch_event(payload: &[u8]) -> Option<u32> {
    if !payload.windows(7).any(|w| w == b"\"epoch\"") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
    (v["t"] == "epoch").then(|| v["e"].as_u64()).flatten().map(|e| e as u32)
}

impl Merge {
    /// A frame from TCP: the frames to hand on now.
    pub fn tcp(&mut self, kind: u8, payload: Vec<u8>) -> Frames {
        if kind == KIND_EVENT {
            if let Some(e) = epoch_event(&payload) {
                self.epoch = e;
                self.tcp = (0, 0);
                self.applied = (0, 0);
                self.cur.clear();
                self.prev.clear();
                self.pending.retain(|k, _| k.0 == e);
                return self.drain();
            }
        }
        let pos = self.tcp;
        self.tcp = advance(pos, kind);
        if pos != self.applied {
            // A copy brought it already.
            return Vec::new();
        }
        self.cur.push(&frame_bytes(kind, &payload));
        self.applied = advance(pos, kind);
        if ends_segment(kind) {
            self.prev = std::mem::take(&mut self.cur);
        }
        let mut out = vec![(kind, payload)];
        out.extend(self.drain());
        out
    }

    /// A copied segment (compressed): the frames to hand on now.
    pub fn copy(&mut self, epoch: u32, segment: u32, data: Vec<u8>) -> Frames {
        let stale = epoch < self.epoch || (epoch == self.epoch && segment < self.applied.0);
        if !stale {
            self.pending.insert((epoch, segment), data);
        }
        self.drain()
    }

    fn drain(&mut self) -> Frames {
        let mut out = Vec::new();
        let (epoch, seg) = (self.epoch, self.applied.0);
        self.pending.retain(|k, _| k.0 > epoch || (k.0 == epoch && k.1 >= seg));
        while let Some(data) = self.pending.remove(&(self.epoch, self.applied.0)) {
            let dict = self.prev.dict();
            let bytes = if dict.is_empty() {
                zstd::bulk::decompress(&data, 16 << 20).ok()
            } else {
                zstd::bulk::Decompressor::with_dictionary(dict).and_then(|mut d| d.decompress(&data, 16 << 20)).ok()
            };
            let Some(bytes) = bytes else { break };
            let Some(frames) = parse(&bytes) else { break };
            if frames.last().is_none_or(|f| !ends_segment(f.0)) {
                break;
            }
            let skip = self.applied.1 as usize;
            out.extend(frames.into_iter().skip(skip));
            let mut whole = SegmentBytes::default();
            whole.push(&bytes);
            self.prev = whole;
            self.cur.clear();
            self.applied = (self.applied.0.wrapping_add(1), 0);
            self.from_copies += 1;
        }
        out
    }
}

/// A segment's frames.
fn parse(mut b: &[u8]) -> Option<Frames> {
    let mut out = Vec::new();
    while !b.is_empty() {
        if b.len() < 5 {
            return None;
        }
        let n = u32::from_le_bytes(b[1..5].try_into().unwrap()) as usize;
        if b.len() < 5 + n {
            return None;
        }
        out.push((b[0], b[5..5 + n].to_vec()));
        b = &b[5 + n..];
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use facet_proto::KIND_RECORD;

    /// What the server does: segments, compressed with the previous one.
    fn copies(frames: &[(u8, Vec<u8>)]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let (mut cur, mut prev) = (SegmentBytes::default(), SegmentBytes::default());
        for (k, p) in frames {
            cur.push(&frame_bytes(*k, p));
            if ends_segment(*k) {
                let d = prev.dict();
                let c = if d.is_empty() {
                    zstd::bulk::compress(&cur.bytes, 3).unwrap()
                } else {
                    zstd::bulk::Compressor::with_dictionary(3, d).unwrap().compress(&cur.bytes).unwrap()
                };
                out.push(c);
                prev = std::mem::take(&mut cur);
            }
        }
        out
    }

    fn stream() -> Frames {
        let ev = |s: &str| (KIND_EVENT, s.as_bytes().to_vec());
        let rec = |n: u8| (KIND_RECORD, vec![n; 300]);
        vec![ev("a"), rec(1), ev("b"), ev("c"), rec(2), rec(3), ev("d"), rec(4)]
    }

    #[test]
    fn tcp_alone_passes_everything() {
        let mut m = Merge::default();
        let got: Frames = stream().into_iter().flat_map(|(k, p)| m.tcp(k, p)).collect();
        assert_eq!(got, stream());
    }

    #[test]
    fn copies_fill_in_and_tcp_repeats_are_dropped() {
        let s = stream();
        let c = copies(&s);
        let mut m = Merge::default();
        let mut got = Frames::new();
        // TCP brings segment 0 and the first frame of segment 1, then stalls.
        got.extend(m.tcp(s[0].0, s[0].1.clone()));
        got.extend(m.tcp(s[1].0, s[1].1.clone()));
        got.extend(m.tcp(s[2].0, s[2].1.clone()));
        // Copies of segments 3 (early), 1 and 2 arrive.
        got.extend(m.copy(0, 3, c[3].clone()));
        assert_eq!(got.len(), 3);
        got.extend(m.copy(0, 1, c[1].clone()));
        got.extend(m.copy(0, 2, c[2].clone()));
        assert_eq!(got, s);
        // TCP catches up: nothing twice.
        for (k, p) in s[3..].iter().cloned() {
            assert!(m.tcp(k, p).is_empty());
        }
        assert_eq!(m.from_copies, 3);
    }

    #[test]
    fn an_epoch_restarts_the_count() {
        let s = stream();
        let mut m = Merge::default();
        for (k, p) in s.iter().cloned() {
            m.tcp(k, p);
        }
        let c = copies(&s);
        // A copy of the old epoch's numbering is ignored after the switch.
        assert!(m.tcp(KIND_EVENT, br#"{"t":"epoch","e":1}"#.to_vec()).is_empty());
        assert!(m.copy(0, 0, c[0].clone()).is_empty());
        let got = m.copy(1, 0, c[0].clone());
        assert_eq!(got, s[..2].to_vec());
        assert!(m.tcp(s[0].0, s[0].1.clone()).is_empty());
    }
}
