// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use ahash::RandomState;
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::sync::RwLock;

const ENTRIES: usize = 8;

/// Outcome of writing a key into a fixed compact cache.
#[derive(Debug, PartialEq, Eq)]
pub enum FixedCompactSet<K, V> {
    /// Inserted into an available slot.
    Inserted,
    /// Updated a resident value without changing its recency.
    Replaced(V),
    /// Inserted and displaced the least recent entry in the same bucket.
    Evicted(K, V),
}

struct Bucket<K, V> {
    slots: [Option<(K, V)>; ENTRIES],
}

impl<K: Eq, V> Bucket<K, V> {
    fn position(&self, key: &K) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|(stored, _)| stored == key))
    }
}

/// A fixed-capacity, in-process cache for small, copyable keys and values.
///
/// Each key maps to one bucket of eight slots. Insertions evict the least
/// recent entry only in that bucket. Buckets allocate at construction, and
/// cache operations reuse those slots. Use `()` as the value for a key-only cache.
pub struct FixedCompactCache<K, V> {
    buckets: Vec<RwLock<Bucket<K, V>>>,
    hash: RandomState,
}

impl<K: Copy + Eq + Hash, V: Copy> FixedCompactCache<K, V> {
    /// Creates a cache with eight slots per bucket.
    pub fn new(bucket_count: NonZeroUsize) -> Self {
        Self {
            buckets: (0..bucket_count.get())
                .map(|_| {
                    RwLock::new(Bucket {
                        slots: [None; ENTRIES],
                    })
                })
                .collect(),
            hash: RandomState::new(),
        }
    }

    /// Returns the number of slots across all buckets.
    pub fn capacity(&self) -> usize {
        self.buckets.len() * ENTRIES
    }

    fn bucket(&self, key: &K) -> &RwLock<Bucket<K, V>> {
        let index = (self.hash.hash_one(key) % self.buckets.len() as u64) as usize;
        &self.buckets[index]
    }

    /// Inserts a new entry as the most recent entry or updates an existing value.
    pub fn set(&self, key: K, value: V) -> FixedCompactSet<K, V> {
        let mut bucket = self.bucket(&key).write().expect("compact bucket poisoned");
        if let Some(index) = bucket.position(&key) {
            let (_, old) = bucket.slots[index]
                .replace((key, value))
                .expect("occupied slot");
            return FixedCompactSet::Replaced(old);
        }

        bucket.slots.rotate_right(1);
        match bucket.slots[0].replace((key, value)) {
            Some((evicted_key, evicted_value)) => {
                FixedCompactSet::Evicted(evicted_key, evicted_value)
            }
            None => FixedCompactSet::Inserted,
        }
    }

    /// Reads a key and promotes a hit outside the bucket's first three slots.
    pub fn get(&self, key: &K) -> Option<V> {
        let lock = self.bucket(key);
        let bucket = lock.read().expect("compact bucket poisoned");
        let index = bucket.position(key)?;
        let (_, value) = bucket.slots[index].expect("occupied slot");
        if index > ENTRIES / 4 {
            drop(bucket);
            let mut bucket = lock.write().expect("compact bucket poisoned");
            if let Some(current) = bucket
                .position(key)
                .filter(|&current| current > ENTRIES / 4)
            {
                bucket.slots[..=current].rotate_right(1);
            }
        }
        Some(value)
    }

    /// Reads a key without changing the order in its bucket.
    pub fn peek(&self, key: &K) -> Option<V> {
        let bucket = self.bucket(key).read().expect("compact bucket poisoned");
        bucket.slots[bucket.position(key)?].map(|(_, value)| value)
    }

    /// Removes a key and returns its last stored value.
    pub fn remove(&self, key: &K) -> Option<V> {
        let mut bucket = self.bucket(key).write().expect("compact bucket poisoned");
        let index = bucket.position(key)?;
        let (_, value) = bucket.slots[index].take().expect("occupied slot");
        bucket.slots[index..].rotate_left(1);
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cachelib_fixed_bucket_trace() {
        for promote in [false, true] {
            let cache = FixedCompactCache::new(NonZeroUsize::MIN);
            assert_eq!(cache.capacity(), 8);
            for key in 1..=8 {
                assert_eq!(cache.set(key, key * 11), FixedCompactSet::Inserted);
            }
            let first = if promote {
                cache.get(&1)
            } else {
                cache.peek(&1)
            };
            assert_eq!(first, Some(11));
            let victim = if promote { 2 } else { 1 };
            assert_eq!(
                cache.set(9, 9),
                FixedCompactSet::Evicted(victim, victim * 11)
            );
            assert_eq!(cache.peek(&victim), None);
            assert_eq!(cache.set(9, 11), FixedCompactSet::Replaced(9));
            assert_eq!(cache.remove(&9), Some(11));
            assert_eq!(cache.remove(&9), None);
            assert_eq!(cache.set(10, 23), FixedCompactSet::Inserted);
        }
    }

    #[test]
    fn updates_preserve_order_and_recent_hits_skip_promotion() {
        let cache = FixedCompactCache::new(NonZeroUsize::MIN);
        for key in 1..=8 {
            cache.set(key, key);
        }
        assert_eq!(cache.set(1, 10), FixedCompactSet::Replaced(1));
        assert_eq!(cache.get(&6), Some(6));
        for key in 1..=6 {
            let value = if key == 1 { 10 } else { key };
            assert_eq!(
                cache.set(key + 8, key),
                FixedCompactSet::Evicted(key, value)
            );
        }
    }
}
