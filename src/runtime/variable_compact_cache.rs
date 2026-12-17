// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use crate::compact_cache::{promotion_bucket, read_bucket, write_bucket};
use crate::{CompactLockTimeout, CompactPurge, CompactResize};
use ahash::RandomState;
use parking_lot::RwLock;
use std::hash::Hash;
use std::mem::size_of;
use std::num::{NonZeroU8, NonZeroUsize};
use std::time::Duration;

/// A variable-size operation exceeded its buffer or lock wait limit.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum VariableCompactError {
    #[error(transparent)]
    Timeout(#[from] CompactLockTimeout),
    #[error("compact-cache value has {size} bytes, maximum is {max}")]
    ValueTooLarge { size: usize, max: usize },
    #[error("compact-cache output needs {needed} bytes")]
    OutputTooSmall { needed: usize },
}

/// Outcome of inserting or updating a variable-size value.
#[derive(Debug, PartialEq, Eq)]
pub struct VariableCompactSet {
    /// Whether the key was already resident.
    pub replaced: bool,
    /// Number of other entries displaced from the same bucket.
    pub evicted: usize,
}

struct Entry<K> {
    key: K,
    offset: u8,
    size: u8,
}

struct Bucket<K> {
    entries: Vec<Entry<K>>,
    bytes: Vec<u8>,
}

impl<K: Eq> Bucket<K> {
    // Charge the key, length, offset and entry index to the bucket capacity.
    const ENTRY_COST: usize = size_of::<K>() + 4;

    fn position(&self, key: &K) -> Option<usize> {
        self.entries.iter().position(|entry| entry.key == *key)
    }

    fn used(&self) -> usize {
        self.entries.len() * Self::ENTRY_COST + self.bytes.len()
    }

    fn payload(&self, entry: &Entry<K>) -> &[u8] {
        let start = usize::from(entry.offset);
        &self.bytes[start..start + usize::from(entry.size)]
    }

    fn copy_out(
        &self,
        index: usize,
        output: Option<&mut [u8]>,
    ) -> Result<usize, VariableCompactError> {
        let entry = &self.entries[index];
        let size = usize::from(entry.size);
        if let Some(output) = output {
            let destination = output
                .get_mut(..size)
                .ok_or(VariableCompactError::OutputTooSmall { needed: size })?;
            destination.copy_from_slice(self.payload(entry));
        }
        Ok(size)
    }

    fn remove(&mut self, index: usize) {
        let entry = self.entries.remove(index);
        let start = usize::from(entry.offset);
        let size = usize::from(entry.size);
        self.bytes.copy_within(start + size.., start);
        self.bytes.truncate(self.bytes.len() - size);
        for other in &mut self.entries {
            if other.offset > entry.offset {
                other.offset -= entry.size;
            }
        }
    }
}

/// A byte-bounded compact cache for small variable-size values.
///
/// Each key selects one bucket. Space for payload bytes and entry metadata is
/// reserved at construction. Values are copied into and out of this storage.
/// Inserts and replacements make the key most recent and can evict older
/// keys only in the selected bucket.
pub struct VariableCompactCache<K> {
    buckets: Vec<RwLock<Bucket<K>>>,
    hash: RandomState,
    max_value_size: u8,
}

impl<K: Copy + Eq + Hash> VariableCompactCache<K> {
    /// Creates a cache with enough space for one maximum-size value per bucket.
    /// Each bucket can instead hold several smaller entries.
    pub fn new(bucket_count: NonZeroUsize, max_value_size: NonZeroU8) -> Self {
        let max = usize::from(max_value_size.get());
        let entries = 1 + max / Bucket::<K>::ENTRY_COST;
        Self {
            buckets: (0..bucket_count.get())
                .map(|_| {
                    RwLock::new(Bucket {
                        entries: Vec::with_capacity(entries),
                        bytes: Vec::with_capacity(max),
                    })
                })
                .collect(),
            hash: RandomState::new(),
            max_value_size: max_value_size.get(),
        }
    }

