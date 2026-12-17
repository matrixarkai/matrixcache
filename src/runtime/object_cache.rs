// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use crate::{CacheError, CacheKey, CacheKeyOrder};
use ahash::{AHashMap, RandomState};
use smallvec::SmallVec;
use std::num::{NonZeroU32, NonZeroUsize};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, RwLockWriteGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[path = "object_checkpoint.rs"]
mod checkpoint;

/// A typed object cache could not be configured or admit an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ObjectCacheError {
    #[error("the object key is already resident")]
    AlreadyExists,
    #[error("the object is larger than the cache's resident byte budget")]
    TooLarge,
    #[error("the object expiry is outside the supported clock range")]
    InvalidTtl,
    #[error("each object cache shard needs at least one entry and one byte")]
    TooManyShards,
}

/// Current resident object accounting. Expired entries are removed on access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectCacheStats {
    pub entries: usize,
    pub bytes: usize,
}

/// Occupancy, capacity, and admission pressure of one typed-cache shard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectCacheShardStats {
    pub resident: ObjectCacheStats,
    pub max_entries: usize,
    pub max_bytes: usize,
    /// Resident entries displaced to admit new objects since construction.
    pub admission_evictions: u64,
}

/// Entry-limit adjustments based on caller-supplied available-memory samples.
#[derive(Debug, Clone)]
pub struct ObjectCacheMemoryPolicy {
    free_bytes: RangeInclusive<usize>,
    entries: RangeInclusive<NonZeroUsize>,
    shrink_by: NonZeroUsize,
    grow_by: NonZeroUsize,
}

impl ObjectCacheMemoryPolicy {
    /// Creates a bounded policy. Both ends of the free-memory range are stable.
    /// Returns None if either range is reversed.
    pub fn new(
        free_bytes: RangeInclusive<usize>,
        entries: RangeInclusive<NonZeroUsize>,
        shrink_by: NonZeroUsize,
        grow_by: NonZeroUsize,
    ) -> Option<Self> {
        if free_bytes.is_empty() || entries.is_empty() {
            return None;
        }
        Some(Self {
            free_bytes,
            entries,
            shrink_by,
            grow_by,
        })
    }

    fn target(&self, free_bytes: usize, current: usize) -> Option<NonZeroUsize> {
        let min = self.entries.start().get();
        let max = self.entries.end().get();
        let target = if free_bytes < *self.free_bytes.start() {
            current
                .saturating_sub(self.shrink_by.get())
                .max(min)
                .min(current)
        } else if free_bytes > *self.free_bytes.end() {
            current
                .saturating_add(self.grow_by.get())
                .min(max)
                .max(current)
        } else {
            current
        };
        (target != current).then(|| NonZeroUsize::new(target).expect("nonzero policy bounds"))
    }
}

/// Adjusts typed-cache entry limits using process RSS and average resident charge.
#[derive(Debug, Clone)]
pub struct ObjectCacheRssPolicy {
    rss_bytes: RangeInclusive<usize>,
    max_entries: NonZeroUsize,
    min_budget_percent: u8,
}

impl ObjectCacheRssPolicy {
    /// Configures the RSS range, entry ceiling, and minimum percentage of the byte budget.
    pub fn new(
        rss_bytes: RangeInclusive<usize>,
        max_entries: NonZeroUsize,
        min_budget_percent: u8,
    ) -> Option<Self> {
        if rss_bytes.is_empty() || min_budget_percent > 100 {
            return None;
        }
        Some(Self {
            rss_bytes,
            max_entries,
            min_budget_percent,
        })
    }

    fn target(
        &self,
        rss: usize,
        resident: ObjectCacheStats,
        current: usize,
        byte_budget: usize,
        min_entries: usize,
    ) -> Option<NonZeroUsize> {
        let ceiling = self.max_entries.get();
        if resident.entries == 0
            || (resident.bytes < byte_budget / 2
                && resident.entries < ceiling / 2
                && resident.entries < current)
        {
            return None;
        }
        let average = resident.bytes / resident.entries;
        let size_limit = byte_budget / average;
        let mut target = size_limit;
        if rss > *self.rss_bytes.end() {
            let shrink = ((rss - self.rss_bytes.end()) / average).min(resident.entries - 1);
            target = target.min(resident.entries - shrink);
        } else if rss < *self.rss_bytes.start() {
            let room = (self.rss_bytes.start() - rss) / average;
            target = target.min(resident.entries.saturating_add(room));
        }
        let percent = usize::from(self.min_budget_percent);
        let floor_bytes =
            (byte_budget / 100) * percent + ((byte_budget % 100) * percent).div_ceil(100);
        let floor = floor_bytes.div_ceil(average).min(size_limit);
        let target = target.max(floor).min(ceiling).max(min_entries);
        if (target < current && resident.entries >= target)
            || (target > current && resident.entries == current)
        {
            NonZeroUsize::new(target)
        } else {
            None
        }
    }
}

