// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use ahash::RandomState;
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::time::Duration;

const ENTRIES: usize = 8;

/// A compact-cache bucket could not be locked within the configured wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("compact-cache bucket lock timed out")]
pub struct CompactLockTimeout;

pub(super) fn read_bucket<T>(
    lock: &RwLock<T>,
    timeout: Duration,
) -> Result<RwLockReadGuard<'_, T>, CompactLockTimeout> {
    if timeout.is_zero() {
        Ok(lock.read())
    } else {
        lock.try_read_for(timeout).ok_or(CompactLockTimeout)
    }
}

pub(super) fn write_bucket<T>(
    lock: &RwLock<T>,
    timeout: Duration,
) -> Result<RwLockWriteGuard<'_, T>, CompactLockTimeout> {
    if timeout.is_zero() {
        Ok(lock.write())
    } else {
        lock.try_write_for(timeout).ok_or(CompactLockTimeout)
    }
}

pub(super) fn promotion_bucket<T>(
    lock: &RwLock<T>,
    read_timeout: Duration,
    promotion_timeout: Option<Duration>,
) -> Option<RwLockWriteGuard<'_, T>> {
    match promotion_timeout {
        Some(wait) if wait.is_zero() => lock.try_write(),
        Some(wait) => lock.try_write_for(wait),
        None => write_bucket(lock, read_timeout).ok(),
    }
}

/// Decision made for each entry during a compact-cache purge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactPurge {
    /// Retain this entry and continue.
    Keep,
    /// Remove this entry and continue.
    Remove,
    /// Stop now, retaining this entry and all entries still unvisited.
    Abort,
}

