// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI
//
// A count-min sketch of how often keys are accessed, including keys that are
// not resident.
//
// The cache already knows how often each *resident* entry has been read -- that
// is what `hits` and `hotness` are, and what victim selection scores. What it
// cannot know is how often a key it is about to admit has been read in the
// past, because nothing remembers a key once it has been evicted. So admission
// has no basis on which to decline: every miss is admitted, and a key read once
// evicts one that has been read a hundred times.
//
// This is the structure that answers it. It is the estimator underneath
// CacheLib's MMTinyLFU, whose admission compares the two:
//
//     bool admitToMain(const T& tinyNode, const T& mainNode) const noexcept {
//       auto tinyFreq = accessFreq_.getCount(hashNode(tinyNode));
//       auto mainFreq = accessFreq_.getCount(hashNode(mainNode));
//       ...
//       return tinyFreq > mainFreq;
//     }
//
// A count-min sketch never *under*-counts. Collisions can only inflate an
// estimate, so a key the sketch says is cold really is cold, while one it says
// is hot might be a collision with something hot. That asymmetry is the right
// way round for admission: it errs towards admitting, which is the current
// behaviour, rather than towards rejecting something valuable.

/// How many independent counters each key is hashed to.
///
/// Four is the usual choice for this structure: the estimate is the smallest of
/// the four, so the chance of an inflated answer is the chance of colliding in
/// every one of them at once.
const SKETCH_HASHES: usize = 4;

/// Counters per resident entry.
///
/// The sketch has to be sized for the *key population*, not the resident set --
/// its whole purpose is remembering keys that are no longer resident, so it is
/// oversubscribed by design and sizing it to capacity guarantees collisions.
/// CacheLib sizes from its window, `capacity * windowToCacheSizeRatio`, for the
/// same reason.
///
/// At eight per entry a cache of 1024 estimated only 85% of singleton keys
/// correctly across a key space twice its size, which is too blunt to decide
/// admission with. Thirty-two costs a byte per counter -- 128KiB for a cache
/// holding four thousand values, against the megabytes the values occupy.
const COUNTERS_PER_ENTRY: usize = 32;

/// How many increments before every counter is halved, as a multiple of
/// capacity.
///
/// This is what makes the estimate a *recent* frequency rather than a lifetime
/// one -- without it a key that was hot an hour ago outranks one that is hot
/// now, forever. CacheLib calls the same idea `windowToCacheSizeRatio` and also
/// defaults it to 32.
const WINDOW_TO_CAPACITY_RATIO: u64 = 32;

/// An approximate count of how often each key has been accessed recently.
///
/// Estimates are capped at 255: the question asked of this is only ever "which
/// of these two is hotter", and a key seen 255 times has answered it.
#[derive(Debug)]
pub struct FrequencySketch {
    /// Atomic because the read path records into this while holding the cache
    /// lock shared. Unlike a single global counter these are spread over
    /// `capacity * 32` cells, so two threads collide only on the same key or an
    /// unlucky hash.
    counters: Vec<AtomicU8>,
    /// `counters.len() - 1`, for turning a hash into an index. The length is a
    /// power of two so this is a mask rather than a modulo.
    mask: usize,
    /// Increments since the last halving. Contended, but only one add per
    /// recorded access against four counter updates, and sampling keeps
    /// recorded accesses well below total accesses.
    window: AtomicU64,
    /// Increments at which to halve.
    max_window: u64,
    /// Only one reader sweeps the table; other readers keep recording hits.
    aging: AtomicBool,
}

impl FrequencySketch {
    /// Bytes the counter table occupies.
    ///
    /// Sized once when the sketch is built and never resized, so capacity and
    /// length are the same here.
    pub(crate) fn footprint_bytes(&self) -> usize {
        self.counters.capacity() * std::mem::size_of::<std::sync::atomic::AtomicU8>()
    }

    /// Sizes a sketch for a cache holding roughly `entries` values.
    ///
    /// A capacity of zero still yields a usable sketch -- one counter that
    /// saturates immediately -- rather than an empty one that would panic on
    /// the first index.
    /// A sketch for a cache whose admission filter is off.
    ///
    /// Sized for nothing, because nothing will ask it anything: every use of
    /// the sketch -- recording a hit as well as estimating a frequency -- sits
    /// behind the admission filter's own flag, so while that flag is off this
    /// structure is written to and read by nobody.
    ///
    /// It is the smallest table the mask arithmetic allows rather than an
    /// absent one, so the field stays a `FrequencySketch` and the three places
    /// that use it need no unwrapping. Thirty-two counters, against the half a
    /// gibibyte a full one costs for a gibibyte of capacity.
    pub fn unsized_until_enabled() -> Self {
        Self::with_capacity(0)
    }

