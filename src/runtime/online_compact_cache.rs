// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use crate::compact_cache::read_bucket;
use crate::{
    CompactLockTimeout, CompactPurge, CompactResize, FixedCompactCache, FixedCompactSet,
    VariableCompactCache, VariableCompactError, VariableCompactSet,
};
use ahash::RandomState;
use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use std::hash::Hash;
use std::num::{NonZeroU8, NonZeroUsize};
use std::time::Duration;

/// A compact cache that can resize through a shared reference.
///
/// A key stays in the same shard across resizes. Resize serializes with other
/// resizes and rebuilds one shard at a time. Reads continue on the original
/// shard until publication, and mutations to that shard wait for the rebuild.
/// A promotion racing the rebuild may be lost. Bucket counts are per shard.
/// Timed operations apply their wait limit separately to each lock.
pub struct OnlineCompactCache<C> {
    shards: Vec<Shard<C>>,
    hash: RandomState,
    resize_lock: Mutex<()>,
}

struct Shard<C> {
    table: RwLock<C>,
    mutations: RwLock<()>,
}

impl<C> Shard<C> {
    fn read(&self) -> RwLockReadGuard<'_, C> {
        self.table.read()
    }

    fn timed_read(&self, timeout: Duration) -> Result<RwLockReadGuard<'_, C>, CompactLockTimeout> {
        read_bucket(&self.table, timeout)
    }

    fn mutate<T>(&self, operation: impl FnOnce(&C) -> T) -> T {
        let _permit = self.mutations.read();
        operation(&self.read())
    }

    fn timed_mutate<T, E>(
        &self,
        timeout: Duration,
        operation: impl FnOnce(&C) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<CompactLockTimeout>,
    {
        let _permit = read_bucket(&self.mutations, timeout)?;
        let table = self.timed_read(timeout)?;
        operation(&table)
    }
}

/// A fixed-size compact cache with per-shard online resize.
pub type OnlineFixedCompactCache<K, V> = OnlineCompactCache<FixedCompactCache<K, V>>;

/// A variable-size compact cache with per-shard online resize.
pub type OnlineVariableCompactCache<K> = OnlineCompactCache<VariableCompactCache<K>>;

impl<C> OnlineCompactCache<C> {
    fn with_shards(count: NonZeroUsize, mut create: impl FnMut() -> C) -> Self {
        Self {
            shards: (0..count.get())
                .map(|_| Shard {
                    table: RwLock::new(create()),
                    mutations: RwLock::new(()),
                })
                .collect(),
            hash: RandomState::new(),
            resize_lock: Mutex::new(()),
        }
    }

    fn shard(&self, key: &impl Hash) -> &Shard<C> {
        let index = (self.hash.hash_one(key) % self.shards.len() as u64) as usize;
        &self.shards[index]
    }

    fn resize_shards(
        &self,
        mut prepare: impl FnMut(&C) -> Option<C>,
        mut populate: impl FnMut(&C, Option<&C>) -> CompactResize,
    ) -> CompactResize {
        let _resize = self.resize_lock.lock();
        let mut total = CompactResize {
            retained: 0,
            evicted: 0,
        };
        for shard in &self.shards {
            let replacement = prepare(&shard.read());
            let pause_mutations = shard.mutations.write();
            let outcome = populate(&shard.read(), replacement.as_ref());
            let old = replacement.map(|table| std::mem::replace(&mut *shard.table.write(), table));
            drop(pause_mutations);
            drop(old);
            total.retained += outcome.retained;
            total.evicted += outcome.evicted;
        }
        total
    }
}

impl<K: Copy + Eq + Hash, V: Copy> OnlineFixedCompactCache<K, V> {
    /// Creates a shared fixed cache with the given number of buckets per shard.
    pub fn new(shards: NonZeroUsize, buckets_per_shard: NonZeroUsize) -> Self {
        Self::with_shards(shards, || FixedCompactCache::new(buckets_per_shard))
    }

