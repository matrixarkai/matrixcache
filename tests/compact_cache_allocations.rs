// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use matrixcache::{FixedCompactCache, FixedCompactSet};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;
use std::num::NonZeroUsize;

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

#[test]
fn fixed_bucket_reuses_storage_after_construction() {
    let cache = FixedCompactCache::new(NonZeroUsize::MIN);
    let region = Region::new(GLOBAL);
    for key in 1..=8 {
        assert_eq!(cache.set(key, key), FixedCompactSet::Inserted);
    }
    assert_eq!(cache.get(&1), Some(1));
    assert_eq!(cache.peek(&2), Some(2));
    assert_eq!(cache.set(9, 9), FixedCompactSet::Evicted(2, 2));
    assert_eq!(cache.set(1, 11), FixedCompactSet::Replaced(1));
    assert_eq!(cache.remove(&1), Some(11));
    assert_eq!(cache.peek(&1), None);
    let stats = region.change();
    assert_eq!(stats.allocations, 0);
    assert_eq!(stats.reallocations, 0);
    assert_eq!(stats.deallocations, 0);
}