    /// What a sketch for this many entries would occupy, without building
            /// one.
    ///
    /// So a caller deciding whether to re-size can tell first whether
    /// re-sizing would change anything.
    pub(crate) fn bytes_for(entries: usize) -> usize {
        (entries.max(1) * COUNTERS_PER_ENTRY).next_power_of_two()
            * std::mem::size_of::<AtomicU8>()
    }

    pub fn with_capacity(entries: usize) -> Self {
        let width = (entries.max(1) * COUNTERS_PER_ENTRY).next_power_of_two();
        Self {
            counters: (0..width).map(|_| AtomicU8::new(0)).collect(),
            mask: width - 1,
            window: AtomicU64::new(0),
            max_window: (entries.max(1) as u64).saturating_mul(WINDOW_TO_CAPACITY_RATIO),
            aging: AtomicBool::new(false),
        }
    }

    /// The four positions this key hashes to.
    ///
    /// Every field of the key, because the cache tells these keys apart and an
    /// estimator that cannot is answering a different question from the one it
    /// is asked. Reading `record_key` alone gave one estimate to every page of
    /// a segment, every field of a hash, and the same record in every shard --
    /// so a sequential scan over one segment raised the estimate as it went and
    /// the pages it had not reached yet arrived looking like the hottest keys
    /// in the cache. Measured: 196 of 200 scanned pages admitted over a
    /// resident set read eighty times.
    ///
    /// Chained rather than concatenated. `xxh32` mixes each input's length into
    /// its result, so seeding each field's hash with the last one's output
    /// tells apart the same bytes divided differently, and it costs no buffer
    /// on a path where building one would be the expensive part. A collision
    /// here only inflates an estimate, which is the direction this structure is
    /// already allowed to be wrong in.
    ///
    /// `h1 + i * h2` from the resulting pair behaves like `i` independent hash
    /// functions for this purpose (Kirsch and Mitzenmacher), which is how
    /// production Bloom filters and sketches are built.
    fn positions(&self, key: &CacheKey) -> [usize; SKETCH_HASHES] {
        let (first, step) = frequency_hash_parts(key);
        let mut out = [0_usize; SKETCH_HASHES];
        for (row, slot) in out.iter_mut().enumerate() {
            *slot = first.wrapping_add(row.wrapping_mul(step)) & self.mask;
        }
        out
    }

    /// Records one access. Safe while holding the cache lock shared.
    pub fn record(&self, key: &CacheKey) {
        self.record_positions(self.positions(key));
    }

    /// Records repeated accesses while hashing the key only once.
    /// Counter saturation and aging match repeated `record` calls when isolated.
    /// Concurrent aging remains approximate, as with individual updates.
    pub fn record_many(&self, key: &CacheKey, mut count: u64) {
        if count == 0 {
            return;
        }
        let positions = self.positions(key);
        if count == 1 {
            self.record_positions(positions);
            return;
        }
        while count != 0 {
            // Stop at the next decay boundary instead of aging a whole batch once.
            // A concurrent sweep must never make this writer wait for ownership.
            let remaining = self.max_window.saturating_sub(self.window.load(Ordering::Relaxed));
            let batch = count.min(remaining.max(1));
            let increment = batch.min(u8::MAX as u64) as u8;
            for position in positions {
                #[allow(deprecated)]
                let _ = self.counters[position].fetch_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |value| (value != u8::MAX).then_some(value.saturating_add(increment)),
                );
            }
            self.window.fetch_add(batch, Ordering::Relaxed);
            if self.window.load(Ordering::Relaxed) >= self.max_window {
                self.decay();
            }
            count -= batch;
        }
    }

    fn record_positions(&self, positions: [usize; SKETCH_HASHES]) {
        for position in positions {
            // A counter at its maximum is not written at all -- `fetch_update`
            // returns without a store when the closure declines. The keys that
            // would contend are the hot ones, and the hot ones are the ones
            // that saturate, so the contention removes itself.
            // Deprecated on newer toolchains, renamed to `try_update`, which
            // this crate's MSRV of 1.88 does not have.
            #[allow(deprecated)]
            let _ = self.counters[position].fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |count| {
                    if count == u8::MAX {
                        None
                    } else {
                        Some(count + 1)
                    }
                },
            );
        }
        self.window.fetch_add(1, Ordering::Relaxed);
        if self.window.load(Ordering::Relaxed) >= self.max_window {
            self.decay();
        }
    }

    /// How often this key has been accessed recently, never underestimated.
    pub fn estimate(&self, key: &CacheKey) -> u8 {
        self.positions(key)
            .into_iter()
            .map(|position| self.counters[position].load(Ordering::Relaxed))
            .min()
            .unwrap_or(0)
    }

    /// Halves every counter, and the window with it.
    ///
    /// Halving rather than clearing keeps the ordering between keys: something
    /// seen a hundred times still outranks something seen twice afterwards,
    /// which a reset would throw away.
    fn decay(&self) {
        if self
            .aging
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        // A reader may have observed the threshold before another sweep finished.
        if self.window.load(Ordering::Relaxed) < self.max_window {
            self.aging.store(false, Ordering::Release);
            return;
        }
        for counter in &self.counters {
            #[allow(deprecated)]
            let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count != 0).then_some(count >> 1)
            });
        }
        #[allow(deprecated)]
        let _ = self.window.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            Some(count >> 1)
        });
        self.aging.store(false, Ordering::Release);
    }

    /// Counters held, for tests and for reporting memory use.
    pub fn width(&self) -> usize {
        self.counters.len()
    }

    /// Accesses recorded since the last halving.
    pub fn window(&self) -> u64 {
        self.window.load(Ordering::Relaxed)
    }
}

