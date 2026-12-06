// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use matrixcache::{CacheKey, ObjectCache, ShardedObjectCache};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;
use std::num::NonZeroUsize;
use std::sync::Arc;

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

#[test]
fn resident_hits_clone_the_handle_without_allocating() {
    let cache = ObjectCache::new(
        NonZeroUsize::new(8).unwrap(),
        NonZeroUsize::new(64).unwrap(),
    );
    let keys: Vec<_> = (1..=8)
        .map(|key| CacheKey::string(0, &key.to_string()))
        .collect();
    for (key, value) in keys.iter().zip(1..=8) {
        cache
            .insert(
                key.clone(),
                Arc::new(value),
                NonZeroUsize::new(4).unwrap(),
                None,
            )
            .unwrap();
    }
    let region = Region::new(GLOBAL);
    for _ in 0..128 {
        for (key, value) in keys.iter().zip(1..=8) {
            assert_eq!(cache.get(key).as_deref(), Some(&value));
            assert_eq!(cache.inspect(key).as_deref(), Some(&value));
        }
    }
    let stats = region.change();
    assert_eq!(stats.allocations, 0);
    assert_eq!(stats.reallocations, 0);
    assert_eq!(stats.deallocations, 0);

    let sharded = ShardedObjectCache::new(
        NonZeroUsize::new(2).unwrap(),
        NonZeroUsize::new(16).unwrap(),
        NonZeroUsize::new(64).unwrap(),
    )
    .unwrap();
    for (key, value) in keys.iter().zip(1..=8) {
        sharded
            .insert(
                key.clone(),
                Arc::new(value),
                NonZeroUsize::new(4).unwrap(),
                None,
            )
            .unwrap();
    }
    let region = Region::new(GLOBAL);
    for _ in 0..128 {
        for (key, value) in keys.iter().zip(1..=8) {
            assert_eq!(sharded.get(key).as_deref(), Some(&value));
            assert_eq!(sharded.inspect(key).as_deref(), Some(&value));
        }
    }
    let stats = region.change();
    assert_eq!(stats.allocations, 0);
    assert_eq!(stats.reallocations, 0);
    assert_eq!(stats.deallocations, 0);
}
