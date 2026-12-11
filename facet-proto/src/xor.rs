/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Records sent as the XOR with a recent one (`KIND_RECORD_XOR`). Both
//! ends keep the same history: every record of the view stream, in order,
//! as the client has it (after undoing the XOR).

use std::collections::VecDeque;

/// Records kept on each side: enough for pages whose documents take turns.
pub const HISTORY: usize = 6;

/// Smaller records are sent as they are.
const MIN_LEN: usize = 4096;

/// Result of encoding a record against recent history.
pub enum Encoded {
    /// Same-length XOR (`KIND_RECORD_XOR`): `(back, xor_bytes)`.
    Xor(u8, Vec<u8>),
    /// Variable-length suffix-aligned + prefix-XOR diff (`KIND_RECORD_VDIFF`).
    Vdiff(Vec<u8>),
}

#[derive(Default)]
pub struct History {
    records: VecDeque<Vec<u8>>,
}

impl History {
    /// Forgets everything (the other side's history can no longer be known).
    pub fn clear(&mut self) {
        self.records.clear();
    }

    /// Notes a record as the other side has it.
    pub fn push(&mut self, record: Vec<u8>) {
        if self.records.len() == HISTORY {
            self.records.pop_front();
        }
        self.records.push_back(record);
    }

    /// Sender: `record` as (back, XOR) when that is mostly zeros; the
    /// record is then noted either way.
    pub fn encode(&mut self, record: &[u8]) -> Option<(u8, Vec<u8>)> {
        let out = self.try_xor(record);
        self.push(record.to_vec());
        out
    }

    /// Sender: tries exact-length XOR first; if `allow_vdiff` is true and no
    /// exact-length match pays off, tries suffix-aligned + prefix-XOR diff
    /// against the closest-length recent record.
    pub fn encode_best(&mut self, record: &[u8], allow_vdiff: bool) -> Option<Encoded> {
        let out = if let Some((back, x)) = self.try_xor(record) {
            Some(Encoded::Xor(back, x))
        } else if allow_vdiff {
            self.try_vdiff(record).map(Encoded::Vdiff)
        } else {
            None
        };
        self.push(record.to_vec());
        out
    }

    fn try_xor(&self, record: &[u8]) -> Option<(u8, Vec<u8>)> {
        if record.len() < MIN_LEN {
            return None;
        }
        self.records.iter().rev().enumerate().find(|(_, r)| r.len() == record.len()).and_then(|(i, r)| {
            let x: Vec<u8> = record.iter().zip(r).map(|(a, b)| a ^ b).collect();
            let zeros = x.iter().filter(|&&b| b == 0).count();
            (zeros * 2 >= x.len()).then_some((i as u8 + 1, x))
        })
    }