fn frequency_hash_parts(key: &CacheKey) -> (usize, usize) {
    let mut identity = xxh32_with_seed(key.namespace.as_bytes(), 0);
    identity = xxh32_with_seed(&key.shard_id.to_le_bytes(), identity);
    identity = xxh32_with_seed(key.record_key.as_bytes(), identity);
    let first = xxh32_with_seed(key.selector.as_bytes(), identity) as usize;
    // An odd stride keeps the row positions distinct in the shared table.
    let step = (xxh32_with_seed(key.selector.as_bytes(), identity ^ 0x9E37_79B9) as usize) | 1;
    (first, step)
}

/// TinyLFU updates happen with exclusive cache ownership. Its four rows use
/// ordinary counters and age at the same resident-count thresholds as CacheLib.
#[derive(Debug)]
struct TinyLfuFrequency {
    rows: [Vec<u32>; SKETCH_HASHES],
    capacity: usize,
    window: u64,
    max_window: u64,
}

impl TinyLfuFrequency {
    fn new(entries: usize) -> Self {
        let capacity = entries.max(100);
        let max_window = (capacity as u64).saturating_mul(WINDOW_TO_CAPACITY_RATIO);
        let width = ((std::f64::consts::E * max_window as f64 / 5.0) as usize).next_power_of_two();
        Self {
            rows: std::array::from_fn(|_| vec![0; width]),
            capacity,
            window: 0,
            max_window,
        }
    }

    fn grow_for_residents(&mut self, residents: usize) {
        if residents >= self.capacity.saturating_mul(2) {
            *self = Self::new(residents);
        }
    }

    fn record(&mut self, key: &CacheKey) {
        self.record_with_estimate::<false>(key);
    }

    fn record_with_estimate<const ESTIMATE: bool>(&mut self, key: &CacheKey) -> u32 {
        let (first, step) = frequency_hash_parts(key);
        let mask = self.rows[0].len() - 1;
        let mut previous = u32::MAX;
        for (row, counters) in self.rows.iter_mut().enumerate() {
            let index = first.wrapping_add(row.wrapping_mul(step)) & mask;
            let count = &mut counters[index];
            if ESTIMATE {
                previous = previous.min(*count);
            }
            *count = count.saturating_add(1);
        }
        self.window += 1;
        if self.window == self.max_window {
            self.window >>= 1;
            for count in self.rows.iter_mut().flatten() {
                *count >>= 1;
            }
        }
        previous
    }

    fn estimate(&self, key: &CacheKey) -> u32 {
        let (first, step) = frequency_hash_parts(key);
        let mask = self.rows[0].len() - 1;
        self.rows.iter().enumerate()
            .map(|(row, counters)| counters[first.wrapping_add(row.wrapping_mul(step)) & mask])
            .min()
            .unwrap_or(0)
    }

    fn footprint_bytes(&self) -> usize {
        self.rows.iter().map(Vec::capacity).sum::<usize>() * std::mem::size_of::<u32>()
    }
}
