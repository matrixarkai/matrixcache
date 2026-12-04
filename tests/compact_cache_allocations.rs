// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use matrixcache::{
    CompactPurge, FixedCompactCache, FixedCompactSet, VariableCompactCache, VariableCompactSet,
};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;
use std::num::{NonZeroU8, NonZeroUsize};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

#[test]
fn compact_buckets_reuse_storage_after_construction() {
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
    assert!(cache.purge(|_, _| CompactPurge::Remove));
    let stats = region.change();
    assert_eq!(stats.allocations, 0);
    assert_eq!(stats.reallocations, 0);
    assert_eq!(stats.deallocations, 0);

    let cache = VariableCompactCache::new(NonZeroUsize::MIN, NonZeroU8::new(64).unwrap());
    let region = Region::new(GLOBAL);
    for key in 1..=4u32 {
        assert_eq!(cache.set(key, &[key as u8; 8]).unwrap().evicted, 0);
    }
    assert_eq!(
        cache.set(4, &[55; 40]).unwrap(),
        VariableCompactSet {
            replaced: true,
            evicted: 2,
        },
    );
    let mut output = [0; 64];
    assert_eq!(cache.get_into(&4, &mut output), Ok(Some(40)));
    assert_eq!(cache.remove(&4, Some(&mut output)), Ok(Some(40)));
    assert_eq!(cache.peek_into(&3, &mut output), Ok(Some(8)));
    assert_eq!(&output[..8], &[3; 8]);
    assert!(cache.purge(|_, _| CompactPurge::Remove));
    let stats = region.change();
    assert_eq!(stats.allocations, 0);
    assert_eq!(stats.reallocations, 0);
    assert_eq!(stats.deallocations, 0);
}