    /// Variable-length suffix-aligned + prefix-XOR diff:
    /// `[back: u8, suffix_len: u32 LE, xor_prefix_len: u32 LE, xor_prefix..., extra_mid...]`.
    fn try_vdiff(&self, record: &[u8]) -> Option<Vec<u8>> {
        if record.len() < MIN_LEN {
            return None;
        }
        let max_diff = record.len() / 4;
        let (i, base) = self
            .records
            .iter()
            .rev()
            .enumerate()
            .filter(|(_, r)| r.len().abs_diff(record.len()) <= max_diff)
            .min_by_key(|(_, r)| r.len().abs_diff(record.len()))?;
        let rlen = record.len();
        let blen = base.len();
        let max_suf = rlen.min(blen);
        let suffix_len = record[rlen - max_suf..]
            .iter()
            .rev()
            .zip(base[blen - max_suf..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let r_rem = rlen - suffix_len;
        let b_rem = blen - suffix_len;
        let xor_len = r_rem.min(b_rem);
        let mut xor_prefix = Vec::with_capacity(xor_len);
        let mut zeros = 0usize;
        for (&a, &b) in record[..xor_len].iter().zip(base[..xor_len].iter()) {
            let v = a ^ b;
            zeros += (v == 0) as usize;
            xor_prefix.push(v);
        }
        if (zeros + suffix_len) * 2 < rlen {
            return None;
        }
        let extra = &record[xor_len..r_rem];
        let mut out = Vec::with_capacity(9 + xor_prefix.len() + extra.len());
        out.push(i as u8 + 1);
        out.extend_from_slice(&(suffix_len as u32).to_le_bytes());
        out.extend_from_slice(&(xor_len as u32).to_le_bytes());
        out.extend_from_slice(&xor_prefix);
        out.extend_from_slice(extra);
        Some(out)
    }

    /// Receiver: the record a `KIND_RECORD_XOR` payload stands for (also
    /// noted); None if it does not fit the history.
    pub fn decode(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        let (&back, x) = payload.split_first()?;
        let i = self.records.len().checked_sub(back as usize)?;
        let r = self.records.get(i).filter(|r| r.len() == x.len() && back > 0)?;
        let record: Vec<u8> = x.iter().zip(r).map(|(a, b)| a ^ b).collect();
        self.push(record.clone());
        Some(record)
    }

    /// Receiver: the record a `KIND_RECORD_VDIFF` payload stands for (also
    /// noted); None if it does not fit the history.
    pub fn decode_vdiff(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.len() < 9 {
            return None;
        }
        let back = payload[0];
        if back == 0 {
            return None;
        }
        let i = self.records.len().checked_sub(back as usize)?;
        let base = self.records.get(i)?;
        let suffix_len = u32::from_le_bytes(payload[1..5].try_into().unwrap()) as usize;
        let xor_len = u32::from_le_bytes(payload[5..9].try_into().unwrap()) as usize;
        if suffix_len > base.len() || xor_len > base.len() - suffix_len || payload.len() < 9 + xor_len {
            return None;
        }
        let xor_prefix = &payload[9..9 + xor_len];
        let extra = &payload[9 + xor_len..];
        let mut record = Vec::with_capacity(xor_len + extra.len() + suffix_len);
        for (&x, &b) in xor_prefix.iter().zip(base[..xor_len].iter()) {
            record.push(x ^ b);
        }
        record.extend_from_slice(extra);
        record.extend_from_slice(&base[base.len() - suffix_len..]);
        self.push(record.clone());
        Some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| if i % 97 == 0 { seed } else { (i % 251) as u8 }).collect()
    }

    #[test]
    fn round_trip_picks_a_same_sized_record() {
        let (mut tx, mut rx) = (History::default(), History::default());
        let a = rec(10_000, 1);
        let b = rec(12_000, 2);
        let a2 = rec(10_000, 3);
        for r in [&a, &b] {
            assert!(tx.encode(r).is_none());
            rx.push(r.clone());
        }
        let (back, x) = tx.encode(&a2).expect("xor");
        assert_eq!(back, 2);
        let mut payload = vec![back];
        payload.extend_from_slice(&x);
        assert_eq!(rx.decode(&payload).unwrap(), a2);
        // Both noted it.
        let a3 = rec(10_000, 4);
        let (back, x) = tx.encode(&a3).unwrap();
        assert_eq!(back, 1);
        let mut payload = vec![back];
        payload.extend_from_slice(&x);
        assert_eq!(rx.decode(&payload).unwrap(), a3);
    }

    #[test]
    fn unrelated_or_small_records_go_as_they_are() {
        let mut tx = History::default();
        tx.push(vec![0x55; 8000]);
        assert!(tx.encode(&vec![0xaa; 8000]).is_none());
        tx.push(vec![1; 100]);
        assert!(tx.encode(&[1; 100]).is_none());
        let mut rx = History::default();
        assert!(rx.decode(&[1, 2, 3]).is_none());
        assert!(rx.decode(&[0]).is_none());
    }

    #[test]
    fn vdiff_round_trip_handles_insertions_and_deletions() {
        let (mut tx, mut rx) = (History::default(), History::default());
        let base = rec(10_000, 1);
        assert!(tx.encode_best(&base, true).is_none());
        rx.push(base.clone());
        // Insert 24 bytes in the middle and tweak the timestamp header at the front.
        let mut grown = base[..3000].to_vec();
        grown[8] ^= 0x55;
        grown.extend_from_slice(&[0xEE; 24]);
        grown.extend_from_slice(&base[3000..]);
        let Encoded::Vdiff(payload) = tx.encode_best(&grown, true).expect("vdiff grown") else {
            panic!("expected Vdiff");
        };
        assert!(payload.len() < 4000, "suffix should be elided: {}", payload.len());
        assert_eq!(rx.decode_vdiff(&payload).unwrap(), grown);
        // Shrink by 40 bytes in the middle.
        let mut shrunk = grown[..2500].to_vec();
        shrunk.extend_from_slice(&grown[2540..]);
        let Encoded::Vdiff(payload2) = tx.encode_best(&shrunk, true).expect("vdiff shrunk") else {
            panic!("expected Vdiff");
        };
        assert_eq!(rx.decode_vdiff(&payload2).unwrap(), shrunk);
    }
}