    /// Rehashes into a new number of buckets, with exclusive access to the cache.
    ///
    /// Each old bucket is replayed oldest first. A destination bucket can evict
    /// its tail until a migrated value fits. The maximum value size is preserved.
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
            let mut replacement = Self::new(
                bucket_count,
                NonZeroU8::new(self.max_value_size).expect("nonzero maximum value size"),
            );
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
                    .map(|bucket| bucket.read().entries.len())
                    .sum(),
                evicted: 0,
            };
        };
        let mut outcome = CompactResize {
            retained: 0,
            evicted: 0,
        };
        for lock in &self.buckets {
            let bucket = lock.read();
            for entry in bucket.entries.iter().rev() {
                let result = replacement
                    .set(entry.key, bucket.payload(entry))
                    .expect("unchanged value size limit");
                outcome.retained += 1;
                outcome.evicted += result.evicted;
            }
        }
        outcome.retained -= outcome.evicted;
        outcome
    }

    fn bucket(&self, key: &K) -> &RwLock<Bucket<K>> {
        let index = (self.hash.hash_one(key) % self.buckets.len() as u64) as usize;
        &self.buckets[index]
    }

    /// Writes a value and makes the key the most recent entry of its bucket.
    /// An oversized input leaves the cache untouched.
    pub fn set(&self, key: K, value: &[u8]) -> Result<VariableCompactSet, VariableCompactError> {
        self.set_with_timeout(key, value, Duration::ZERO)
    }

    /// Sets a value with a lock wait limit. Zero waits indefinitely.
    pub fn set_with_timeout(
        &self,
        key: K,
        value: &[u8],
        timeout: Duration,
    ) -> Result<VariableCompactSet, VariableCompactError> {
        let max = usize::from(self.max_value_size);
        if value.len() > max {
            return Err(VariableCompactError::ValueTooLarge {
                size: value.len(),
                max,
            });
        }
        let mut bucket = write_bucket(self.bucket(&key), timeout)?;
        let previous = bucket.position(&key);
        if let Some(index) = previous {
            let entry = &bucket.entries[index];
            if usize::from(entry.size) == value.len() {
                let start = usize::from(entry.offset);
                bucket.bytes[start..start + value.len()].copy_from_slice(value);
                bucket.entries[..=index].rotate_right(1);
                return Ok(VariableCompactSet {
                    replaced: true,
                    evicted: 0,
                });
            }
            bucket.remove(index);
        }
        let mut evicted = 0;
        while bucket.used() + value.len() > max {
            let tail = bucket.entries.len() - 1;
            bucket.remove(tail);
            evicted += 1;
        }
        let offset = bucket.bytes.len() as u8;
        bucket.bytes.extend_from_slice(value);
        bucket.entries.insert(
            0,
            Entry {
                key,
                offset,
                size: value.len() as u8,
            },
        );
        Ok(VariableCompactSet {
            replaced: previous.is_some(),
            evicted,
        })
    }

    /// Copies the value and promotes a hit outside the two most recent slots.
    pub fn get_into(
        &self,
        key: &K,
        output: &mut [u8],
    ) -> Result<Option<usize>, VariableCompactError> {
        self.get_into_with_timeout(key, output, Duration::ZERO)
    }

    /// Reads with a lock wait limit. Zero waits indefinitely.
    ///
    /// If the separate promotion lock times out, the already copied value is returned.
    pub fn get_into_with_timeout(
        &self,
        key: &K,
        output: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<usize>, VariableCompactError> {
        self.read_with_promotion(key, output, timeout, None)
    }

    /// Copies a value and promotes it only if the promotion lock is immediately available.
    ///
    /// The initial read waits for its lock. An older hit remains in its current
    /// position if another reader or writer prevents promotion.
    pub fn get_into_with_opportunistic_promotion(
        &self,
        key: &K,
        output: &mut [u8],
    ) -> Result<Option<usize>, VariableCompactError> {
        self.get_into_with_promotion_timeout(key, output, Duration::ZERO)
    }

    /// Waits for the read lock, then bounds the separate wait for promotion.
    /// A zero promotion wait tries the write lock once. A read still succeeds
    /// if that lock is unavailable.
    pub fn get_into_with_promotion_timeout(
        &self,
        key: &K,
        output: &mut [u8],
        promotion_timeout: Duration,
    ) -> Result<Option<usize>, VariableCompactError> {
        self.read_with_promotion(key, output, Duration::ZERO, Some(promotion_timeout))
    }

    fn read_with_promotion(
        &self,
        key: &K,
        output: &mut [u8],
        timeout: Duration,
        promotion_timeout: Option<Duration>,
    ) -> Result<Option<usize>, VariableCompactError> {
        let lock = self.bucket(key);
        let bucket = read_bucket(lock, timeout)?;
        let Some(index) = bucket.position(key) else {
            return Ok(None);
        };
        let size = bucket.copy_out(index, Some(output))?;
        if index > 1 {
            drop(bucket);
            let Some(mut bucket) = promotion_bucket(lock, timeout, promotion_timeout) else {
                return Ok(Some(size));
            };
            if let Some(current) = bucket.position(key).filter(|&current| current > 1) {
                bucket.entries[..=current].rotate_right(1);
            }
        }
        Ok(Some(size))
    }

    /// Copies the value without changing its recency.
    pub fn peek_into(
        &self,
        key: &K,
        output: &mut [u8],
    ) -> Result<Option<usize>, VariableCompactError> {
        self.peek_into_with_timeout(key, output, Duration::ZERO)
    }

    /// Reads without promotion, with a lock wait limit. Zero waits indefinitely.
    pub fn peek_into_with_timeout(
        &self,
        key: &K,
        output: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<usize>, VariableCompactError> {
        let bucket = read_bucket(self.bucket(key), timeout)?;
        bucket
            .position(key)
            .map(|index| bucket.copy_out(index, Some(output)))
            .transpose()
    }

    /// Removes a value and returns its size. A short output leaves it resident.
    pub fn remove(
        &self,
        key: &K,
        output: Option<&mut [u8]>,
    ) -> Result<Option<usize>, VariableCompactError> {
        self.remove_with_timeout(key, output, Duration::ZERO)
    }

    /// Removes a value with a lock wait limit. Zero waits indefinitely.
    pub fn remove_with_timeout(
        &self,
        key: &K,
        output: Option<&mut [u8]>,
        timeout: Duration,
    ) -> Result<Option<usize>, VariableCompactError> {
        let mut bucket = write_bucket(self.bucket(key), timeout)?;
        let Some(index) = bucket.position(key) else {
            return Ok(None);
        };
        let size = bucket.copy_out(index, output)?;
        bucket.remove(index);
        Ok(Some(size))
    }

    /// Filters entries from most to least recent within each bucket.
    ///
    /// Returns false if the filter aborts. Earlier removals remain in effect.
    /// The filter runs under the bucket's write lock and must not call back
    /// into this cache. Other threads may access buckets outside the current scan.
    pub fn purge(&self, mut filter: impl FnMut(&K, &[u8]) -> CompactPurge) -> bool {
        for lock in &self.buckets {
            let mut bucket = lock.write();
            let mut index = 0;
            while let Some(entry) = bucket.entries.get(index) {
                match filter(&entry.key, bucket.payload(entry)) {
                    CompactPurge::Keep => index += 1,
                    CompactPurge::Remove => bucket.remove(index),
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
    fn opportunistic_copy_preserves_data_and_skips_a_contended_promotion() {
        for contended in [false, true] {
            let cache = VariableCompactCache::new(NonZeroUsize::MIN, NonZeroU8::new(64).unwrap());
            for key in 1..=4u32 {
                cache.set(key, &[key as u8; 8]).unwrap();
            }
            let reader = contended.then(|| cache.bucket(&1).read());
            let mut output = [0; 8];
            assert_eq!(
                cache.get_into_with_opportunistic_promotion(&1, &mut output),
                Ok(Some(8))
            );
            assert_eq!(output, [1; 8]);
            drop(reader);
            assert_eq!(cache.set(5, &[5; 8]).unwrap().evicted, 1);
            let victim = if contended { 1 } else { 2 };
            assert_eq!(cache.peek_into(&victim, &mut output), Ok(None));
        }
    }

    #[test]
    fn bounded_variable_promotion_returns_bytes_when_its_wait_expires() {
        let cache = VariableCompactCache::new(NonZeroUsize::MIN, NonZeroU8::new(64).unwrap());
        for key in 1..=4u32 {
            cache.set(key, &[key as u8; 8]).unwrap();
        }
        let reader = cache.bucket(&1).read();
        let mut output = [0; 8];
        assert_eq!(
            cache.get_into_with_promotion_timeout(&1, &mut output, Duration::from_millis(2)),
            Ok(Some(8))
        );
        assert_eq!(output, [1; 8]);
        drop(reader);
        assert_eq!(cache.set(5, &[5; 8]).unwrap().evicted, 1);
        assert_eq!(cache.peek_into(&1, &mut output), Ok(None));
    }

    #[test]
    fn resize_keeps_exact_payloads_and_reports_byte_pressure() {
        let mut cache = VariableCompactCache::new(NonZeroUsize::MIN, NonZeroU8::new(64).unwrap());
        for key in 1..=4u32 {
            cache.set(key, &[key as u8; 8]).unwrap();
        }
        assert_eq!(
            cache.resize(NonZeroUsize::new(3).unwrap()),
            CompactResize {
                retained: 4,
                evicted: 0
            },
        );
        let mut output = [0; 8];
        for key in 1..=4u32 {
            assert_eq!(cache.peek_into(&key, &mut output), Ok(Some(8)));
            assert_eq!(output, [key as u8; 8]);
        }
        let mut residents = 4;
        for key in 5..120u32 {
            residents += 1;
            residents -= cache.set(key, &[key as u8; 8]).unwrap().evicted;
        }
        let result = cache.resize(NonZeroUsize::MIN);
        assert_eq!(
            result,
            CompactResize {
                retained: 4,
                evicted: residents - 4
            }
        );
        assert_eq!(
            cache.resize(NonZeroUsize::MIN),
            CompactResize {
                retained: 4,
                evicted: 0
            }
        );
        assert_eq!(
            cache.set(200, &[0; 65]),
            Err(VariableCompactError::ValueTooLarge { size: 65, max: 64 }),
        );
        for key in 1..120u32 {
            if cache.peek_into(&key, &mut output).unwrap().is_some() {
                assert_eq!(output, [key as u8; 8]);
            }
        }
    }

    #[test]
    fn timed_lock_failure_preserves_variable_payload_and_output() {
        let cache = VariableCompactCache::new(NonZeroUsize::MIN, NonZeroU8::new(64).unwrap());
        for key in 1..=4u32 {
            cache.set(key, &[key as u8; 8]).unwrap();
        }
        let wait = Duration::from_millis(2);
        let writer = cache.bucket(&1).write();
        let mut output = [77; 8];
        let timeout = VariableCompactError::Timeout(CompactLockTimeout);
        assert_eq!(
            cache.get_into_with_timeout(&1, &mut output, wait),
            Err(timeout)
        );
        assert_eq!(
            cache.peek_into_with_timeout(&1, &mut output, wait),
            Err(VariableCompactError::Timeout(CompactLockTimeout))
        );
        assert_eq!(
            cache.remove_with_timeout(&1, Some(&mut output), wait),
            Err(VariableCompactError::Timeout(CompactLockTimeout))
        );
        assert_eq!(
            cache.set_with_timeout(1, &[99; 8], wait),
            Err(VariableCompactError::Timeout(CompactLockTimeout))
        );
        assert_eq!(output, [77; 8]);
        drop(writer);
        let reader = cache.bucket(&1).read();
        assert_eq!(
            cache.get_into_with_timeout(&1, &mut output, wait),
            Ok(Some(8))
        );
        assert_eq!(output, [1; 8]);
        drop(reader);
        assert_eq!(cache.set(5, &[5; 8]).unwrap().evicted, 1);
        assert_eq!(cache.peek_into(&1, &mut output), Ok(None));
    }

    #[test]
    fn purge_preserves_payloads_when_adjacent_removals_move_data() {
        let cache = VariableCompactCache::new(NonZeroUsize::MIN, NonZeroU8::new(64).unwrap());
        for key in 1..=4u32 {
            cache.set(key, &[key as u8; 8]).unwrap();
        }
        let mut visited = Vec::new();
        assert!(!cache.purge(|&key, value| {
            assert_eq!(value, &[key as u8; 8]);
            visited.push(key);
            match key {
                4 | 2 => CompactPurge::Remove,
                1 => CompactPurge::Abort,
                _ => CompactPurge::Keep,
            }
        }));
        assert_eq!(visited, [4, 3, 2, 1]);
        let mut output = [0; 8];
        for key in [1, 3] {
            assert_eq!(cache.peek_into(&key, &mut output), Ok(Some(8)));
            assert_eq!(output, [key as u8; 8]);
        }
        assert_eq!(cache.peek_into(&2, &mut output), Ok(None));
        assert_eq!(cache.peek_into(&4, &mut output), Ok(None));
        assert!(cache.purge(|_, _| CompactPurge::Remove));
        assert_eq!(cache.peek_into(&1, &mut output), Ok(None));
    }

    #[test]
    fn growth_evicts_multiple_old_entries_and_keeps_exact_survivors() {
        let cache = VariableCompactCache::new(NonZeroUsize::MIN, NonZeroU8::new(64).unwrap());
        for key in 1..=4u32 {
            cache.set(key, &[key as u8; 8]).unwrap();
        }
        assert_eq!(
            cache.set(4, &[55; 40]),
            Ok(VariableCompactSet {
                replaced: true,
                evicted: 2
            }),
        );
        let mut output = [0; 64];
        assert_eq!(cache.peek_into(&1, &mut output), Ok(None));
        assert_eq!(cache.peek_into(&2, &mut output), Ok(None));
        assert_eq!(cache.peek_into(&3, &mut output), Ok(Some(8)));
        assert_eq!(&output[..8], &[3; 8]);
        assert_eq!(cache.peek_into(&4, &mut output), Ok(Some(40)));
        assert_eq!(&output[..40], &[55; 40]);
        assert_eq!(cache.set(4, &[18; 7]).unwrap().evicted, 0);
        assert_eq!(cache.remove(&4, Some(&mut output)), Ok(Some(7)));
        assert_eq!(&output[..7], &[18; 7]);
        assert_eq!(cache.peek_into(&3, &mut output), Ok(Some(8)));
        assert_eq!(&output[..8], &[3; 8]);
    }

    #[test]
    fn short_output_and_oversized_input_leave_the_entry_untouched() {
        let cache = VariableCompactCache::new(NonZeroUsize::MIN, NonZeroU8::MAX);
        cache.set(1u32, &[5; 255]).unwrap();
        let mut short = [77; 4];
        assert_eq!(
            cache.set(1, &[1; 256]),
            Err(VariableCompactError::ValueTooLarge {
                size: 256,
                max: 255
            })
        );
        assert_eq!(
            cache.get_into(&1, &mut short),
            Err(VariableCompactError::OutputTooSmall { needed: 255 })
        );
        assert_eq!(
            cache.remove(&1, Some(&mut short)),
            Err(VariableCompactError::OutputTooSmall { needed: 255 })
        );
        assert_eq!(short, [77; 4]);
        let mut output = [0; 255];
        assert_eq!(cache.get_into(&1, &mut output), Ok(Some(255)));
        assert_eq!(output, [5; 255]);
        assert_eq!(cache.remove(&1, None), Ok(Some(255)));
        assert_eq!(cache.set(2, &[]).unwrap().evicted, 0);
        assert_eq!(cache.peek_into(&2, &mut []), Ok(Some(0)));
    }

    #[test]
    fn reads_and_replacements_move_old_values_to_the_front() {
        let cache = VariableCompactCache::new(NonZeroUsize::MIN, NonZeroU8::new(64).unwrap());
        for key in 1..=4u32 {
            cache.set(key, &[key as u8; 8]).unwrap();
        }
        assert_eq!(cache.get_into(&1, &mut [0; 8]), Ok(Some(8)));
        assert!(cache.set(2, &[91; 8]).unwrap().replaced);
        assert_eq!(cache.set(5, &[5; 8]).unwrap().evicted, 1);
        assert_eq!(cache.peek_into(&3, &mut [0; 8]), Ok(None));
        assert_eq!(cache.peek_into(&2, &mut [0; 8]), Ok(Some(8)));
        assert_eq!(cache.peek_into(&1, &mut [0; 8]), Ok(Some(8)));
    }
}