/// Periodic typed-cache maintenance. Dropping the handle stops the worker.
#[must_use = "keep the worker handle alive to continue memory maintenance"]
#[derive(Debug)]
pub struct ObjectCacheMemoryWorker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ObjectCacheMemoryWorker {
    fn start<C: Send + Sync + 'static>(
        cache: &Arc<C>,
        interval: Duration,
        mut sample: impl FnMut() -> Option<usize> + Send + 'static,
        mut adjust: impl FnMut(&C, usize) + Send + 'static,
    ) -> Result<Self, CacheError> {
        Self::spawn(cache, interval, move |cache, stop| {
            if let Some(bytes) = sample() {
                if !stop.load(Ordering::Acquire) {
                    adjust(cache, bytes);
                }
            }
        })
    }

    fn spawn<C: Send + Sync + 'static>(
        cache: &Arc<C>,
        interval: Duration,
        mut tick: impl FnMut(&C, &AtomicBool) + Send + 'static,
    ) -> Result<Self, CacheError> {
        let interval = interval.max(Duration::from_millis(1));
        let cache = Arc::downgrade(cache);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("matrixcache-object-memory".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    let Some(cache) = cache.upgrade() else { break };
                    tick(&cache, &worker_stop);
                    drop(cache);
                    thread::park_timeout(interval);
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for ObjectCacheMemoryWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

struct Entry<T> {
    object: Arc<T>,
    bytes: usize,
    expires: Option<Instant>,
    order_slot: u32,
    refresh_tick: u32,
}

impl<T> Entry<T> {
    fn expired(&self, now: Instant) -> bool {
        self.expires.is_some_and(|expires| expires <= now)
    }
}

struct State<T> {
    entries: AHashMap<Arc<CacheKey>, Entry<T>>,
    order: CacheKeyOrder,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    admission_evictions: u64,
}

impl<T> State<T> {
    fn remove(&mut self, key: &CacheKey) -> Option<Entry<T>> {
        let entry = self.entries.remove(key)?;
        self.order.remove(key);
        self.bytes -= entry.bytes;
        Some(entry)
    }

    fn evict_oldest(&mut self) -> Arc<T> {
        let key = self
            .order
            .pop_front_shared()
            .expect("nonempty eviction order");
        let entry = self.entries.remove(key.as_ref()).expect("ordered object");
        self.bytes -= entry.bytes;
        entry.object
    }

    fn evictions_to_fit(
        &self,
        max_entries: usize,
        max_bytes: usize,
        eviction_limit: usize,
    ) -> Option<usize> {
        if max_entries == 0 || max_bytes == 0 {
            return None;
        }
        let mut bytes = self.bytes;
        let entries = self.entries.len();
        if entries <= max_entries && bytes <= max_bytes {
            return Some(0);
        }
        for (index, key) in self.order.iter().take(eviction_limit).enumerate() {
            bytes -= self.entries.get(key).expect("ordered object").bytes;
            let removed = index + 1;
            if entries - removed <= max_entries && bytes <= max_bytes {
                return Some(removed);
            }
        }
        None
    }

    fn set_limits(
        &mut self,
        max_entries: NonZeroUsize,
        max_bytes: NonZeroUsize,
        discarded: &mut SmallVec<[Arc<T>; 4]>,
    ) {
        self.max_entries = max_entries.get();
        self.max_bytes = max_bytes.get();
        while self.entries.len() > self.max_entries || self.bytes > self.max_bytes {
            discarded.push(self.evict_oldest());
        }
    }
}

/// An in-process cache returning shared handles to typed objects.
///
/// Each object has a caller-supplied resident byte charge. Least-recently-used
/// entries are removed when either budget would be exceeded. A retained handle
/// remains valid after removal, replacement, expiration, or eviction.
pub struct ObjectCache<T> {
    state: RwLock<State<T>>,
    refresh: Option<RecencyRefresh>,
}

#[derive(Clone, Copy)]
struct RecencyRefresh {
    epoch: Instant,
    seconds: NonZeroU32,
}

impl RecencyRefresh {
    fn tick(self) -> u32 {
        // Zero represents an entry that has never been refreshed.
        self.epoch.elapsed().as_secs().min(u64::from(u32::MAX - 1)) as u32 + 1
    }

    fn due(self, last: u32, tick: u32) -> bool {
        last == 0 || tick.saturating_sub(last) >= self.seconds.get()
    }
}

impl<T> ObjectCache<T> {
    /// Creates a cache bounded by resident entry count and charged bytes.
    pub fn new(max_entries: NonZeroUsize, max_bytes: NonZeroUsize) -> Self {
        Self {
            state: RwLock::new(State {
                entries: AHashMap::new(),
                order: CacheKeyOrder::new(),
                bytes: 0,
                max_entries: max_entries.get(),
                max_bytes: max_bytes.get(),
                admission_evictions: 0,
            }),
            refresh: None,
        }
    }

    /// Configures per-entry recency refresh in whole-second ticks.
    ///
    /// The first live read refreshes a new entry. Reads still enforce expiry.
    /// By default every live read refreshes recency.
    pub fn with_refresh_interval(mut self, seconds: NonZeroU32) -> Self {
        self.configure_refresh(seconds);
        self
    }

    fn configure_refresh(&mut self, seconds: NonZeroU32) {
        self.refresh = Some(RecencyRefresh {
            epoch: Instant::now(),
            seconds,
        });
        for entry in self
            .state
            .get_mut()
            .expect("object cache poisoned")
            .entries
            .values_mut()
        {
            entry.refresh_tick = 0;
        }
    }

    /// Looks up a live object and refreshes its position when due.
    pub fn get(&self, key: &CacheKey) -> Option<Arc<T>> {
        if let Some(refresh) = self.refresh {
            let state = self.state.read().expect("object cache poisoned");
            let entry = state.entries.get(key)?;
            if !refresh.due(entry.refresh_tick, refresh.tick())
                && !entry
                    .expires
                    .is_some_and(|expires| expires <= Instant::now())
            {
                return Some(Arc::clone(&entry.object));
            }
        }

        let mut state = self.state.write().expect("object cache poisoned");
        let entry = state.entries.get_mut(key)?;
        if entry
            .expires
            .is_some_and(|expires| expires <= Instant::now())
        {
            let expired = state.remove(key);
            drop(state);
            drop(expired);
            return None;
        }
        let object = Arc::clone(&entry.object);
        let order_slot = entry.order_slot;
        if let Some(refresh) = self.refresh {
            let tick = refresh.tick();
            if !refresh.due(entry.refresh_tick, tick) {
                return Some(object);
            }
            entry.refresh_tick = tick;
        }
        state.order.move_known_to_back(order_slot);
        Some(object)
    }

    /// Acquires a handle to the resident object without changing its recency.
    ///
    /// This can return an expired object whose expiry has not yet been
    /// observed. Use [`Self::get`] when expiry should be enforced.
    pub fn inspect(&self, key: &CacheKey) -> Option<Arc<T>> {
        let state = self.state.read().expect("object cache poisoned");
        state
            .entries
            .get(key)
            .map(|entry| Arc::clone(&entry.object))
    }

    /// Inserts if the key has no live value. A rejected insert returns the input handle.
    /// An absent TTL disables expiry. A zero TTL expires the object immediately.
    pub fn insert(
        &self,
        key: CacheKey,
        object: Arc<T>,
        bytes: NonZeroUsize,
        ttl: Option<Duration>,
    ) -> Result<(), (ObjectCacheError, Arc<T>)> {
        self.store(key, object, bytes.get(), ttl, false).map(|_| ())
    }

    /// Inserts or replaces an object and returns the prior live handle.
    /// A rejected insert returns the input handle. TTL follows [`Self::insert`].
    pub fn insert_or_replace(
        &self,
        key: CacheKey,
        object: Arc<T>,
        bytes: NonZeroUsize,
        ttl: Option<Duration>,
    ) -> Result<Option<Arc<T>>, (ObjectCacheError, Arc<T>)> {
        self.store(key, object, bytes.get(), ttl, true)
    }

    fn store(
        &self,
        key: CacheKey,
        object: Arc<T>,
        bytes: usize,
        ttl: Option<Duration>,
        replace: bool,
    ) -> Result<Option<Arc<T>>, (ObjectCacheError, Arc<T>)> {
        let mut discarded: SmallVec<[Arc<T>; 4]> = SmallVec::new();
        let mut state = self.state.write().expect("object cache poisoned");
        if bytes > state.max_bytes {
            return Err((ObjectCacheError::TooLarge, object));
        }
        let now = Instant::now();
        let expires = match ttl {
            Some(ttl) => match now.checked_add(ttl) {
                Some(expires) => Some(expires),
                None => return Err((ObjectCacheError::InvalidTtl, object)),
            },
            None => None,
        };
        let alive = state
            .entries
            .get(&key)
            .is_some_and(|entry| !entry.expired(now));
        if alive && !replace {
            return Err((ObjectCacheError::AlreadyExists, object));
        }
        let shared_key = state
            .entries
            .get_key_value(&key)
            .map(|(key, _)| Arc::clone(key));
        let old = state.remove(&key).and_then(|entry| {
            if alive {
                Some(entry.object)
            } else {
                discarded.push(entry.object);
                None
            }
        });
        while state.entries.len() >= state.max_entries || state.bytes > state.max_bytes - bytes {
            discarded.push(state.evict_oldest());
            state.admission_evictions = state.admission_evictions.saturating_add(1);
        }
        let key = shared_key.unwrap_or_else(|| Arc::new(key));
        let order_slot = state.order.track_shared(Arc::clone(&key));
        state.entries.insert(
            key,
            Entry {
                object,
                bytes,
                expires,
                order_slot,
                refresh_tick: 0,
            },
        );
        state.bytes += bytes;
        drop(state);
        drop(discarded);
        Ok(old)
    }

    /// Changes both resident limits and evicts the oldest entries until they are met.
    ///
    /// Existing shared handles remain valid. Returns the number of entries evicted.
    pub fn set_limits(&self, max_entries: NonZeroUsize, max_bytes: NonZeroUsize) -> usize {
        let mut discarded: SmallVec<[Arc<T>; 4]> = SmallVec::new();
        let mut state = self.state.write().expect("object cache poisoned");
        state.set_limits(max_entries, max_bytes, &mut discarded);
        drop(state);
        discarded.len()
    }

    /// Adjusts the entry limit by one step based on available memory in bytes.
    ///
    /// The charged-byte limit is preserved. Returns the new entry limit if it changed.
    pub fn adjust_for_free_memory(
        &self,
        free_bytes: usize,
        policy: &ObjectCacheMemoryPolicy,
    ) -> Option<NonZeroUsize> {
        if policy.free_bytes.contains(&free_bytes) {
            return None;
        }
        let mut discarded = SmallVec::new();
        let mut state = self.state.write().expect("object cache poisoned");
        let target = policy.target(free_bytes, state.max_entries)?;
        let max_bytes = NonZeroUsize::new(state.max_bytes).expect("nonzero resident byte limit");
        state.set_limits(target, max_bytes, &mut discarded);
        drop(state);
        Some(target)
    }

    /// Applies an RSS sample using average resident charge and the current byte budget.
    /// Returns the new entry limit if it changed.
    pub fn adjust_for_rss(
        &self,
        rss_bytes: usize,
        policy: &ObjectCacheRssPolicy,
    ) -> Option<NonZeroUsize> {
        let mut discarded = SmallVec::new();
        let mut state = self.state.write().expect("object cache poisoned");
        let resident = ObjectCacheStats {
            entries: state.entries.len(),
            bytes: state.bytes,
        };
        let target = policy.target(rss_bytes, resident, state.max_entries, state.max_bytes, 1)?;
        let bytes = NonZeroUsize::new(state.max_bytes).expect("nonzero resident byte limit");
        state.set_limits(target, bytes, &mut discarded);
        drop(state);
        Some(target)
    }

    /// Samples available memory immediately and periodically while the worker lives.
    ///
    /// The sampler runs outside cache locks. Returning None skips that adjustment.
    /// A dropped cache is detected on the next sample interval.
    pub fn start_memory_worker(
        self: &Arc<Self>,
        policy: ObjectCacheMemoryPolicy,
        interval: Duration,
        sample: impl FnMut() -> Option<usize> + Send + 'static,
    ) -> Result<ObjectCacheMemoryWorker, CacheError>
    where
        T: Send + Sync + 'static,
    {
        ObjectCacheMemoryWorker::start(self, interval, sample, move |cache, bytes| {
            cache.adjust_for_free_memory(bytes, &policy);
        })
    }

    /// Samples process RSS immediately and periodically while the worker lives.
    /// Returning None skips that adjustment. Sampling runs outside cache locks.
    pub fn start_rss_worker(
        self: &Arc<Self>,
        policy: ObjectCacheRssPolicy,
        interval: Duration,
        sample: impl FnMut() -> Option<usize> + Send + 'static,
    ) -> Result<ObjectCacheMemoryWorker, CacheError>
    where
        T: Send + Sync + 'static,
    {
        ObjectCacheMemoryWorker::start(self, interval, sample, move |cache, bytes| {
            cache.adjust_for_rss(bytes, &policy);
        })
    }

    /// Removes an object and returns its handle if it was live.
    pub fn remove(&self, key: &CacheKey) -> Option<Arc<T>> {
        let entry = self
            .state
            .write()
            .expect("object cache poisoned")
            .remove(key)?;
        (!entry.expired(Instant::now())).then_some(entry.object)
    }

    /// Returns resident accounting, including entries whose expiry has not been observed.
    pub fn stats(&self) -> ObjectCacheStats {
        let state = self.state.read().expect("object cache poisoned");
        ObjectCacheStats {
            entries: state.entries.len(),
            bytes: state.bytes,
        }
    }
}

// Independently contended shards should not share the state lock's cache line.
#[repr(align(64))]
struct ObjectShard<T>(ObjectCache<T>);

/// A typed object cache with independent shard locks and eviction orders.
///
/// Entry and byte budgets are divided across shards. A busy shard can evict an
/// object while other shards still have space. An object must fit its own shard.
pub struct ShardedObjectCache<T> {
    shards: Vec<ObjectShard<T>>,
    hash: RandomState,
    seeds: [u64; 4],
}

fn shard_budget(budget: NonZeroUsize, count: usize, index: usize) -> NonZeroUsize {
    let share = budget.get() / count + usize::from(index < budget.get() % count);
    NonZeroUsize::new(share).expect("nonzero shard budget")
}

fn object_shard_hash([a, b, c, d]: [u64; 4]) -> RandomState {
    RandomState::with_seeds(a, b, c, d)
}

fn shard_index(hash: &RandomState, count: usize, key: &CacheKey) -> usize {
    (hash.hash_one(key) % count as u64) as usize
}

impl<T> ShardedObjectCache<T> {
    /// Creates a cache with the specified total entry and byte budgets.
    /// Each shard receives at least one entry and one byte.
    pub fn new(
        shards: NonZeroUsize,
        max_entries: NonZeroUsize,
        max_bytes: NonZeroUsize,
    ) -> Result<Self, ObjectCacheError> {
        let count = shards.get();
        if count > max_entries.get() || count > max_bytes.get() {
            return Err(ObjectCacheError::TooManyShards);
        }
        let entropy = RandomState::new();
        let seeds = std::array::from_fn(|index| entropy.hash_one(index));
        Ok(Self {
            shards: (0..count)
                .map(|index| {
                    ObjectShard(ObjectCache::new(
                        shard_budget(max_entries, count, index),
                        shard_budget(max_bytes, count, index),
                    ))
                })
                .collect(),
            hash: object_shard_hash(seeds),
            seeds,
        })
    }

    /// Configures the same recency refresh interval independently on each shard.
    pub fn with_refresh_interval(mut self, seconds: NonZeroU32) -> Self {
        for shard in &mut self.shards {
            shard.0.configure_refresh(seconds);
        }
        self
    }

    /// Returns the shard index for a key in this cache.
    pub fn shard_index_for_key(&self, key: &CacheKey) -> usize {
        shard_index(&self.hash, self.shards.len(), key)
    }

    /// Returns a snapshot for one shard, including expired entries still resident.
    /// Admission evictions exclude explicit removal, resizing, and the old value of a replacement.
    pub fn shard_stats(&self, index: usize) -> Option<ObjectCacheShardStats> {
        let state = self
            .shards
            .get(index)?
            .0
            .state
            .read()
            .expect("object cache poisoned");
        Some(ObjectCacheShardStats {
            resident: ObjectCacheStats {
                entries: state.entries.len(),
                bytes: state.bytes,
            },
            max_entries: state.max_entries,
            max_bytes: state.max_bytes,
            admission_evictions: state.admission_evictions,
        })
    }

    fn shard(&self, key: &CacheKey) -> &ObjectCache<T> {
        &self.shards[self.shard_index_for_key(key)].0
    }

    /// Looks up a live object and updates its shard's eviction order.
    pub fn get(&self, key: &CacheKey) -> Option<Arc<T>> {
        self.shard(key).get(key)
    }

    /// Reads the resident object without updating recency or processing expiry.
    pub fn inspect(&self, key: &CacheKey) -> Option<Arc<T>> {
        self.shard(key).inspect(key)
    }

    /// Inserts if the key has no live value. A rejected insert returns the input handle.
    pub fn insert(
        &self,
        key: CacheKey,
        object: Arc<T>,
        bytes: NonZeroUsize,
        ttl: Option<Duration>,
    ) -> Result<(), (ObjectCacheError, Arc<T>)> {
        self.shard(&key).insert(key, object, bytes, ttl)
    }

    /// Inserts or replaces an object and returns the prior live handle.
    pub fn insert_or_replace(
        &self,
        key: CacheKey,
        object: Arc<T>,
        bytes: NonZeroUsize,
        ttl: Option<Duration>,
    ) -> Result<Option<Arc<T>>, (ObjectCacheError, Arc<T>)> {
        self.shard(&key).insert_or_replace(key, object, bytes, ttl)
    }

    /// Removes an object and returns its handle if it was live.
    pub fn remove(&self, key: &CacheKey) -> Option<Arc<T>> {
        self.shard(key).remove(key)
    }

    /// Transfers entry and byte capacity between distinct shards without changing totals.
    ///
    /// Either amount can be zero. The donor must retain at least one entry and
    /// one byte of capacity. Returns the number of entries evicted from the
    /// donor. A later total-limit adjustment divides the resulting budget evenly.
    pub fn transfer_shard_capacity(
        &self,
        donor: usize,
        recipient: usize,
        entries: usize,
        bytes: usize,
    ) -> Result<usize, CacheError> {
        if donor == recipient {
            return Err(CacheError::InvalidConfig(
                "capacity transfer needs distinct shards".into(),
            ));
        }
        let (lower, higher) = self
            .shards
            .get(donor.min(recipient))
            .zip(self.shards.get(donor.max(recipient)))
            .ok_or_else(|| {
                CacheError::InvalidConfig("capacity transfer shard out of range".into())
            })?;
        let mut discarded = SmallVec::new();
        let mut lower = lower.0.state.write().expect("object cache poisoned");
        let mut higher = higher.0.state.write().expect("object cache poisoned");
        let (donor_state, recipient_state) = if donor < recipient {
            (&mut *lower, &mut *higher)
        } else {
            (&mut *higher, &mut *lower)
        };
        let donor_entries = donor_state
            .max_entries
            .checked_sub(entries)
            .and_then(NonZeroUsize::new)
            .ok_or(CacheError::CapacityExceeded)?;
        let donor_bytes = donor_state
            .max_bytes
            .checked_sub(bytes)
            .and_then(NonZeroUsize::new)
            .ok_or(CacheError::CapacityExceeded)?;
        // The old totals fit in usize, and the donor still has a positive share.
        recipient_state.max_entries += entries;
        recipient_state.max_bytes += bytes;
        donor_state.set_limits(donor_entries, donor_bytes, &mut discarded);
        drop(higher);
        drop(lower);
        Ok(discarded.len())
    }

    /// Moves one quantum of spare capacity toward the shard with the most admission evictions.
    ///
    /// Supply eviction deltas since the previous sample in shard-index order.
    /// A donor must have zero evictions in that window and enough unused
    /// capacity in both dimensions. Returns the donor and recipient indices.
    pub fn rebalance_shard_capacity(
        &self,
        admission_evictions: &[u64],
        entries: NonZeroUsize,
        bytes: NonZeroUsize,
    ) -> Result<Option<(usize, usize)>, CacheError> {
        self.rebalance_shard_capacity_inner(admission_evictions, entries, bytes, 0, 1, 1)
    }

    fn rebalance_shard_capacity_inner(
        &self,
        admission_evictions: &[u64],
        entries: NonZeroUsize,
        bytes: NonZeroUsize,
        donor_eviction_limit: usize,
        min_donor_entries: usize,
        min_donor_bytes: usize,
    ) -> Result<Option<(usize, usize)>, CacheError> {
        if admission_evictions.len() != self.shards.len() {
            return Err(CacheError::InvalidConfig(
                "expected one admission delta per shard".into(),
            ));
        }
        let recipient = admission_evictions
            .iter()
            .enumerate()
            .filter(|(_, count)| **count > 0)
            .max_by_key(|(_, count)| *count)
            .map(|(index, _)| index);
        let Some(recipient) = recipient else {
            return Ok(None);
        };
        let entries = entries.get();
        let bytes = bytes.get();
        let mut discarded = SmallVec::new();
        let mut states = self.lock_shards();
        let donor = states
            .iter()
            .enumerate()
            .filter(|(index, _)| admission_evictions[*index] == 0)
            .filter_map(|(index, state)| {
                let spare_entries = state
                    .max_entries
                    .saturating_sub(state.entries.len().max(min_donor_entries));
                let spare_bytes = state
                    .max_bytes
                    .saturating_sub(state.bytes.max(min_donor_bytes));
                let quanta = (spare_entries / entries).min(spare_bytes / bytes);
                (quanta > 0).then_some((index, quanta))
            })
            .max_by_key(|(_, quanta)| *quanta)
            .map(|(index, _)| index);
        let donor = donor.or_else(|| {
            if donor_eviction_limit == 0 {
                return None;
            }
            states
                .iter()
                .enumerate()
                .filter_map(|(index, state)| {
                    let pressure_gap =
                        admission_evictions[recipient].saturating_sub(admission_evictions[index]);
                    if pressure_gap == 0 {
                        return None;
                    }
                    let entries = state.max_entries.checked_sub(entries)?;
                    let bytes = state.max_bytes.checked_sub(bytes)?;
                    if entries < min_donor_entries || bytes < min_donor_bytes {
                        return None;
                    }
                    let evictions = state.evictions_to_fit(entries, bytes, donor_eviction_limit)?;
                    (pressure_gap > evictions as u64).then_some((index, evictions))
                })
                .min_by_key(|(index, evictions)| (admission_evictions[*index], *evictions))
                .map(|(index, _)| index)
        });
        let Some(donor) = donor else {
            return Ok(None);
        };
        let donor_entries = NonZeroUsize::new(states[donor].max_entries - entries)
            .expect("positive donor entry limit");
        let donor_bytes =
            NonZeroUsize::new(states[donor].max_bytes - bytes).expect("positive donor byte limit");
        states[recipient].max_entries += entries;
        states[recipient].max_bytes += bytes;
        states[donor].set_limits(donor_entries, donor_bytes, &mut discarded);
        drop(states);
        Ok(Some((donor, recipient)))
    }

    /// Periodically samples admission evictions and moves at most one capacity quantum.
    ///
    /// The first window starts when the worker is created. Dropping the handle
    /// stops the worker. It transfers only spare capacity from an unpressured shard.
    pub fn start_shard_balance_worker(
        self: &Arc<Self>,
        interval: Duration,
        entries: NonZeroUsize,
        bytes: NonZeroUsize,
    ) -> Result<ObjectCacheMemoryWorker, CacheError>
    where
        T: Send + Sync + 'static,
    {
        self.start_shard_balance_worker_inner(interval, entries, bytes, 0, 1, 1)
    }

    /// Starts a balance worker that may reclaim capacity from full donor shards.
    ///
    /// Spare capacity is preferred. A full donor is used only when its recent
    /// eviction count is lower than the recipient's by more than the donor
    /// entries that would be evicted. The cap applies to each tick.
    /// All transfers respect the supplied donor entry and byte floors.
    pub fn start_shard_balance_worker_with_evictions(
        self: &Arc<Self>,
        interval: Duration,
        entries: NonZeroUsize,
        bytes: NonZeroUsize,
        donor_eviction_limit: NonZeroUsize,
        min_donor_entries: NonZeroUsize,
        min_donor_bytes: NonZeroUsize,
    ) -> Result<ObjectCacheMemoryWorker, CacheError>
    where
        T: Send + Sync + 'static,
    {
        self.start_shard_balance_worker_inner(
            interval,
            entries,
            bytes,
            donor_eviction_limit.get(),
            min_donor_entries.get(),
            min_donor_bytes.get(),
        )
    }

    fn start_shard_balance_worker_inner(
        self: &Arc<Self>,
        interval: Duration,
        entries: NonZeroUsize,
        bytes: NonZeroUsize,
        donor_eviction_limit: usize,
        min_donor_entries: usize,
        min_donor_bytes: usize,
    ) -> Result<ObjectCacheMemoryWorker, CacheError>
    where
        T: Send + Sync + 'static,
    {
        let count = self.shards.len();
        let mut previous: Vec<_> = (0..count)
            .map(|index| {
                self.shard_stats(index)
                    .expect("valid shard")
                    .admission_evictions
            })
            .collect();
        let mut deltas = vec![0; count];
        ObjectCacheMemoryWorker::spawn(self, interval, move |cache, stop| {
            for (index, (prior, delta)) in previous.iter_mut().zip(&mut deltas).enumerate() {
                let current = cache
                    .shard_stats(index)
                    .expect("valid shard")
                    .admission_evictions;
                *delta = current.saturating_sub(*prior);
                *prior = current;
            }
            if !stop.load(Ordering::Acquire) {
                cache
                    .rebalance_shard_capacity_inner(
                        &deltas,
                        entries,
                        bytes,
                        donor_eviction_limit,
                        min_donor_entries,
                        min_donor_bytes,
                    )
                    .expect("shard count stays fixed");
            }
        })
    }

    fn lock_shards(&self) -> Vec<RwLockWriteGuard<'_, State<T>>> {
        self.shards
            .iter()
            .map(|shard| shard.0.state.write().expect("object cache poisoned"))
            .collect()
    }

    /// Changes both total resident limits, divided across shards as in construction.
    ///
    /// Each shard evicts its oldest entries as needed. Existing handles remain valid.
    /// Invalid limits leave all shards untouched. Returns the total evicted entries.
    pub fn set_limits(
        &self,
        max_entries: NonZeroUsize,
        max_bytes: NonZeroUsize,
    ) -> Result<usize, ObjectCacheError> {
        let count = self.shards.len();
        if count > max_entries.get() || count > max_bytes.get() {
            return Err(ObjectCacheError::TooManyShards);
        }
        let mut discarded = SmallVec::new();
        // Acquire in shard order and hold every guard until all new limits are installed.
        let mut states = self.lock_shards();
        for (index, state) in states.iter_mut().enumerate() {
            state.set_limits(
                shard_budget(max_entries, count, index),
                shard_budget(max_bytes, count, index),
                &mut discarded,
            );
        }
        drop(states);
        Ok(discarded.len())
    }

    /// Adjusts the total entry limit by one step based on available memory in bytes.
    ///
    /// Each shard keeps its charged-byte limit. The policy must allow at least
    /// one entry per shard. Returns the new total entry limit if it changed.
    pub fn adjust_for_free_memory(
        &self,
        free_bytes: usize,
        policy: &ObjectCacheMemoryPolicy,
    ) -> Result<Option<NonZeroUsize>, ObjectCacheError> {
        let count = self.shards.len();
        if policy.entries.start().get() < count {
            return Err(ObjectCacheError::TooManyShards);
        }
        if policy.free_bytes.contains(&free_bytes) {
            return Ok(None);
        }
        let mut discarded = SmallVec::new();
        let mut states = self.lock_shards();
        let current = states.iter().map(|state| state.max_entries).sum();
        let Some(target) = policy.target(free_bytes, current) else {
            return Ok(None);
        };
        for (index, state) in states.iter_mut().enumerate() {
            let bytes = NonZeroUsize::new(state.max_bytes).expect("nonzero shard byte limit");
            state.set_limits(shard_budget(target, count, index), bytes, &mut discarded);
        }
        drop(states);
        Ok(Some(target))
    }

    /// Applies an RSS sample across shards, preserving their charged-byte budgets.
    /// Returns the new total entry limit if it changed.
    pub fn adjust_for_rss(
        &self,
        rss_bytes: usize,
        policy: &ObjectCacheRssPolicy,
    ) -> Result<Option<NonZeroUsize>, ObjectCacheError> {
        let count = self.shards.len();
        if policy.max_entries.get() < count {
            return Err(ObjectCacheError::TooManyShards);
        }
        let mut discarded = SmallVec::new();
        let mut states = self.lock_shards();
        let mut resident = ObjectCacheStats {
            entries: 0,
            bytes: 0,
        };
        let mut current = 0;
        let mut budget = 0;
        for state in &states {
            resident.entries += state.entries.len();
            resident.bytes += state.bytes;
            current += state.max_entries;
            budget += state.max_bytes;
        }
        let Some(target) = policy.target(rss_bytes, resident, current, budget, count) else {
            return Ok(None);
        };
        for (index, state) in states.iter_mut().enumerate() {
            let bytes = NonZeroUsize::new(state.max_bytes).expect("nonzero shard byte limit");
            state.set_limits(shard_budget(target, count, index), bytes, &mut discarded);
        }
        drop(states);
        Ok(Some(target))
    }

    /// Samples available memory immediately and periodically while the worker lives.
    ///
    /// The sampler runs outside shard locks. Returning None skips that adjustment.
    /// A dropped cache is detected on the next sample interval.
    pub fn start_memory_worker(
        self: &Arc<Self>,
        policy: ObjectCacheMemoryPolicy,
        interval: Duration,
        sample: impl FnMut() -> Option<usize> + Send + 'static,
    ) -> Result<ObjectCacheMemoryWorker, CacheError>
    where
        T: Send + Sync + 'static,
    {
        if policy.entries.start().get() < self.shards.len() {
            return Err(CacheError::InvalidConfig(
                ObjectCacheError::TooManyShards.to_string(),
            ));
        }
        ObjectCacheMemoryWorker::start(self, interval, sample, move |cache, bytes| {
            cache
                .adjust_for_free_memory(bytes, &policy)
                .expect("validated shard entry floor");
        })
    }

    /// Samples process RSS immediately and periodically while the worker lives.
    /// Returning None skips that adjustment. Sampling runs outside cache locks.
    pub fn start_rss_worker(
        self: &Arc<Self>,
        policy: ObjectCacheRssPolicy,
        interval: Duration,
        sample: impl FnMut() -> Option<usize> + Send + 'static,
    ) -> Result<ObjectCacheMemoryWorker, CacheError>
    where
        T: Send + Sync + 'static,
    {
        if policy.max_entries.get() < self.shards.len() {
            return Err(CacheError::InvalidConfig(
                ObjectCacheError::TooManyShards.to_string(),
            ));
        }
        ObjectCacheMemoryWorker::start(self, interval, sample, move |cache, bytes| {
            cache
                .adjust_for_rss(bytes, &policy)
                .expect("validated RSS ceiling");
        })
    }

    /// Sums the resident accounting of each shard, sampled independently.
    pub fn stats(&self) -> ObjectCacheStats {
        let mut total = ObjectCacheStats {
            entries: 0,
            bytes: 0,
        };
        for shard in &self.shards {
            let stats = shard.0.stats();
            total.entries += stats.entries;
            total.bytes += stats.bytes;
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shards_divide_total_budgets_and_evict_only_local_entries() {
        assert!(matches!(
            ShardedObjectCache::<u8>::new(nz(3), nz(2), nz(8)),
            Err(ObjectCacheError::TooManyShards)
        ));
        let cache = ShardedObjectCache::new(nz(2), nz(3), nz(9)).unwrap();
        let keys: [Vec<_>; 2] = std::array::from_fn(|shard| {
            (0..1024)
                .map(|n| key(&format!("key-{n}")))
                .filter(|key| std::ptr::eq(cache.shard(key), &cache.shards[shard].0))
                .take(2)
                .collect()
        });
        cache
            .insert(keys[0][0].clone(), Arc::new(1), nz(2), None)
            .unwrap();
        cache
            .insert(keys[0][1].clone(), Arc::new(2), nz(3), None)
            .unwrap();
        cache
            .insert(keys[1][0].clone(), Arc::new(3), nz(4), None)
            .unwrap();
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 3,
                bytes: 9
            }
        );
        let held = cache.inspect(&keys[1][0]).unwrap();
        cache
            .insert(keys[1][1].clone(), Arc::new(4), nz(4), None)
            .unwrap();
        assert_eq!(cache.get(&keys[0][0]).as_deref(), Some(&1));
        assert_eq!(cache.get(&keys[0][1]).as_deref(), Some(&2));
        assert_eq!(cache.get(&keys[1][0]), None);
        assert_eq!(*held, 3);
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 3,
                bytes: 9
            }
        );
    }

    #[test]
    fn a_writer_in_one_shard_does_not_block_another() {
        let cache = ShardedObjectCache::new(nz(2), nz(8), nz(64)).unwrap();
        let key = (0..1024)
            .map(|n| key(&format!("key-{n}")))
            .find(|key| std::ptr::eq(cache.shard(key), &cache.shards[1].0))
            .unwrap();
        let held = cache.shards[0].0.state.write().unwrap();
        std::thread::scope(|scope| {
            let (send, recv) = std::sync::mpsc::channel();
            let cache = &cache;
            scope.spawn(move || {
                cache
                    .insert(key.clone(), Arc::new(27), nz(4), None)
                    .unwrap();
                send.send(cache.get(&key)).unwrap();
            });
            let result = recv.recv_timeout(Duration::from_secs(2));
            drop(held);
            assert_eq!(result.unwrap().as_deref(), Some(&27));
        });
    }

    #[test]
    fn inspect_retains_resident_identity_without_observing_expiry_or_recency() {
        let cache = ObjectCache::new(nz(2), nz(8));
        cache
            .insert(key("expired"), Arc::new(7), nz(4), Some(Duration::ZERO))
            .unwrap();
        let held = cache.inspect(&key("expired")).unwrap();
        assert_eq!(*held, 7);
        assert_eq!(cache.get(&key("expired")), None);
        assert_eq!(cache.inspect(&key("expired")), None);
        cache.insert(key("old"), Arc::new(1), nz(4), None).unwrap();
        cache
            .insert(key("fresh"), Arc::new(2), nz(4), None)
            .unwrap();
        assert_eq!(cache.inspect(&key("old")).as_deref(), Some(&1));
        cache.insert(key("next"), Arc::new(3), nz(4), None).unwrap();
        assert_eq!(cache.inspect(&key("old")), None);
        assert_eq!(*held, 7);
    }

    #[test]
    fn inspection_shares_the_state_read_lock() {
        let cache = ObjectCache::new(nz(2), nz(8));
        cache.insert(key("a"), Arc::new(3), nz(4), None).unwrap();
        let read = cache.state.read().unwrap();
        std::thread::scope(|scope| {
            let (send, receive) = std::sync::mpsc::channel();
            let cache = &cache;
            scope.spawn(move || send.send(cache.inspect(&key("a"))).unwrap());
            let result = receive.recv_timeout(Duration::from_secs(2));
            drop(read);
            assert_eq!(result.unwrap().as_deref(), Some(&3));
        });
    }

    #[test]
    fn shard_stats_track_admission_evictions_but_not_resize_evictions() {
        let cache = ShardedObjectCache::new(nz(2), nz(4), nz(16)).unwrap();
        let keys: Vec<_> = (0..)
            .map(|n| key(&n.to_string()))
            .filter(|key| cache.shard_index_for_key(key) == 0)
            .take(3)
            .collect();
        for key in keys {
            cache.insert(key, Arc::new(7), nz(4), None).unwrap();
        }
        assert_eq!(
            cache.shard_stats(0),
            Some(ObjectCacheShardStats {
                resident: ObjectCacheStats {
                    entries: 2,
                    bytes: 8
                },
                max_entries: 2,
                max_bytes: 8,
                admission_evictions: 1,
            })
        );
        assert_eq!(cache.transfer_shard_capacity(0, 1, 1, 4).unwrap(), 1);
        let donor = cache.shard_stats(0).unwrap();
        let recipient = cache.shard_stats(1).unwrap();
        assert_eq!(
            (
                donor.max_entries,
                donor.max_bytes,
                donor.admission_evictions
            ),
            (1, 4, 1)
        );
        assert_eq!(
            (
                recipient.max_entries,
                recipient.max_bytes,
                recipient.admission_evictions
            ),
            (3, 12, 0)
        );
        assert_eq!(cache.shard_stats(2), None);
    }

    #[test]
    fn shard_balance_worker_transfers_spare_capacity_after_admission_pressure() {
        let cache = Arc::new(ShardedObjectCache::new(nz(2), nz(6), nz(24)).unwrap());
        let keys: [Vec<_>; 2] = std::array::from_fn(|index| {
            (0..)
                .map(|n| key(&n.to_string()))
                .filter(|key| cache.shard_index_for_key(key) == index)
                .take(4)
                .collect()
        });
        cache
            .insert(keys[1][0].clone(), Arc::new(8), nz(4), None)
            .unwrap();
        let worker = cache
            .start_shard_balance_worker(Duration::from_millis(5), nz(1), nz(4))
            .unwrap();
        for key in &keys[0] {
            cache.insert(key.clone(), Arc::new(7), nz(4), None).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while cache.shard_stats(0).unwrap().max_entries == 3 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        drop(worker);
        let recipient = cache.shard_stats(0).unwrap();
        let donor = cache.shard_stats(1).unwrap();
        assert_eq!((recipient.max_entries, recipient.max_bytes), (4, 16));
        assert_eq!((donor.max_entries, donor.max_bytes), (2, 8));
        assert_eq!(*cache.inspect(&keys[1][0]).unwrap(), 8);
        assert_eq!(donor.admission_evictions, 0);
    }

    #[test]
    fn donor_reclaim_respects_eviction_cap_and_pressure_gap() {
        let cache = ShardedObjectCache::new(nz(2), nz(6), nz(24)).unwrap();
        let keys: [Vec<_>; 2] = std::array::from_fn(|index| {
            (0..)
                .map(|n| key(&n.to_string()))
                .filter(|key| cache.shard_index_for_key(key) == index)
                .take(3)
                .collect()
        });
        for key in keys.iter().flatten() {
            cache.insert(key.clone(), Arc::new(7), nz(4), None).unwrap();
        }
        let held = cache.inspect(&keys[1][0]).unwrap();
        assert_eq!(
            cache
                .rebalance_shard_capacity_inner(&[10, 0], nz(1), nz(8), 1, 1, 1)
                .unwrap(),
            None
        );
        assert_eq!(
            cache
                .rebalance_shard_capacity_inner(&[3, 1], nz(1), nz(8), 2, 1, 1)
                .unwrap(),
            None
        );
        assert_eq!(
            cache
                .rebalance_shard_capacity_inner(&[4, 1], nz(1), nz(8), 2, 3, 1)
                .unwrap(),
            None
        );
        assert_eq!(
            cache
                .rebalance_shard_capacity_inner(&[4, 1], nz(1), nz(8), 2, 1, 5)
                .unwrap(),
            None
        );
        assert_eq!(
            cache
                .rebalance_shard_capacity_inner(&[4, 1], nz(1), nz(8), 2, 1, 1)
                .unwrap(),
            Some((1, 0))
        );
        assert_eq!(cache.shard_stats(1).unwrap().resident.entries, 1);
        assert_eq!(cache.shard_stats(1).unwrap().admission_evictions, 0);
        assert!(cache.inspect(&keys[1][0]).is_none());
        assert_eq!(*held, 7);
    }

    #[test]
    fn pressure_balance_moves_spare_capacity_without_donor_eviction() {
        let cache = ShardedObjectCache::new(nz(3), nz(9), nz(36)).unwrap();
        let keys: [Vec<_>; 3] = std::array::from_fn(|index| {
            (0..)
                .map(|n| key(&n.to_string()))
                .filter(|key| cache.shard_index_for_key(key) == index)
                .take(4)
                .collect()
        });
        for group in &keys[..2] {
            for key in group {
                cache.insert(key.clone(), Arc::new(7), nz(4), None).unwrap();
            }
        }
        let donor_key = &keys[2][0];
        cache
            .insert(donor_key.clone(), Arc::new(8), nz(4), None)
            .unwrap();
        assert!(cache
            .rebalance_shard_capacity(&[0, 0], nz(1), nz(4))
            .is_err());
        assert_eq!(
            cache
                .rebalance_shard_capacity(&[0, 0, 0], nz(1), nz(4))
                .unwrap(),
            None
        );
        assert_eq!(
            cache
                .rebalance_shard_capacity(&[1, 2, 1], nz(1), nz(4))
                .unwrap(),
            None
        );
        assert_eq!(
            cache
                .rebalance_shard_capacity(&[1, 2, 0], nz(3), nz(12))
                .unwrap(),
            None
        );
        assert_eq!(
            cache
                .rebalance_shard_capacity(&[1, 2, 0], nz(1), nz(4))
                .unwrap(),
            Some((2, 1))
        );
        assert_eq!(*cache.inspect(donor_key).unwrap(), 8);
        assert_eq!(cache.shard_stats(0).unwrap().max_entries, 3);
        assert_eq!(cache.shard_stats(1).unwrap().max_entries, 4);
        assert_eq!(cache.shard_stats(2).unwrap().max_entries, 2);
        assert_eq!(cache.shard_stats(2).unwrap().admission_evictions, 0);
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 7,
                bytes: 28
            }
        );
    }

    #[test]
    fn transfers_capacity_between_shards_without_changing_totals() {
        let cache = ShardedObjectCache::new(nz(2), nz(4), nz(16)).unwrap();
        let keys: [Vec<_>; 2] = std::array::from_fn(|index| {
            (0..)
                .map(|n| key(&n.to_string()))
                .filter(|key| cache.shard_index_for_key(key) == index)
                .take(3)
                .collect()
        });
        for group in &keys {
            for key in &group[..2] {
                cache.insert(key.clone(), Arc::new(7), nz(4), None).unwrap();
            }
        }
        let retained = cache.inspect(&keys[1][0]).unwrap();
        assert!(matches!(
            cache.transfer_shard_capacity(1, 0, 2, 4),
            Err(CacheError::CapacityExceeded)
        ));
        assert!(matches!(
            cache.transfer_shard_capacity(1, 0, 1, 8),
            Err(CacheError::CapacityExceeded)
        ));
        assert!(matches!(
            cache.transfer_shard_capacity(1, 1, 1, 4),
            Err(CacheError::InvalidConfig(_))
        ));
        assert!(matches!(
            cache.transfer_shard_capacity(1, 2, 1, 4),
            Err(CacheError::InvalidConfig(_))
        ));
        assert_eq!(cache.stats().entries, 4);

        assert_eq!(cache.transfer_shard_capacity(1, 0, 1, 4).unwrap(), 1);
        assert!(cache.inspect(&keys[1][0]).is_none());
        assert_eq!(*retained, 7);
        cache
            .insert(keys[0][2].clone(), Arc::new(8), nz(4), None)
            .unwrap();
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 4,
                bytes: 16
            }
        );

        assert_eq!(cache.transfer_shard_capacity(0, 1, 1, 4).unwrap(), 1);
        assert!(cache.inspect(&keys[0][0]).is_none());
        cache
            .insert(keys[1][2].clone(), Arc::new(9), nz(4), None)
            .unwrap();
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 4,
                bytes: 16
            }
        );
    }

    #[test]
    fn sharded_resize_applies_remainders_and_rejects_invalid_limits() {
        let cache = ShardedObjectCache::new(nz(2), nz(6), nz(24)).unwrap();
        let mut keys = [Vec::new(), Vec::new()];
        for candidate in 0.. {
            let key = key(&candidate.to_string());
            let index = shard_index(&cache.hash, keys.len(), &key);
            if keys[index].len() < 3 {
                keys[index].push(key);
            }
            if keys.iter().all(|shard| shard.len() == 3) {
                break;
            }
        }
        for key in keys.iter().flatten() {
            cache.insert(key.clone(), Arc::new(7), nz(4), None).unwrap();
        }
        let retained = cache.inspect(&keys[1][0]).unwrap();
        assert_eq!(
            cache.set_limits(nz(1), nz(24)),
            Err(ObjectCacheError::TooManyShards)
        );
        assert_eq!(
            cache.set_limits(nz(6), nz(1)),
            Err(ObjectCacheError::TooManyShards)
        );
        assert_eq!(cache.stats().entries, 6);
        assert_eq!(cache.set_limits(nz(3), nz(15)), Ok(3));
        for shard in &keys {
            assert!(cache.inspect(&shard[0]).is_none());
            assert!(cache.inspect(&shard[2]).is_some());
        }
        assert!(cache.inspect(&keys[0][1]).is_some());
        assert!(cache.inspect(&keys[1][1]).is_none());
        assert_eq!(*retained, 7);
        assert_eq!(cache.set_limits(nz(5), nz(21)), Ok(0));
        for key in keys.iter().flatten() {
            if cache.inspect(key).is_none() {
                cache.insert(key.clone(), Arc::new(8), nz(4), None).unwrap();
            }
        }
        assert_eq!(cache.stats().entries, 4);
    }

    #[test]
    fn sharded_rss_worker_updates_all_shards_and_keeps_byte_limits() {
        let cache = Arc::new(ShardedObjectCache::new(nz(2), nz(6), nz(61)).unwrap());
        let mut counts = [0, 0];
        for candidate in 0.. {
            let key = key(&candidate.to_string());
            let index = shard_index(&cache.hash, counts.len(), &key);
            if counts[index] < 3 {
                cache
                    .insert(key, Arc::new(candidate), nz(10), None)
                    .unwrap();
                counts[index] += 1;
            }
            if counts == [3, 3] {
                break;
            }
        }
        let invalid = ObjectCacheRssPolicy::new(100..=200, nz(1), 0).unwrap();
        assert!(matches!(
            cache.start_rss_worker(invalid, Duration::from_millis(1), || Some(999)),
            Err(CacheError::InvalidConfig(_))
        ));
        let policy = ObjectCacheRssPolicy::new(100..=200, nz(6), 0).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let mut calls = 0;
        let worker = cache
            .start_rss_worker(policy, Duration::from_millis(1), move || {
                calls += 1;
                send.send(calls).unwrap();
                (calls == 1).then_some(999)
            })
            .unwrap();
        assert_eq!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        assert_eq!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        drop(worker);
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 2,
                bytes: 20
            }
        );
        let states = cache.lock_shards();
        assert_eq!((states[0].max_entries, states[0].max_bytes), (1, 31));
        assert_eq!((states[1].max_entries, states[1].max_bytes), (1, 30));
    }

    #[test]
    fn rss_policy_replays_cachelib_mixed_charge_warmup_and_growth() {
        let cache = ObjectCache::new(nz(8), nz(80));
        let policy = ObjectCacheRssPolicy::new(100..=200, nz(8), 25).unwrap();
        for (n, charge) in [4, 4, 8, 8, 16, 16, 12, 12].into_iter().enumerate() {
            cache
                .insert(key(&n.to_string()), Arc::new(n), nz(charge), None)
                .unwrap();
            if n == 1 {
                assert_eq!(cache.adjust_for_rss(999, &policy), None);
            }
        }
        assert_eq!(cache.adjust_for_rss(200, &policy), None);
        assert_eq!(cache.adjust_for_rss(999, &policy), Some(nz(2)));
        assert_eq!(cache.adjust_for_rss(80, &policy), Some(nz(3)));
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 2,
                bytes: 24
            }
        );
    }

    #[test]
    fn rss_policy_uses_average_charge_and_preserves_a_budget_floor() {
        let cache = ObjectCache::new(nz(8), nz(80));
        let policy = ObjectCacheRssPolicy::new(100..=200, nz(8), 25).unwrap();
        assert_eq!(cache.adjust_for_rss(999, &policy), None);
        for n in 0..8 {
            cache
                .insert(key(&n.to_string()), Arc::new(n), nz(10), None)
                .unwrap();
        }
        assert_eq!(cache.adjust_for_rss(200, &policy), None);
        assert_eq!(cache.adjust_for_rss(999, &policy), Some(nz(2)));
        assert_eq!(cache.stats().entries, 2);
        assert_eq!(cache.adjust_for_rss(80, &policy), Some(nz(4)));
        assert_eq!(cache.adjust_for_rss(80, &policy), None);
        assert_eq!(*cache.inspect(&key("7")).unwrap(), 7);
    }

    #[test]
    fn memory_worker_applies_samples_and_stops_on_drop() {
        let cache = Arc::new(ObjectCache::new(nz(3), nz(24)));
        for name in ["a", "b", "c"] {
            cache
                .insert(key(name), Arc::new(name), nz(8), None)
                .unwrap();
        }
        let policy = ObjectCacheMemoryPolicy::new(100..=200, nz(1)..=nz(3), nz(2), nz(1)).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let mut calls = 0;
        let worker = cache
            .start_memory_worker(policy, Duration::from_millis(1), move || {
                calls += 1;
                send.send(calls).unwrap();
                (calls == 1).then_some(99)
            })
            .unwrap();
        assert_eq!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        assert_eq!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        drop(worker);
        while receive.try_recv().is_ok() {}
        assert_eq!(
            receive.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
        assert_eq!(cache.stats().entries, 1);
        assert_eq!(*cache.inspect(&key("c")).unwrap(), "c");
    }

    #[test]
    fn sharded_memory_policy_bounds_and_distributes_entry_adjustments() {
        let cache = ShardedObjectCache::<u8>::new(nz(2), nz(6), nz(15)).unwrap();
        let policy = ObjectCacheMemoryPolicy::new(100..=200, nz(3)..=nz(6), nz(4), nz(2)).unwrap();
        let invalid = ObjectCacheMemoryPolicy::new(100..=200, nz(1)..=nz(6), nz(4), nz(2)).unwrap();
        assert_eq!(
            cache.adjust_for_free_memory(50, &invalid),
            Err(ObjectCacheError::TooManyShards)
        );
        assert_eq!(cache.adjust_for_free_memory(100, &policy), Ok(None));
        assert_eq!(cache.adjust_for_free_memory(200, &policy), Ok(None));
        assert_eq!(cache.adjust_for_free_memory(99, &policy), Ok(Some(nz(3))));
        {
            let states = cache.lock_shards();
            assert_eq!((states[0].max_entries, states[0].max_bytes), (2, 8));
            assert_eq!((states[1].max_entries, states[1].max_bytes), (1, 7));
        }
        assert_eq!(cache.adjust_for_free_memory(99, &policy), Ok(None));
        assert_eq!(cache.adjust_for_free_memory(201, &policy), Ok(Some(nz(5))));
        assert_eq!(cache.adjust_for_free_memory(201, &policy), Ok(Some(nz(6))));
        assert_eq!(cache.adjust_for_free_memory(201, &policy), Ok(None));
    }

    #[test]
    fn free_memory_policy_uses_stable_boundaries_and_preserves_byte_limit() {
        let cache = ObjectCache::new(nz(4), nz(32));
        let policy = ObjectCacheMemoryPolicy::new(100..=200, nz(2)..=nz(4), nz(3), nz(1)).unwrap();
        for name in ["a", "b", "c", "d"] {
            cache
                .insert(key(name), Arc::new(name), nz(8), None)
                .unwrap();
        }
        assert_eq!(cache.adjust_for_free_memory(100, &policy), None);
        assert_eq!(cache.adjust_for_free_memory(200, &policy), None);
        assert_eq!(cache.adjust_for_free_memory(99, &policy), Some(nz(2)));
        assert_eq!(cache.stats().entries, 2);
        assert!(cache.inspect(&key("b")).is_none());
        assert_eq!(cache.adjust_for_free_memory(99, &policy), None);
        assert_eq!(cache.adjust_for_free_memory(201, &policy), Some(nz(3)));
        assert_eq!(cache.adjust_for_free_memory(201, &policy), Some(nz(4)));
        assert_eq!(cache.adjust_for_free_memory(201, &policy), None);
        assert!(matches!(
            cache.insert(key("large"), Arc::new("large"), nz(33), None),
            Err((ObjectCacheError::TooLarge, _))
        ));
    }

    #[test]
    fn refresh_interval_keeps_first_read_recency_and_checks_expiry() {
        let interval = NonZeroU32::new(60).unwrap();
        let cache = ObjectCache::new(nz(2), nz(2)).with_refresh_interval(interval);
        let refresh = cache.refresh.unwrap();
        assert!(refresh.due(0, 1));
        assert!(!refresh.due(1, 60));
        assert!(refresh.due(1, 61));
        for name in ["a", "b"] {
            cache
                .insert(key(name), Arc::new(name), nz(1), None)
                .unwrap();
        }
        assert_eq!(*cache.get(&key("a")).unwrap(), "a");
        assert_eq!(*cache.get(&key("b")).unwrap(), "b");
        assert_eq!(*cache.get(&key("a")).unwrap(), "a");
        cache.insert(key("c"), Arc::new("c"), nz(1), None).unwrap();
        assert!(cache.inspect(&key("a")).is_none());
        cache
            .insert_or_replace(key("b"), Arc::new("new-b"), nz(1), Some(Duration::ZERO))
            .unwrap();
        assert!(cache.get(&key("b")).is_none());
        assert!(cache.inspect(&key("b")).is_none());
    }

    #[test]
    fn sharded_refresh_resumes_after_interval_and_resets_on_replacement() {
        let seconds = NonZeroU32::new(60).unwrap();
        let mut cache = ShardedObjectCache::new(nz(2), nz(4), nz(4))
            .unwrap()
            .with_refresh_interval(seconds);
        let keys: Vec<_> = (0..)
            .map(|n| key(&n.to_string()))
            .filter(|key| shard_index(&cache.hash, 2, key) == 0)
            .take(4)
            .collect();
        let [a, b, c, d] = keys.as_slice() else {
            unreachable!("four fixture keys")
        };
        cache.insert(a.clone(), Arc::new(1), nz(1), None).unwrap();
        cache.insert(b.clone(), Arc::new(2), nz(1), None).unwrap();
        assert_eq!(*cache.get(a).unwrap(), 1);
        assert_eq!(*cache.get(b).unwrap(), 2);
        assert_eq!(*cache.get(a).unwrap(), 1);
        assert_eq!(cache.shard(a).state.read().unwrap().order.back(), Some(b));

        let refresh = cache.shards[0].0.refresh.as_mut().unwrap();
        refresh.epoch -= Duration::from_secs(u64::from(seconds.get()));
        assert_eq!(*cache.get(a).unwrap(), 1);
        cache.insert(c.clone(), Arc::new(3), nz(1), None).unwrap();
        assert!(cache.inspect(b).is_none());

        let replaced = cache
            .insert_or_replace(a.clone(), Arc::new(4), nz(1), None)
            .unwrap();
        assert_eq!(*replaced.unwrap(), 1);
        assert_eq!(*cache.get(c).unwrap(), 3);
        assert_eq!(*cache.get(a).unwrap(), 4);
        cache.insert(d.clone(), Arc::new(5), nz(1), None).unwrap();
        assert!(cache.inspect(c).is_none());
        assert_eq!(*cache.inspect(a).unwrap(), 4);
    }

    #[test]
    fn recency_follows_slots_reused_after_replacement_and_removal() {
        let cache = ObjectCache::new(nz(2), nz(2));
        for name in ["a", "b"] {
            cache
                .insert(key(name), Arc::new(name), nz(1), None)
                .unwrap();
        }
        let old = cache
            .insert_or_replace(key("a"), Arc::new("new-a"), nz(1), None)
            .unwrap();
        assert_eq!(*old.unwrap(), "a");
        assert_eq!(*cache.get(&key("b")).unwrap(), "b");
        cache.insert(key("c"), Arc::new("c"), nz(1), None).unwrap();
        assert!(cache.inspect(&key("a")).is_none());
        assert_eq!(*cache.remove(&key("b")).unwrap(), "b");
        cache.insert(key("d"), Arc::new("d"), nz(1), None).unwrap();
        assert_eq!(*cache.get(&key("c")).unwrap(), "c");
        cache.insert(key("e"), Arc::new("e"), nz(1), None).unwrap();
        assert!(cache.inspect(&key("d")).is_none());
        assert_eq!(*cache.inspect(&key("c")).unwrap(), "c");
    }

    #[test]
    fn changing_limits_evicts_in_order_and_preserves_retained_handles() {
        let cache = ObjectCache::new(nz(4), nz(20));
        for name in ["a", "b", "c"] {
            cache
                .insert(key(name), Arc::new(name), nz(4), None)
                .unwrap();
        }
        let retained = cache.inspect(&key("b")).unwrap();
        assert_eq!(*cache.get(&key("a")).unwrap(), "a");

        assert_eq!(cache.set_limits(nz(2), nz(9)), 1);
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 2,
                bytes: 8
            }
        );
        assert!(cache.inspect(&key("b")).is_none());
        assert_eq!(*retained, "b");
        assert_eq!(cache.set_limits(nz(2), nz(4)), 1);
        assert!(cache.inspect(&key("c")).is_none());
        assert!(matches!(
            cache.insert(key("d"), Arc::new("d"), nz(5), None),
            Err((ObjectCacheError::TooLarge, _))
        ));
        assert_eq!(cache.set_limits(nz(4), nz(20)), 0);
        cache.insert(key("d"), Arc::new("d"), nz(5), None).unwrap();
        assert_eq!(*cache.inspect(&key("a")).unwrap(), "a");
    }

    fn key(value: &str) -> CacheKey {
        CacheKey::string(0, value)
    }

    fn nz(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).unwrap()
    }

    #[test]
    fn replacement_and_removal_preserve_shared_object_identity() {
        let cache = ObjectCache::new(nz(2), nz(10));
        let old = Arc::new(String::from("old"));
        cache
            .insert(key("a"), Arc::clone(&old), nz(3), None)
            .unwrap();
        let held = cache.get(&key("a")).unwrap();
        assert!(Arc::ptr_eq(&held, &old));
        let new = Arc::new(String::from("new"));
        let displaced = cache
            .insert_or_replace(key("a"), Arc::clone(&new), nz(4), None)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&displaced, &held));
        assert!(Arc::ptr_eq(&cache.remove(&key("a")).unwrap(), &new));
        assert_eq!(held.as_str(), "old");
        assert_eq!(cache.get(&key("a")), None);
    }

    #[test]
    fn byte_budget_evicts_lru_and_rejected_inserts_preserve_state() {
        let cache = ObjectCache::new(nz(3), nz(8));
        cache.insert(key("old"), Arc::new(1), nz(4), None).unwrap();
        cache
            .insert(key("fresh"), Arc::new(2), nz(4), None)
            .unwrap();
        let held = cache.get(&key("old")).unwrap();
        let rejected = Arc::new(3);
        let (reason, returned) = cache
            .insert(key("old"), Arc::clone(&rejected), nz(4), None)
            .unwrap_err();
        assert_eq!(reason, ObjectCacheError::AlreadyExists);
        assert!(Arc::ptr_eq(&rejected, &returned));
        let (reason, _) = cache
            .insert_or_replace(key("old"), Arc::new(4), nz(9), None)
            .unwrap_err();
        assert_eq!(reason, ObjectCacheError::TooLarge);
        cache
            .insert(key("third"), Arc::new(5), nz(4), None)
            .unwrap();
        assert_eq!(cache.get(&key("fresh")), None);
        assert_eq!(*held, 1);
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 2,
                bytes: 8
            }
        );
    }

    #[test]
    fn expiry_releases_resident_charge_and_allows_insert() {
        let cache = ObjectCache::new(nz(1), nz(8));
        cache
            .insert(key("a"), Arc::new(1), nz(7), Some(Duration::ZERO))
            .unwrap();
        assert_eq!(cache.get(&key("a")), None);
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 0,
                bytes: 0
            }
        );
        cache
            .insert(key("a"), Arc::new(2), nz(8), Some(Duration::ZERO))
            .unwrap();
        cache.insert(key("a"), Arc::new(3), nz(4), None).unwrap();
        assert_eq!(cache.get(&key("a")).as_deref(), Some(&3));
        assert_eq!(
            cache.stats(),
            ObjectCacheStats {
                entries: 1,
                bytes: 4
            }
        );
    }
}