    /// Resizes each shard and returns the sum of its migration counts.
    /// Concurrent mutations can change occupancy after an individual shard was counted.
    pub fn resize(&self, buckets_per_shard: NonZeroUsize) -> CompactResize {
        self.resize_shards(
            |shard| shard.prepare_resize(buckets_per_shard),
            FixedCompactCache::populate_resize,
        )
    }

    /// Inserts or replaces a value.
    pub fn set(&self, key: K, value: V) -> FixedCompactSet<K, V> {
        self.shard(&key).mutate(|shard| shard.set(key, value))
    }

    /// Inserts or replaces a value with a wait limit per lock. Zero waits indefinitely.
    pub fn set_with_timeout(
        &self,
        key: K,
        value: V,
        timeout: Duration,
    ) -> Result<FixedCompactSet<K, V>, CompactLockTimeout> {
        self.shard(&key)
            .timed_mutate(timeout, |shard| shard.set_with_timeout(key, value, timeout))
    }

    /// Reads and promotes a value.
    pub fn get(&self, key: &K) -> Option<V> {
        self.shard(key).read().get(key)
    }

    /// Reads and promotes a value with a wait limit per lock. Zero waits indefinitely.
    pub fn get_with_timeout(
        &self,
        key: &K,
        timeout: Duration,
    ) -> Result<Option<V>, CompactLockTimeout> {
        self.shard(key)
            .timed_read(timeout)?
            .get_with_timeout(key, timeout)
    }

    /// Reads a value with a separate limit on the promotion wait.
    pub fn get_with_promotion_timeout(&self, key: &K, timeout: Duration) -> Option<V> {
        self.shard(key)
            .read()
            .get_with_promotion_timeout(key, timeout)
    }

    /// Reads without promotion.
    pub fn peek(&self, key: &K) -> Option<V> {
        self.shard(key).read().peek(key)
    }

    /// Reads without promotion, with a wait limit per lock. Zero waits indefinitely.
    pub fn peek_with_timeout(
        &self,
        key: &K,
        timeout: Duration,
    ) -> Result<Option<V>, CompactLockTimeout> {
        self.shard(key)
            .timed_read(timeout)?
            .peek_with_timeout(key, timeout)
    }

    /// Removes a key and returns its value.
    pub fn remove(&self, key: &K) -> Option<V> {
        self.shard(key).mutate(|shard| shard.remove(key))
    }

    /// Removes a key with a wait limit per lock. Zero waits indefinitely.
    pub fn remove_with_timeout(
        &self,
        key: &K,
        timeout: Duration,
    ) -> Result<Option<V>, CompactLockTimeout> {
        self.shard(key)
            .timed_mutate(timeout, |shard| shard.remove_with_timeout(key, timeout))
    }

    /// Filters entries. The filter must not call back into this cache.
    pub fn purge(&self, mut filter: impl FnMut(&K, &V) -> CompactPurge) -> bool {
        self.shards
            .iter()
            .all(|shard| shard.mutate(|table| table.purge(&mut filter)))
    }
}

impl<K: Copy + Eq + Hash> OnlineVariableCompactCache<K> {
    /// Creates a shared variable cache with a fixed maximum value size.
    pub fn new(
        shards: NonZeroUsize,
        buckets_per_shard: NonZeroUsize,
        max_value_size: NonZeroU8,
    ) -> Self {
        Self::with_shards(shards, || {
            VariableCompactCache::new(buckets_per_shard, max_value_size)
        })
    }

    /// Resizes each shard and returns the sum of its migration counts.
    /// Concurrent mutations can change occupancy after an individual shard was counted.
    pub fn resize(&self, buckets_per_shard: NonZeroUsize) -> CompactResize {
        self.resize_shards(
            |shard| shard.prepare_resize(buckets_per_shard),
            VariableCompactCache::populate_resize,
        )
    }

    /// Inserts or replaces a value.
    pub fn set(&self, key: K, value: &[u8]) -> Result<VariableCompactSet, VariableCompactError> {
        self.shard(&key).mutate(|shard| shard.set(key, value))
    }

