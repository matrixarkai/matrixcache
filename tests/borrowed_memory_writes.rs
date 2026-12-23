// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use matrixcache::{CacheKey, CacheOptions, MultiLayerCache};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

#[test]
fn borrowed_memory_writes_skip_staging_allocations_and_preserve_admission() {
    let cache = MultiLayerCache::with_options(CacheOptions::new(8 << 20, 0, 0));
    cache.start().unwrap();
    let mut payload = vec![0xd4; 2 << 20];
    let legacy_key = CacheKey::hash(1, "legacy", "value");
    let borrowed_key = CacheKey::hash(1, "borrowed", "value");
    let legacy = Region::new(GLOBAL);
    cache.put_memory_only(legacy_key.clone(), payload.to_vec());
    let legacy_bytes = legacy.change().bytes_allocated;
    let borrowed = Region::new(GLOBAL);
    cache.put_memory_only_slice(borrowed_key.clone(), &payload);
    let borrowed_bytes = borrowed.change().bytes_allocated;
    assert_eq!(cache.get_memory(&borrowed_key), cache.get_memory(&legacy_key));
    payload[0] = 0x80;
    assert_eq!(cache.get_memory_shared(&borrowed_key).unwrap()[0], 0xd4);
    assert!(legacy_bytes >= borrowed_bytes + payload.len() - 64 * 1024);

    let oversized = vec![0xef; 9 << 20];
    let rejected_key = CacheKey::hash(1, "oversized", "value");
    let before = cache.stats();
    let rejected = Region::new(GLOBAL);
    cache.put_memory_only_slice(rejected_key.clone(), &oversized);
    assert!(rejected.change().bytes_allocated < 64 * 1024);
    assert!(cache.get_memory(&rejected_key).is_none());
    assert_eq!(cache.stats().refill_failures, before.refill_failures + 1);
    eprintln!(
        "2 MiB memory-only write allocated {legacy_bytes} bytes before and {borrowed_bytes} with a slice"
    );

    #[cfg(feature = "rocksdb-ssd")]
    {
        use matrixcache::{CacheReadTier, CacheTier};
        let directory = tempfile::tempdir().unwrap();
        let cache = MultiLayerCache::with_options(
            CacheOptions::new(8 << 20, 0, 32 << 20)
                .with_ssd_paths([directory.path().join("ssd")]),
        );
        cache.start().unwrap();
        let control_key = CacheKey::hash(1, "ssd-control", "value");
        cache.put_bypass_storage_for_tier(CacheTier::Ssd, control_key.clone(), oversized.clone()).unwrap();
        assert_eq!(cache.peek_tier(&control_key), Some(CacheReadTier::Ssd));
        cache.put_memory_only_slice(rejected_key.clone(), &oversized);
        assert_eq!(cache.peek_tier(&rejected_key), None);
        cache.put_memory_only_slice(borrowed_key.clone(), &payload);
        assert_eq!(cache.peek_tier(&borrowed_key), Some(CacheReadTier::Memory));
    }
}
