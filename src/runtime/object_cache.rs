// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use crate::{CacheKey, CacheKeyOrder};
use ahash::AHashMap;
use smallvec::SmallVec;
use std::num::NonZeroUsize;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// A typed object could not be admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ObjectCacheError {
    #[error("the object key is already resident")]
    AlreadyExists,
    #[error("the object is larger than the cache's resident byte budget")]
    TooLarge,
    #[error("the object expiry is outside the supported clock range")]
    InvalidTtl,
}

/// Current resident object accounting. Expired entries are removed on access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectCacheStats {
    pub entries: usize,
    pub bytes: usize,
}

struct Entry<T> {
    object: Arc<T>,
    bytes: usize,
    expires: Option<Instant>,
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
}

impl<T> State<T> {
    fn remove(&mut self, key: &CacheKey) -> Option<Entry<T>> {
        let entry = self.entries.remove(key)?;
        self.order.remove(key);
        self.bytes -= entry.bytes;
        Some(entry)
    }
}

/// An in-process cache returning shared handles to typed objects.
///
/// Each object has a caller-supplied resident byte charge. Least-recently-used
/// entries are removed when either budget would be exceeded. A retained handle
/// remains valid after removal, replacement, expiration, or eviction.
pub struct ObjectCache<T> {
    state: RwLock<State<T>>,
    max_entries: usize,
    max_bytes: usize,
}

impl<T> ObjectCache<T> {
    /// Creates a cache bounded by resident entry count and charged bytes.
    pub fn new(max_entries: NonZeroUsize, max_bytes: NonZeroUsize) -> Self {
        Self {
            state: RwLock::new(State {
                entries: AHashMap::new(),
                order: CacheKeyOrder::new(),
                bytes: 0,
            }),
            max_entries: max_entries.get(),
            max_bytes: max_bytes.get(),
        }
    }

    /// Looks up a live object and refreshes its position in the eviction order.
    pub fn get(&self, key: &CacheKey) -> Option<Arc<T>> {
        let mut state = self.state.write().expect("object cache poisoned");
        let entry = state.entries.get(key)?;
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
        state.order.move_to_back(key);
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
        if bytes > self.max_bytes {
            return Err((ObjectCacheError::TooLarge, object));
        }
        let mut discarded: SmallVec<[Arc<T>; 4]> = SmallVec::new();
        let mut state = self.state.write().expect("object cache poisoned");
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
        while state.entries.len() >= self.max_entries || state.bytes > self.max_bytes - bytes {
            let State {
                entries,
                order,
                bytes: charged,
            } = &mut *state;
            let key = order.pop_front_shared().expect("nonempty eviction order");
            let entry = entries.remove(key.as_ref()).expect("ordered object");
            *charged -= entry.bytes;
            discarded.push(entry.object);
        }
        let key = shared_key.unwrap_or_else(|| Arc::new(key));
        state.order.push_back_if_absent_shared(Arc::clone(&key));
        state.entries.insert(
            key,
            Entry {
                object,
                bytes,
                expires,
            },
        );
        state.bytes += bytes;
        drop(state);
        drop(discarded);
        Ok(old)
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

#[cfg(test)]
mod tests {
    use super::*;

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
