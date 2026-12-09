/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Records sent as the XOR with a recent one (`KIND_RECORD_XOR`). Both
//! ends keep the same history: every record of the view stream, in order,
//! as the client has it (after undoing the XOR).

use std::collections::VecDeque;

/// Records kept on each side: enough for pages whose documents take turns.
pub const HISTORY: usize = 4;

/// Smaller records are sent as they are.
const MIN_LEN: usize = 4096;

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
        let out = if record.len() >= MIN_LEN {
            self.records.iter().rev().enumerate().find(|(_, r)| r.len() == record.len()).and_then(|(i, r)| {
                let x: Vec<u8> = record.iter().zip(r).map(|(a, b)| a ^ b).collect();
                let zeros = x.iter().filter(|&&b| b == 0).count();
                (zeros * 2 >= x.len()).then_some((i as u8 + 1, x))
            })
        } else {
            None
        };
        self.push(record.to_vec());
        out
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
}
