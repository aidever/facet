//! Retired identifiers must never be bound to a new window during this run.
//! Use a fixed-size negative cache (Bloom filter) instead of retaining the
//! complete routing table and all document objects for every closed window.
//! Only unknown IDs are checked. A false positive refuses the new route,
//! never grants access to an old one. The filter is reset with the recorder.
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash};

#[derive(Default)]
pub(super) struct Retired {
    bits: Vec<u64>,
    hash: RandomState,
    count: usize,
}

const WORDS: usize = 1 << 19;
const PROBES: usize = 10;

impl Retired {
    fn locations(&self, key: impl Hash) -> [usize; PROBES] {
        let hash = self.hash.hash_one(key);
        let stride = (hash >> 32) as usize | 1;
        std::array::from_fn(|i| {
            (hash as usize).wrapping_add(i.wrapping_mul(stride)) & (WORDS * 64 - 1)
        })
    }

    pub(super) fn insert(&mut self, key: impl Hash) {
        if self.bits.is_empty() {
            self.bits.resize(WORDS, 0);
        }
        for bit in self.locations(key) {
            let word = &mut self.bits[bit / 64];
            let mask = 1 << (bit % 64);
            if *word & mask == 0 {
                self.count += 1;
                *word |= mask;
            }
        }
    }

    pub(super) fn contains(&self, key: impl Hash) -> bool {
        !self.bits.is_empty()
            && self.locations(key).iter().all(|&i| self.bits[i / 64] & (1 << (i % 64)) != 0)
    }

    pub(super) fn fill_per_mille(&self) -> usize {
        self.count * 1000 / (WORDS * 64)
    }
}

#[test]
fn retired_ids_are_never_forgotten_and_use_fixed_storage() {
    let mut set = Retired::default();
    for i in 0..100_000 {
        set.insert(("doc", i));
    }
    assert_eq!(set.bits.len(), WORDS);
    for i in 0..100_000 {
        assert!(set.contains(("doc", i)));
    }
    assert!(set.fill_per_mille() < 32);
}