/// Number of entries retained and evicted when rehashing a compact cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactResize {
    pub retained: usize,
    pub evicted: usize,
}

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

    fn remove(&mut self, index: usize) -> (K, V) {
        let entry = self.slots[index].take().expect("occupied slot");
        self.slots[index..].rotate_left(1);
        entry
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

    /// Rehashes into a new number of buckets, with exclusive access to the cache.
    ///
    /// Each old bucket is replayed oldest first. A destination bucket can evict
    /// its tail if entries collide. Recency is tracked within buckets.
    pub fn resize(&mut self, bucket_count: NonZeroUsize) -> CompactResize {
        let (replacement, outcome) = self.build_resized(bucket_count);
        if let Some(replacement) = replacement {
            *self = replacement;
        }
        outcome
    }

    pub(super) fn build_resized(
        &self,
        bucket_count: NonZeroUsize,
    ) -> (Option<Self>, CompactResize) {
        let replacement = self.prepare_resize(bucket_count);
        let outcome = self.populate_resize(replacement.as_ref());
        (replacement, outcome)
    }

    pub(super) fn prepare_resize(&self, bucket_count: NonZeroUsize) -> Option<Self> {
        (bucket_count.get() != self.buckets.len()).then(|| {
            let mut replacement = Self::new(bucket_count);
            replacement.hash = self.hash.clone();
            replacement
        })
    }

    pub(super) fn populate_resize(&self, replacement: Option<&Self>) -> CompactResize {
        let Some(replacement) = replacement else {
            return CompactResize {
                retained: self
                    .buckets
                    .iter()
                    .map(|bucket| bucket.read().slots.iter().flatten().count())
                    .sum(),
                evicted: 0,
            };
        };
        let mut outcome = CompactResize {
            retained: 0,
            evicted: 0,
        };
        for bucket in &self.buckets {
            let slots = bucket.read().slots;
            for (key, value) in slots.into_iter().rev().flatten() {
                if matches!(replacement.set(key, value), FixedCompactSet::Evicted(_, _)) {
                    outcome.evicted += 1;
                } else {
                    outcome.retained += 1;
                }
            }
        }
        outcome
    }

    fn bucket(&self, key: &K) -> &RwLock<Bucket<K, V>> {
        let index = (self.hash.hash_one(key) % self.buckets.len() as u64) as usize;
        &self.buckets[index]
    }

    /// Inserts a new entry as the most recent entry or updates an existing value.
    pub fn set(&self, key: K, value: V) -> FixedCompactSet<K, V> {
        self.set_with_timeout(key, value, Duration::ZERO)
            .expect("blocking bucket write")
    }

    /// Sets a value, waiting at most `timeout` for the lock. Zero waits indefinitely.
    pub fn set_with_timeout(
        &self,
        key: K,
        value: V,
        timeout: Duration,
    ) -> Result<FixedCompactSet<K, V>, CompactLockTimeout> {
        let mut bucket = write_bucket(self.bucket(&key), timeout)?;
        if let Some(index) = bucket.position(&key) {
            let (_, old) = bucket.slots[index]
                .replace((key, value))
                .expect("occupied slot");
            return Ok(FixedCompactSet::Replaced(old));
        }

        bucket.slots.rotate_right(1);
        Ok(match bucket.slots[0].replace((key, value)) {
            Some((evicted_key, evicted_value)) => {
                FixedCompactSet::Evicted(evicted_key, evicted_value)
            }
            None => FixedCompactSet::Inserted,
        })
    }

    /// Reads a key and promotes a hit outside the bucket's first three slots.
    pub fn get(&self, key: &K) -> Option<V> {
        self.get_with_timeout(key, Duration::ZERO)
            .expect("blocking bucket read")
    }

    /// Reads a value with a lock wait limit. Zero waits indefinitely.
    ///
    /// Promotion is best effort and uses the same limit for its separate lock.
    /// If promotion times out, returns the value already read.
    pub fn get_with_timeout(
        &self,
        key: &K,
        timeout: Duration,
    ) -> Result<Option<V>, CompactLockTimeout> {
        self.read_with_promotion(key, timeout, None)
    }

    /// Reads a key and promotes it only if the promotion lock is immediately available.
    ///
    /// The initial read waits for its lock. An older hit remains in its current
    /// position if another reader or writer prevents promotion.
    pub fn get_with_opportunistic_promotion(&self, key: &K) -> Option<V> {
        self.get_with_promotion_timeout(key, Duration::ZERO)
    }

    /// Waits for the read lock, then bounds the separate wait for promotion.
    /// A zero promotion wait tries the write lock once. A read still succeeds
    /// if that lock is unavailable.
    pub fn get_with_promotion_timeout(&self, key: &K, promotion_timeout: Duration) -> Option<V> {
        self.read_with_promotion(key, Duration::ZERO, Some(promotion_timeout))
            .expect("blocking bucket read")
    }

    fn read_with_promotion(
        &self,
        key: &K,
        timeout: Duration,
        promotion_timeout: Option<Duration>,
    ) -> Result<Option<V>, CompactLockTimeout> {
        let lock = self.bucket(key);
        let bucket = read_bucket(lock, timeout)?;
        let Some(index) = bucket.position(key) else {
            return Ok(None);
        };
        let (_, value) = bucket.slots[index].expect("occupied slot");
        if index > ENTRIES / 4 {
            drop(bucket);
            let Some(mut bucket) = promotion_bucket(lock, timeout, promotion_timeout) else {
                return Ok(Some(value));
            };
            if let Some(current) = bucket
                .position(key)
                .filter(|&current| current > ENTRIES / 4)
            {
                bucket.slots[..=current].rotate_right(1);
            }
        }
        Ok(Some(value))
    }

    /// Reads a key without changing the order in its bucket.
    pub fn peek(&self, key: &K) -> Option<V> {
        self.peek_with_timeout(key, Duration::ZERO)
            .expect("blocking bucket read")
    }

    /// Reads without promotion, with an optional lock wait limit. Zero waits indefinitely.
    pub fn peek_with_timeout(
        &self,
        key: &K,
        timeout: Duration,
    ) -> Result<Option<V>, CompactLockTimeout> {
        let bucket = read_bucket(self.bucket(key), timeout)?;
        Ok(bucket
            .position(key)
            .and_then(|index| bucket.slots[index].map(|(_, value)| value)))
    }

    /// Removes a key and returns its last stored value.
    pub fn remove(&self, key: &K) -> Option<V> {
        self.remove_with_timeout(key, Duration::ZERO)
            .expect("blocking bucket write")
    }

    /// Removes a value with a lock wait limit. Zero waits indefinitely.
    pub fn remove_with_timeout(
        &self,
        key: &K,
        timeout: Duration,
    ) -> Result<Option<V>, CompactLockTimeout> {
        let mut bucket = write_bucket(self.bucket(key), timeout)?;
        Ok(bucket.position(key).map(|index| bucket.remove(index).1))
    }

    /// Filters entries from most to least recent within each bucket.
    ///
    /// Returns false if the filter aborts. Earlier removals remain in effect.
    /// The filter runs under the bucket's write lock and must not call back
    /// into this cache. Other threads may access buckets outside the current scan.
    pub fn purge(&self, mut filter: impl FnMut(&K, &V) -> CompactPurge) -> bool {
        for lock in &self.buckets {
            let mut bucket = lock.write();
            let mut index = 0;
            while let Some((key, value)) = bucket.slots.get(index).and_then(Option::as_ref) {
                match filter(key, value) {
                    CompactPurge::Keep => index += 1,
                    CompactPurge::Remove => {
                        bucket.remove(index);
                    }
                    CompactPurge::Abort => return false,
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opportunistic_read_promotes_only_with_an_available_write_lock() {
        for contended in [false, true] {
            let cache = FixedCompactCache::new(NonZeroUsize::MIN);
            for key in 1..=8 {
                cache.set(key, key * 10);
            }
            let reader = contended.then(|| cache.bucket(&1).read());
            assert_eq!(cache.get_with_opportunistic_promotion(&1), Some(10));
            drop(reader);
            let victim = if contended { 1 } else { 2 };
            assert_eq!(
                cache.set(9, 90),
                FixedCompactSet::Evicted(victim, victim * 10)
            );
        }
    }

    #[test]
    fn bounded_promotion_returns_value_when_its_wait_expires() {
        let cache = FixedCompactCache::new(NonZeroUsize::MIN);
        for key in 1..=8 {
            cache.set(key, key * 10);
        }
        let reader = cache.bucket(&1).read();
        assert_eq!(
            cache.get_with_promotion_timeout(&1, Duration::from_millis(2)),
            Some(10)
        );
        drop(reader);
        assert_eq!(cache.set(9, 90), FixedCompactSet::Evicted(1, 10));
        assert_eq!(
            cache.get_with_promotion_timeout(&2, Duration::from_millis(2)),
            Some(20)
        );
        assert_eq!(cache.set(10, 100), FixedCompactSet::Evicted(3, 30));
    }

    #[test]
    fn resize_round_trip_preserves_values_and_reports_shrink_eviction() {
        let mut cache = FixedCompactCache::new(NonZeroUsize::MIN);
        for key in 1..=8 {
            cache.set(key, key * 10);
        }
        let expanded = NonZeroUsize::new(3).unwrap();
        assert_eq!(
            cache.resize(expanded),
            CompactResize {
                retained: 8,
                evicted: 0
            }
        );
        for key in 1..=8 {
            assert_eq!(cache.peek(&key), Some(key * 10));
        }
        let mut inserted = 8;
        for key in 9..100 {
            if matches!(cache.set(key, key * 10), FixedCompactSet::Inserted) {
                inserted += 1;
            }
        }
        assert!(inserted > 8);
        let result = cache.resize(NonZeroUsize::MIN);
        assert_eq!(
            result,
            CompactResize {
                retained: 8,
                evicted: inserted - 8
            }
        );
        assert_eq!(
            cache.resize(NonZeroUsize::MIN),
            CompactResize {
                retained: 8,
                evicted: 0
            }
        );
        for key in 1..100 {
            if let Some(value) = cache.peek(&key) {
                assert_eq!(value, key * 10);
            }
        }
    }

    #[test]
    fn timed_lock_failure_leaves_fixed_values_and_recency_intact() {
        let cache = FixedCompactCache::new(NonZeroUsize::MIN);
        for key in 1..=8 {
            cache.set(key, key * 10);
        }
        let wait = Duration::from_millis(2);
        let writer = cache.bucket(&1).write();
        assert_eq!(cache.get_with_timeout(&1, wait), Err(CompactLockTimeout));
        assert_eq!(cache.peek_with_timeout(&1, wait), Err(CompactLockTimeout));
        assert_eq!(cache.set_with_timeout(1, 99, wait), Err(CompactLockTimeout));
        assert_eq!(cache.remove_with_timeout(&1, wait), Err(CompactLockTimeout));
        drop(writer);
        let reader = cache.bucket(&1).read();
        assert_eq!(cache.get_with_timeout(&1, wait), Ok(Some(10)));
        drop(reader);
        assert_eq!(cache.set(9, 90), FixedCompactSet::Evicted(1, 10));
    }

    #[test]
    fn purge_keeps_prior_removals_and_leaves_abort_and_unvisited_entries() {
        let cache = FixedCompactCache::new(NonZeroUsize::MIN);
        for key in 1..=8 {
            cache.set(key, key * 2);
        }
        let mut visited = Vec::new();
        assert!(!cache.purge(|&key, &value| {
            assert_eq!(value, key * 2);
            visited.push(key);
            match key {
                8 | 7 => CompactPurge::Remove,
                5 => CompactPurge::Abort,
                _ => CompactPurge::Keep,
            }
        }));
        assert_eq!(visited, [8, 7, 6, 5]);
        assert_eq!(cache.peek(&8), None);
        assert_eq!(cache.peek(&7), None);
        assert_eq!(cache.peek(&5), Some(10));
        assert_eq!(cache.peek(&1), Some(2));
        assert!(cache.purge(|_, _| CompactPurge::Remove));
        assert!((1..=8).all(|key| cache.peek(&key).is_none()));
    }

    #[test]
    fn purge_does_not_lock_other_buckets() {
        use std::sync::mpsc;
        use std::time::Duration;

        let cache = FixedCompactCache::new(NonZeroUsize::new(2).unwrap());
        let other = (2..1024)
            .find(|key| !std::ptr::eq(cache.bucket(&1), cache.bucket(key)))
            .expect("a key in the other bucket");
        cache.set(1, 10);
        cache.set(other, 20);
        std::thread::scope(|scope| {
            let (entered, ready) = mpsc::channel();
            let (resume, released) = mpsc::channel();
            let cache = &cache;
            scope.spawn(move || {
                cache.purge(|&key, _| {
                    if key == 1 {
                        entered.send(()).unwrap();
                        released.recv().unwrap();
                        CompactPurge::Abort
                    } else {
                        CompactPurge::Keep
                    }
                });
            });
            ready.recv().unwrap();
            let (result, completed) = mpsc::channel();
            scope.spawn(move || result.send(cache.peek(&other)).unwrap());
            let value = completed.recv_timeout(Duration::from_secs(2));
            resume.send(()).unwrap();
            assert_eq!(value.unwrap(), Some(20));
        });
    }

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