    /// Inserts or replaces a value with a wait limit per lock. Zero waits indefinitely.
    pub fn set_with_timeout(
        &self,
        key: K,
        value: &[u8],
        timeout: Duration,
    ) -> Result<VariableCompactSet, VariableCompactError> {
        self.shard(&key)
            .timed_mutate(timeout, |shard| shard.set_with_timeout(key, value, timeout))
    }

    /// Copies and promotes a value.
    pub fn get_into(
        &self,
        key: &K,
        output: &mut [u8],
    ) -> Result<Option<usize>, VariableCompactError> {
        self.shard(key).read().get_into(key, output)
    }

    /// Copies and promotes a value with a wait limit per lock. Zero waits indefinitely.
    pub fn get_into_with_timeout(
        &self,
        key: &K,
        output: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<usize>, VariableCompactError> {
        self.shard(key)
            .timed_read(timeout)?
            .get_into_with_timeout(key, output, timeout)
    }

    /// Copies a value with a separate limit on the promotion wait.
    pub fn get_into_with_promotion_timeout(
        &self,
        key: &K,
        output: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<usize>, VariableCompactError> {
        self.shard(key)
            .read()
            .get_into_with_promotion_timeout(key, output, timeout)
    }

    /// Copies a value without promotion.
    pub fn peek_into(
        &self,
        key: &K,
        output: &mut [u8],
    ) -> Result<Option<usize>, VariableCompactError> {
        self.shard(key).read().peek_into(key, output)
    }

    /// Copies without promotion, with a wait limit per lock. Zero waits indefinitely.
    pub fn peek_into_with_timeout(
        &self,
        key: &K,
        output: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<usize>, VariableCompactError> {
        self.shard(key)
            .timed_read(timeout)?
            .peek_into_with_timeout(key, output, timeout)
    }

    /// Removes a value and optionally copies it out.
    pub fn remove(
        &self,
        key: &K,
        output: Option<&mut [u8]>,
    ) -> Result<Option<usize>, VariableCompactError> {
        self.shard(key).mutate(|shard| shard.remove(key, output))
    }

    /// Removes a value with a wait limit per lock. Zero waits indefinitely.
    pub fn remove_with_timeout(
        &self,
        key: &K,
        output: Option<&mut [u8]>,
        timeout: Duration,
    ) -> Result<Option<usize>, VariableCompactError> {
        self.shard(key).timed_mutate(timeout, |shard| {
            shard.remove_with_timeout(key, output, timeout)
        })
    }

    /// Filters entries. The filter must not call back into this cache.
    pub fn purge(&self, mut filter: impl FnMut(&K, &[u8]) -> CompactPurge) -> bool {
        self.shards
            .iter()
            .all(|shard| shard.mutate(|table| table.purge(&mut filter)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    #[test]
    fn writes_during_resize_preparation_are_copied_into_the_replacement() {
        let cache = OnlineFixedCompactCache::new(NonZeroUsize::MIN, NonZeroUsize::MIN);
        cache.set(7, 41);
        thread::scope(|scope| {
            let (entered, ready) = mpsc::channel();
            let (resume, released) = mpsc::channel();
            let cache = &cache;
            let resize = scope.spawn(move || {
                cache.resize_shards(
                    |shard| {
                        let replacement = shard.prepare_resize(NonZeroUsize::new(2).unwrap());
                        entered.send(()).unwrap();
                        released.recv().unwrap();
                        replacement
                    },
                    FixedCompactCache::populate_resize,
                )
            });
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
            let write = cache.set_with_timeout(7, 42, Duration::from_millis(20));
            resume.send(()).unwrap();
            assert_eq!(write, Ok(FixedCompactSet::Replaced(41)));
            assert_eq!(resize.join().unwrap().retained, 1);
        });
        assert_eq!(cache.peek(&7), Some(42));
    }

    #[test]
    fn rebuild_serves_reads_from_same_shard_and_holds_mutations_until_publication() {
        let cache = OnlineFixedCompactCache::new(NonZeroUsize::MIN, NonZeroUsize::MIN);
        cache.set(7, 41);
        thread::scope(|scope| {
            let (entered, ready) = mpsc::channel();
            let (resume, released) = mpsc::channel();
            let cache = &cache;
            let resize = scope.spawn(move || {
                cache.resize_shards(
                    |shard| shard.prepare_resize(NonZeroUsize::new(2).unwrap()),
                    |shard, replacement| {
                        let result = shard.populate_resize(replacement);
                        entered.send(()).unwrap();
                        released.recv().unwrap();
                        result
                    },
                )
            });
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
            let waiting = Duration::from_millis(20);
            let read = cache.get_with_timeout(&7, waiting);
            let write = cache.set_with_timeout(7, 42, waiting);
            resume.send(()).unwrap();
            assert_eq!(read, Ok(Some(41)));
            assert_eq!(write, Err(CompactLockTimeout));
            assert_eq!(
                resize.join().unwrap(),
                CompactResize {
                    retained: 1,
                    evicted: 0
                }
            );
        });
        assert_eq!(cache.set(7, 42), FixedCompactSet::Replaced(41));
        assert_eq!(cache.peek(&7), Some(42));
    }

    #[test]
    fn timed_variable_read_can_expire_waiting_for_its_shard() {
        let cache = OnlineVariableCompactCache::new(
            NonZeroUsize::MIN,
            NonZeroUsize::MIN,
            NonZeroU8::new(64).unwrap(),
        );
        cache.set(7, &[42]).unwrap();
        let locked = cache.shard(&7).table.write();
        let mut output = [77];
        assert_eq!(
            cache.get_into_with_timeout(&7, &mut output, Duration::from_millis(2)),
            Err(VariableCompactError::Timeout(CompactLockTimeout)),
        );
        assert_eq!(output, [77]);
        drop(locked);
        assert_eq!(cache.get_into(&7, &mut output), Ok(Some(1)));
        assert_eq!(output, [42]);
    }

    #[test]
    fn resize_waits_on_its_current_shard_and_leaves_other_shards_usable() {
        let cache = OnlineFixedCompactCache::new(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN);
        let key = (0..1000)
            .find(|key| std::ptr::eq(cache.shard(key), &cache.shards[1]))
            .unwrap();
        cache.set(key, 42);
        let held = cache.shards[0].read();
        thread::scope(|scope| {
            let cache = &cache;
            let resize = scope.spawn(move || cache.resize(NonZeroUsize::new(2).unwrap()));
            let deadline = Instant::now() + Duration::from_secs(2);
            while cache.resize_lock.try_lock().is_some() {
                if Instant::now() >= deadline {
                    drop(held);
                    panic!("resize did not begin");
                }
                thread::yield_now();
            }
            let (send, receive) = mpsc::channel();
            scope.spawn(move || {
                assert_eq!(cache.set(key, 43), FixedCompactSet::Replaced(42));
                send.send(cache.get(&key)).unwrap();
            });
            let read = receive.recv_timeout(Duration::from_secs(2));
            drop(held);
            assert_eq!(read.unwrap(), Some(43));
            assert_eq!(
                resize.join().unwrap(),
                CompactResize {
                    retained: 1,
                    evicted: 0
                }
            );
        });
        assert_eq!(cache.peek(&key), Some(43));
    }

    #[test]
    fn variable_value_stays_current_during_concurrent_resize_and_writes() {
        let cache = OnlineVariableCompactCache::new(
            NonZeroUsize::new(2).unwrap(),
            NonZeroUsize::MIN,
            NonZeroU8::new(64).unwrap(),
        );
        cache.set(7, &[0]).unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                for size in [4, 1, 3, 1].into_iter().cycle().take(100) {
                    assert_eq!(cache.resize(NonZeroUsize::new(size).unwrap()).evicted, 0);
                }
            });
            scope.spawn(|| {
                for expected in 1..=128u8 {
                    assert!(cache.set(7, &[expected]).unwrap().replaced);
                    let mut bytes = [0];
                    assert_eq!(cache.get_into(&7, &mut bytes), Ok(Some(1)));
                    assert_eq!(bytes, [expected]);
                }
            });
        });
        let mut bytes = [0];
        assert_eq!(cache.remove(&7, Some(&mut bytes)), Ok(Some(1)));
        assert_eq!(bytes, [128]);
    }
}
