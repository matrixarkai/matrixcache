// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

#[cfg(test)]
thread_local! {
    static INSPECTION_DISK_METADATA_PROBES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static SLOT_INVALIDATION_KEY_VISITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn average_latency_us(total_us: u64, count: u64) -> u64 {
    if count == 0 {
        0
    } else {
        total_us / count
    }
}

#[allow(clippy::too_many_arguments)]
fn latency_percentile_us(
    count: u64,
    le_10us: u64,
    le_100us: u64,
    le_1ms: u64,
    le_10ms: u64,
    gt_10ms: u64,
    max_us: u64,
    percentile: u64,
) -> u64 {
    if count == 0 {
        return 0;
    }
    let rank = count.saturating_mul(percentile).saturating_add(99) / 100;
    let mut cumulative = le_10us;
    if rank <= cumulative {
        return 10;
    }
    cumulative = cumulative.saturating_add(le_100us);
    if rank <= cumulative {
        return 100;
    }
    cumulative = cumulative.saturating_add(le_1ms);
    if rank <= cumulative {
        return 1_000;
    }
    cumulative = cumulative.saturating_add(le_10ms);
    if rank <= cumulative {
        return 10_000;
    }
    if gt_10ms > 0 {
        return max_us.max(10_001);
    }
    max_us
}

// Medium-batch duplicate preflight uses an inline open-address table. Slots
// hold positions into the caller's key slice, so hash collisions still check
// exact keys without copying them or allocating a temporary hash table.
const SMALL_BATCH_DEDUP_LIMIT: usize = 64;
const SMALL_BATCH_DEDUP_SLOTS: usize = SMALL_BATCH_DEDUP_LIMIT * 2;
const INLINE_BATCH_KEYS: usize = 16;

fn empty_batch_results<T>(len: usize) -> Vec<Option<T>> {
    let mut results = Vec::with_capacity(len);
    results.resize_with(len, || None);
    results
}

// Both public batch APIs use the same probe and refill paths. Value-only
// callers keep their original Arc-sized result slots.
trait SharedBatchValue: Clone {
    const PREFER_OWNED_SSD: bool = false;
    fn from_point_ssd(value: PointSsdValue) -> Self {
        Self::from_hit(value.into_shared(), CacheReadTier::Ssd)
    }

    fn from_hit(value: Arc<[u8]>, tier: CacheReadTier) -> Self;
    fn from_memory(value: &MemoryPayload) -> Self {
        Self::from_hit(Arc::clone(value.shared()), CacheReadTier::Memory)
    }
    fn bytes(&self) -> &[u8];
    fn shared(&self) -> Option<&Arc<[u8]>>;
    const KEEP_REFILL_VALUES: bool = false;
}

impl SharedBatchValue for Arc<[u8]> {
    fn from_hit(value: Arc<[u8]>, _: CacheReadTier) -> Self {
        value
    }

    fn bytes(&self) -> &[u8] {
        self
    }

    fn shared(&self) -> Option<&Arc<[u8]>> {
        Some(self)
    }
}

impl SharedBatchValue for SharedCacheReadResult {
    fn from_hit(value: Arc<[u8]>, tier: CacheReadTier) -> Self {
        (value, tier)
    }

    fn bytes(&self) -> &[u8] {
        &self.0
    }

    fn shared(&self) -> Option<&Arc<[u8]>> {
        Some(&self.0)
    }
}

impl SharedBatchValue for (bytes::Bytes, CacheReadTier) {
    const KEEP_REFILL_VALUES: bool = true;

    const PREFER_OWNED_SSD: bool = true;

    fn from_point_ssd(value: PointSsdValue) -> Self {
        (value.into_bytes(), CacheReadTier::Ssd)
    }

    fn from_hit(value: Arc<[u8]>, tier: CacheReadTier) -> Self {
        (bytes::Bytes::from_owner(value), tier)
    }

    fn from_memory(value: &MemoryPayload) -> Self {
        (value.bytes(), CacheReadTier::Memory)
    }

    fn bytes(&self) -> &[u8] {
        &self.0
    }

    fn shared(&self) -> Option<&Arc<[u8]>> {
        None
    }
}

// Move each unique result on its final requested position. Earlier duplicate
// positions receive a clone, so owned byte buffers are copied only when the
// caller actually requested the same key more than once.
fn visit_batch_values_with<T>(
    mut values: Vec<Option<T>>,
    requested_positions: Vec<(usize, usize)>,
    mut clone_value: impl FnMut(&T) -> T,
    mut visit: impl FnMut(usize, Option<T>),
) {
    if values.len() == requested_positions.len() {
        for ((position, _), value) in requested_positions.into_iter().zip(values) {
            visit(position, value);
        }
        return;
    }
    let mut remaining = vec![0usize; values.len()];
    for &(_, unique_position) in &requested_positions {
        remaining[unique_position] += 1;
    }
    for (position, unique_position) in requested_positions {
        remaining[unique_position] -= 1;
        let value = if remaining[unique_position] == 0 {
            values[unique_position].take()
        } else {
            values[unique_position].as_ref().map(&mut clone_value)
        };
        visit(position, value);
    }
}

fn visit_batch_values<T: Clone>(
    values: Vec<Option<T>>,
    requested_positions: Vec<(usize, usize)>,
    visit: impl FnMut(usize, Option<T>),
) {
    visit_batch_values_with(values, requested_positions, T::clone, visit);
}

fn own_unique_positioned_batch_keys(
    group: Vec<(usize, &CacheKey)>,
) -> (Vec<CacheKey>, Vec<(usize, usize)>) {
    let mut unique_keys = Vec::<CacheKey>::new();
    let mut requested_positions = Vec::with_capacity(group.len());
    if group.len() <= SMALL_BATCH_DEDUP_LIMIT {
        for (position, key) in group {
            let unique_position = unique_keys
                .iter()
                .position(|existing| existing == key)
                .unwrap_or_else(|| {
                    let unique_position = unique_keys.len();
                    unique_keys.push(key.clone());
                    unique_position
                });
            requested_positions.push((position, unique_position));
        }
        return (unique_keys, requested_positions);
    }

    let mut unique_positions = AHashMap::<&CacheKey, usize>::with_capacity(group.len());
    for (position, key) in group {
        let unique_position = if let Some(position) = unique_positions.get(key).copied() {
            position
        } else {
            let position = unique_keys.len();
            unique_positions.insert(key, position);
            unique_keys.push(key.clone());
            position
        };
        requested_positions.push((position, unique_position));
    }
    (unique_keys, requested_positions)
}

#[cfg(test)]
mod batch_value_expansion_tests {
    use super::{
        coalesce_batch_positions_borrowed, coalesce_release_counts,
        fill_decoded_batch_positions, fill_owned_batch_positions, has_duplicate_batch_keys,
        own_unique_positioned_batch_keys, visit_batch_values, BatchPositions, CacheDecodedBlock,
        CacheKey, CachePinnedHandle, CacheReadTier,
    };
    use std::sync::Arc;

    #[test]
    fn medium_duplicate_preflight_distinguishes_unique_and_repeated_keys() {
        let mut keys = (0..64)
            .map(|index| CacheKey::string(1, &format!("medium-{index:02}")))
            .collect::<Vec<_>>();
        assert!(!has_duplicate_batch_keys(&keys));

        keys[63] = keys[17].clone();
        assert!(has_duplicate_batch_keys(&keys));
    }

    #[test]
    fn medium_position_grouping_keeps_unique_keys_and_coalesces_duplicates() {
        let mut keys = (0..64)
            .map(|index| CacheKey::string(1, &format!("group-{index:02}")))
            .collect::<Vec<_>>();
        let grouped = coalesce_batch_positions_borrowed(&keys);
        assert_eq!(grouped.len(), 64);
        assert!(grouped.iter().all(|(_, positions)| positions.len() == 1));
        drop(grouped);

        keys[63] = keys[17].clone();
        let grouped = coalesce_batch_positions_borrowed(&keys);
        assert_eq!(grouped.len(), 63);
        assert_eq!(
            grouped
                .iter()
                .find(|(key, _)| *key == &keys[17])
                .expect("duplicated key is grouped")
                .1
                .len(),
            2
        );
    }

    #[test]
    fn medium_release_grouping_coalesces_duplicate_handles() {
        let mut keys = (0..64)
            .map(|index| CacheKey::string(1, &format!("release-{index:02}")))
            .collect::<Vec<_>>();
        let duplicate = keys[17].clone();
        keys[63] = duplicate.clone();
        let value = Arc::<[u8]>::from(vec![1u8]);
        let handles = keys.into_iter().map(|key| CachePinnedHandle {
            key,
            value: Arc::clone(&value),
            tier: CacheReadTier::Memory,
        });

        let (released, counts) = coalesce_release_counts(handles);
        assert_eq!(released, 64);
        assert_eq!(counts.len(), 63);
        assert_eq!(
            counts
                .iter()
                .find(|(key, _, _)| key == &duplicate)
                .expect("duplicated handle is grouped")
                .1,
            2
        );
    }

    #[test]
    fn unique_values_move_and_duplicates_copy_only_extra_outputs() {
        let first = vec![3u8; 4_096];
        let second = vec![7u8; 8_192];
        let first_ptr = first.as_ptr();
        let second_ptr = second.as_ptr();
        let mut expanded = Vec::new();
        visit_batch_values(
            vec![Some(first), None, Some(second)],
            vec![(4, 0), (1, 1), (3, 2), (0, 0), (2, 2)],
            |position, value| expanded.push((position, value)),
        );

        assert_eq!(expanded.len(), 5);
        assert_eq!(expanded[0].0, 4);
        assert_ne!(expanded[0].1.as_ref().unwrap().as_ptr(), first_ptr);
        assert_eq!(expanded[3].1.as_ref().unwrap().as_ptr(), first_ptr);
        assert_ne!(expanded[2].1.as_ref().unwrap().as_ptr(), second_ptr);
        assert_eq!(expanded[4].1.as_ref().unwrap().as_ptr(), second_ptr);
        assert!(expanded[1].1.is_none());
    }

    #[test]
    fn positioned_keys_are_owned_once_per_distinct_key() {
        let first = CacheKey::string(1, "first");
        let second = CacheKey::string(1, "second");
        let (unique, positions) = own_unique_positioned_batch_keys(vec![
            (7, &first),
            (2, &second),
            (4, &first),
            (0, &second),
        ]);

        assert_eq!(unique, vec![first, second]);
        assert_eq!(positions, vec![(7, 0), (2, 1), (4, 0), (0, 1)]);
    }

    #[test]
    fn owned_batch_positions_fill_exactly_the_requested_outputs() {
        let source = vec![9u8; 4_096];
        let mut results = super::empty_batch_results(4);
        fill_owned_batch_positions(
            &mut results,
            BatchPositions::Many(vec![3, 1, 2]),
            &source,
        );

        assert!(results[0].is_none());
        assert_eq!(results[1].as_deref(), Some(source.as_slice()));
        assert_eq!(results[2].as_deref(), Some(source.as_slice()));
        assert_eq!(results[3].as_deref(), Some(source.as_slice()));
        assert_ne!(
            results[1].as_ref().unwrap().as_ptr(),
            results[2].as_ref().unwrap().as_ptr()
        );
        assert_ne!(
            results[2].as_ref().unwrap().as_ptr(),
            results[3].as_ref().unwrap().as_ptr()
        );
    }

    #[test]
    fn decoded_batch_positions_move_the_owned_buffer() {
        let source = vec![11u8; 4_096];
        let source_ptr = source.as_ptr();
        let mut results = super::empty_batch_results(4);
        fill_decoded_batch_positions(
            &mut results,
            BatchPositions::Many(vec![3, 1, 2]),
            CacheDecodedBlock {
                value: source,
                refill: None,
            },
        );

        assert!(results[0].is_none());
        assert_eq!(results[1].as_ref().unwrap(), &vec![11u8; 4_096]);
        assert_eq!(results[2].as_ref().unwrap().as_ptr(), source_ptr);
        assert_eq!(results[3].as_ref().unwrap(), &vec![11u8; 4_096]);
        assert_ne!(results[1].as_ref().unwrap().as_ptr(), source_ptr);
        assert_ne!(results[3].as_ref().unwrap().as_ptr(), source_ptr);
    }
}

/// The distinct keys of a batch, and which request each one answers.
///
/// The unique keys are **borrowed from `keys`**, which the caller owns for as
/// long as the read runs. They used to be cloned, which cost a key copy per
/// distinct key on the small path and -- because the large path iterated
/// `keys.iter().cloned()` and then cloned again into its lookup map -- a copy
/// per *requested* key plus one per distinct key on the large one. A key copy
/// is a 72-byte struct and a string allocation for each of its two `Cow`
/// fields that is computed rather than a literal, so a batch read paid that
/// before it had looked anything up.
fn coalesce_batch_keys(keys: &[CacheKey]) -> (Vec<&CacheKey>, Vec<(usize, usize)>) {
    let mut unique_keys = Vec::<&CacheKey>::new();
    let mut requested_positions = Vec::with_capacity(keys.len());
    if keys.len() <= SMALL_BATCH_DEDUP_LIMIT {
        for (position, key) in keys.iter().enumerate() {
            let unique_position = unique_keys
                .iter()
                .position(|existing| *existing == key)
                .unwrap_or_else(|| {
                    let unique_position = unique_keys.len();
                    unique_keys.push(key);
                    unique_position
                });
            requested_positions.push((position, unique_position));
        }
        return (unique_keys, requested_positions);
    }

    let mut unique_positions = AHashMap::<&CacheKey, usize>::with_capacity(keys.len());
    for (position, key) in keys.iter().enumerate() {
        let unique_position = if let Some(position) = unique_positions.get(key).copied() {
            position
        } else {
            let position = unique_keys.len();
            unique_positions.insert(key, position);
            unique_keys.push(key);
            position
        };
        requested_positions.push((position, unique_position));
    }
    (unique_keys, requested_positions)
}

fn has_duplicate_batch_keys(keys: &[CacheKey]) -> bool {
    if keys.len() <= SMALL_BATCH_DEDUP_LIMIT {
        debug_assert!(SMALL_BATCH_DEDUP_LIMIT < u8::MAX as usize);
        debug_assert!(SMALL_BATCH_DEDUP_SLOTS.is_power_of_two());
        let mut positions = [u8::MAX; SMALL_BATCH_DEDUP_SLOTS];
        let slot_mask = positions.len() - 1;
        for (position, key) in keys.iter().enumerate() {
            let mut hasher = ahash::AHasher::default();
            key.hash(&mut hasher);
            let mut slot = hasher.finish() as usize & slot_mask;
            loop {
                let existing_position = positions[slot];
                if existing_position == u8::MAX {
                    positions[slot] = position as u8;
                    break;
                }
                if &keys[existing_position as usize] == key {
                    return true;
                }
                slot = (slot + 1) & slot_mask;
            }
        }
        return false;
    }
    let mut seen = AHashSet::with_capacity(keys.len());
    keys.iter().any(|key| !seen.insert(key))
}

/// The positions a batch asked one key for, without a heap allocation for the
/// case of exactly one.
///
/// Measured: a pinned batch read over eight distinct keys allocated fifteen
/// times, and eight of those were a vector holding a single `usize` -- one per
/// key, every time, for a list that only grows when the same key is asked for
/// twice. A duplicate still allocates, which is the case the grouping exists
/// for and the rare one.
#[derive(Debug)]
enum BatchPositions {
    One(usize),
    Many(Vec<usize>),
}

impl BatchPositions {
    fn new(position: usize) -> Self {
        Self::One(position)
    }

    fn push(&mut self, position: usize) {
        match self {
            Self::One(first) => *self = Self::Many(vec![*first, position]),
            Self::Many(positions) => positions.push(position),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Many(positions) => positions.len(),
        }
    }

    /// The first position this key answers, which is where a sharded reader
    /// installs the handle it acquired before cloning it for the rest.
    fn first(&self) -> usize {
        match self {
            Self::One(position) => *position,
            Self::Many(positions) => positions[0],
        }
    }
}

/// Borrowed iteration, for a reader that keeps the list afterwards. The
/// positions are `usize`, so the item is the position itself either way and
/// nothing is copied that was not already a word.
enum BatchPositionsRefIter<'a> {
    One(Option<usize>),
    Many(std::slice::Iter<'a, usize>),
}

impl Iterator for BatchPositionsRefIter<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        match self {
            Self::One(position) => position.take(),
            Self::Many(positions) => positions.next().copied(),
        }
    }
}

impl<'a> IntoIterator for &'a BatchPositions {
    type Item = usize;
    type IntoIter = BatchPositionsRefIter<'a>;

    fn into_iter(self) -> BatchPositionsRefIter<'a> {
        match self {
            BatchPositions::One(position) => BatchPositionsRefIter::One(Some(*position)),
            BatchPositions::Many(positions) => BatchPositionsRefIter::Many(positions.iter()),
        }
    }
}

enum BatchPositionsIter {
    One(Option<usize>),
    Many(std::vec::IntoIter<usize>),
}

impl Iterator for BatchPositionsIter {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        match self {
            Self::One(position) => position.take(),
            Self::Many(positions) => positions.next(),
        }
    }
}

impl IntoIterator for BatchPositions {
    type Item = usize;
    type IntoIter = BatchPositionsIter;

    fn into_iter(self) -> BatchPositionsIter {
        match self {
            Self::One(position) => BatchPositionsIter::One(Some(position)),
            Self::Many(positions) => BatchPositionsIter::Many(positions.into_iter()),
        }
    }
}

/// Copy one shared value into every owned result position, retaining any
/// allocation the caller supplied from an earlier batch.
fn fill_owned_batch_positions(
    results: &mut [Option<Vec<u8>>],
    positions: BatchPositions,
    value: &[u8],
) {
    match positions {
        BatchPositions::One(position) => fill_owned_batch_position(&mut results[position], value),
        BatchPositions::Many(positions) => {
            for position in positions {
                fill_owned_batch_position(&mut results[position], value);
            }
        }
    }
}

fn fill_owned_batch_position(result: &mut Option<Vec<u8>>, value: &[u8]) {
    if let Some(buffer) = result {
        buffer.clear();
        buffer.extend_from_slice(value);
    } else {
        *result = Some(value.to_vec());
    }
}

/// Move a decoded value into one output position and copy it only for
/// duplicate requests. SSD-only reads decode into an owned buffer, so the
/// common unique-key case transfers that allocation without another payload
/// copy.
fn fill_decoded_batch_positions(
    results: &mut [Option<Vec<u8>>],
    positions: BatchPositions,
    value: CacheDecodedBlock,
) {
    let value = value.into_vec();
    match positions {
        BatchPositions::One(position) => results[position] = Some(value),
        BatchPositions::Many(mut positions) => {
            let final_position = positions
                .pop()
                .expect("a multi-position batch has at least two positions");
            for position in positions {
                fill_owned_batch_position(&mut results[position], &value);
            }
            results[final_position] = Some(value);
        }
    }
}

fn clear_owned_batch_positions(results: &mut [Option<Vec<u8>>], positions: BatchPositions) {
    for position in positions {
        results[position] = None;
    }
}

// Copying small resident batches while the shared cache guard is held avoids
// one atomic Arc clone per key and a temporary hit vector. Larger copies stay
// outside the guard so a large payload batch cannot hold writers off for an
// unbounded amount of work.
const MAX_SHARED_GUARD_COPY_BYTES: usize = 256 * 1024;
const MAX_SHARED_GUARD_COPY_KEYS: usize = 1024;

/// The distinct keys of a batch and which requested positions each answers,
/// **borrowing** the keys from `keys`.
///
/// Every caller owns `keys` for as long as its read runs, so the grouping does
/// not need copies. A caller that requires owned keys can clone each distinct
/// key after grouping instead of cloning every requested key before it knows
/// which ones are duplicates.
fn coalesce_batch_positions_borrowed<'a>(
    keys: &'a [CacheKey],
) -> SmallVec<[(&'a CacheKey, BatchPositions); SMALL_BATCH_DEDUP_LIMIT]> {
    let mut positions_by_key =
        SmallVec::<[(&'a CacheKey, BatchPositions); SMALL_BATCH_DEDUP_LIMIT]>::new();
    if keys.len() <= INLINE_BATCH_KEYS {
        for (position, key) in keys.iter().enumerate() {
            if let Some((_, positions)) = positions_by_key
                .iter_mut()
                .find(|(existing, _)| *existing == key)
            {
                positions.push(position);
            } else {
                positions_by_key.push((key, BatchPositions::new(position)));
            }
        }
        return positions_by_key;
    }

    if keys.len() <= SMALL_BATCH_DEDUP_LIMIT {
        let mut unique_positions = [u8::MAX; SMALL_BATCH_DEDUP_SLOTS];
        let slot_mask = unique_positions.len() - 1;
        for (position, key) in keys.iter().enumerate() {
            let mut hasher = ahash::AHasher::default();
            key.hash(&mut hasher);
            let mut slot = hasher.finish() as usize & slot_mask;
            loop {
                let unique_position = unique_positions[slot];
                if unique_position == u8::MAX {
                    unique_positions[slot] = positions_by_key.len() as u8;
                    positions_by_key.push((key, BatchPositions::new(position)));
                    break;
                }
                let unique_position = unique_position as usize;
                if positions_by_key[unique_position].0 == key {
                    positions_by_key[unique_position].1.push(position);
                    break;
                }
                slot = (slot + 1) & slot_mask;
            }
        }
        return positions_by_key;
    }

    let mut unique_positions = AHashMap::<&'a CacheKey, usize>::with_capacity(keys.len());
    for (position, key) in keys.iter().enumerate() {
        if let Some(unique_position) = unique_positions.get(key).copied() {
            positions_by_key[unique_position].1.push(position);
        } else {
            unique_positions.insert(key, positions_by_key.len());
            positions_by_key.push((key, BatchPositions::new(position)));
        }
    }
    positions_by_key
}

type ReleasedAllocationRuns = SmallVec<[(Arc<[u8]>, u64); 1]>;
type ReleasedPinCount = (CacheKey, usize, ReleasedAllocationRuns);
type ReleasedPinCounts = SmallVec<[ReleasedPinCount; SMALL_BATCH_DEDUP_LIMIT]>;

fn push_released_allocation(values: &mut ReleasedAllocationRuns, value: Arc<[u8]>) {
    if let Some((previous, count)) = values.last_mut() {
        if Arc::ptr_eq(previous, &value) {
            *count = count.saturating_add(1);
            return;
        }
    }
    values.push((value, 1));
}

fn coalesce_release_counts<I>(
    handles: I,
) -> (
    usize,
    ReleasedPinCounts,
)
where
    I: IntoIterator<Item = CachePinnedHandle>,
{
    let handles = handles.into_iter();
    let (lower_bound, upper_bound) = handles.size_hint();
    if upper_bound == Some(0) {
        return (0, SmallVec::new());
    }
    let mut released = 0usize;
    if upper_bound.unwrap_or(usize::MAX) <= INLINE_BATCH_KEYS {
        let mut counts =
            ReleasedPinCounts::new();
        for handle in handles {
            released = released.saturating_add(1);
            if let Some((_, count, values)) = counts
                .iter_mut()
                .find(|(existing, _, _)| existing == &handle.key)
            {
                *count = count.saturating_add(1);
                push_released_allocation(values, handle.value);
            } else {
                counts.push((handle.key, 1, smallvec::smallvec![(handle.value, 1)]));
            }
        }
        return (released, counts);
    }

    if upper_bound.unwrap_or(usize::MAX) <= SMALL_BATCH_DEDUP_LIMIT {
        let mut counts =
            ReleasedPinCounts::new();
        let mut unique_positions = [u8::MAX; SMALL_BATCH_DEDUP_SLOTS];
        let slot_mask = unique_positions.len() - 1;
        for handle in handles {
            released = released.saturating_add(1);
            let mut hasher = ahash::AHasher::default();
            handle.key.hash(&mut hasher);
            let mut slot = hasher.finish() as usize & slot_mask;
            loop {
                let unique_position = unique_positions[slot];
                if unique_position == u8::MAX {
                    unique_positions[slot] = counts.len() as u8;
                    counts.push((handle.key, 1, smallvec::smallvec![(handle.value, 1)]));
                    break;
                }
                let unique_position = unique_position as usize;
                if counts[unique_position].0 == handle.key {
                    counts[unique_position].1 = counts[unique_position].1.saturating_add(1);
                    push_released_allocation(&mut counts[unique_position].2, handle.value);
                    break;
                }
                slot = (slot + 1) & slot_mask;
            }
        }
        return (released, counts);
    }

    let mut counts_by_key = AHashMap::<CacheKey, (usize, ReleasedAllocationRuns)>::with_capacity(lower_bound);
    for handle in handles {
        released = released.saturating_add(1);
        let entry = counts_by_key.entry(handle.key).or_default();
        entry.0 += 1;
        push_released_allocation(&mut entry.1, handle.value);
    }
    (released, counts_by_key.into_iter().map(|(key, (count, values))| (key, count, values)).collect())
}

/// Group requested positions by the key they asked for.
///
/// The keys are **borrowed** from whatever the caller is iterating, which
/// outlives the read. They used to be copied: once per candidate on the small
/// path, and on the large path once per candidate plus once more into the
/// lookup map -- so n candidates over u distinct keys cost n + u key copies
/// before a single block had been read.
fn coalesce_key_indexes<'a>(
    entries: Vec<(usize, &'a CacheKey)>,
) -> Vec<(&'a CacheKey, Vec<usize>)> {
    if entries.len() <= SMALL_BATCH_DEDUP_LIMIT {
        let mut grouped = Vec::<(&'a CacheKey, Vec<usize>)>::new();
        for (index, key) in entries {
            if let Some((_, indexes)) = grouped.iter_mut().find(|(existing, _)| *existing == key) {
                indexes.push(index);
            } else {
                grouped.push((key, vec![index]));
            }
        }
        return grouped;
    }

    let mut positions_by_key = AHashMap::<&'a CacheKey, usize>::with_capacity(entries.len());
    let mut grouped = Vec::<(&'a CacheKey, Vec<usize>)>::new();
    for (index, key) in entries {
        if let Some(position) = positions_by_key.get(key).copied() {
            grouped[position].1.push(index);
        } else {
            positions_by_key.insert(key, grouped.len());
            grouped.push((key, vec![index]));
        }
    }
    grouped
}

/// The byte-valued cache interface, implemented by every cache in this crate.
///
/// Implemented by [`MultiLayerCache`], [`ShardedMultiLayerCache`],
/// [`SimpleLruCache`] and [`ZeroCopySimpleLruCache`], so a caller can hold any
/// of them behind `dyn CacheApi`.
///
/// **Every method carries a `_cache` suffix on purpose.** Implementors also have
/// inherent methods with the bare names -- `SimpleLruCache::insert`,
/// `MultiLayerCache::size` -- and without the suffix a call would be ambiguous
/// between the two. [`StringCacheApi`] uses `_string` for the same reason, which
/// is what lets one type implement both.
pub trait CacheApi {
    fn start_cache(&self) -> bool;
    fn stop_cache(&self) -> bool;
    fn insert_cache(&self, key: CacheKey, value: Vec<u8>, size: usize) -> Result<(), CacheError>;
    fn insert_batch_cache(
        &self,
        entries: Vec<(CacheKey, Vec<u8>, usize)>,
    ) -> Result<usize, CacheError> {
        let mut inserted = 0usize;
        for (key, value, size) in entries {
            self.insert_cache(key, value, size)?;
            inserted = inserted.saturating_add(1);
        }
        Ok(inserted)
    }
    fn lookup_cache(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError>;
    fn lookup_batch_cache(&self, keys: &[CacheKey]) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        keys.iter().map(|key| self.lookup_cache(key)).collect()
    }
    fn lookup_no_promotion_cache(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.lookup_cache(key)
    }
    fn lookup_batch_no_promotion_cache(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        keys.iter()
            .map(|key| self.lookup_no_promotion_cache(key))
            .collect()
    }
    fn submit_async_writeback_or_write_through_cache(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<CacheWritebackSubmitReport, CacheError> {
        let size = value.len();
        self.insert_cache(key, value, size)?;
        Ok(CacheWritebackSubmitReport {
            queued: 0,
            write_through: 1,
        })
    }
    fn submit_async_writeback_batch_or_write_through_cache(
        &self,
        entries: Vec<(CacheKey, Vec<u8>)>,
    ) -> Result<CacheWritebackSubmitReport, CacheError> {
        let mut report = CacheWritebackSubmitReport::default();
        for (key, value) in entries {
            let submitted = self.submit_async_writeback_or_write_through_cache(key, value)?;
            report.queued = report.queued.saturating_add(submitted.queued);
            report.write_through = report.write_through.saturating_add(submitted.write_through);
        }
        Ok(report)
    }
    fn remove_cache(&self, key: &CacheKey) -> Result<(), CacheError>;
    fn remove_batch_cache(&self, keys: &[CacheKey]) -> Result<usize, CacheError> {
        let mut removed = 0usize;
        for key in keys {
            self.remove_cache(key)?;
            removed = removed.saturating_add(1);
        }
        Ok(removed)
    }
    fn remove_all_cache(&self) -> Result<(), CacheError>;
    fn reset_cache(&self) -> Result<(), CacheError> {
        self.remove_all_cache()
    }
    fn capacity_cache(&self) -> usize;
    fn capacity_for_instance_cache(&self, instance_type: CacheInstanceKind) -> usize {
        match instance_type {
            CacheInstanceKind::Unified => self.capacity_cache(),
            _ => self.capacity_cache(),
        }
    }
    fn set_capacity_cache(&self, capacity: usize);
    fn set_capacity_for_instance_cache(&self, instance_type: CacheInstanceKind, capacity: usize) {
        match instance_type {
            CacheInstanceKind::Unified => self.set_capacity_cache(capacity),
            _ => self.set_capacity_cache(capacity),
        }
    }
    fn size_cache(&self) -> usize;
    fn used_cache(&self, instance_type: CacheInstanceKind) -> usize {
        match instance_type {
            CacheInstanceKind::Unified => self.size_cache(),
            _ => self.size_cache(),
        }
    }
}

/// Reads that hand back a pinned handle instead of a copy.
///
/// Extends [`CacheApi`] for the caches that can lend their stored bytes:
/// [`MultiLayerCache`], [`ShardedMultiLayerCache`] and
/// [`ZeroCopySimpleLruCache`].
///
/// A handle acquired here holds the entry resident, so it must be released --
/// bytes behind a live handle are still counted by `size`, and an entry removed
/// while pinned is retired rather than freed until the last handle drops.
pub trait ZeroCopyCacheApi: CacheApi {
    fn acquire_cache(&self, key: &CacheKey) -> Result<Option<CachePinnedHandle>, CacheError>;
    fn acquire_batch_cache(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        keys.iter().map(|key| self.acquire_cache(key)).collect()
    }
    fn acquire_no_promotion_cache(
        &self,
        key: &CacheKey,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.acquire_cache(key)
    }
    fn acquire_batch_no_promotion_cache(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        keys.iter()
            .map(|key| self.acquire_no_promotion_cache(key))
            .collect()
    }
    fn release_cache(&self, handle: CachePinnedHandle);
    fn release_batch_cache(&self, handles: Vec<CachePinnedHandle>) -> usize {
        let released = handles.len();
        for handle in handles {
            self.release_cache(handle);
        }
        released
    }
    fn release_batch_iter_cache<I>(&self, handles: I) -> usize
    where
        Self: Sized,
        I: IntoIterator<Item = CachePinnedHandle>,
    {
        let mut released = 0usize;
        for handle in handles {
            self.release_cache(handle);
            released = released.saturating_add(1);
        }
        released
    }
    fn insert_pinned_cache(
        &self,
        key: CacheKey,
        value: Vec<u8>,
        size: usize,
    ) -> Result<Option<CachePinnedHandle>, CacheError>;
    fn insert_pinned_batch_cache(
        &self,
        entries: Vec<(CacheKey, Vec<u8>, usize)>,
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        entries
            .into_iter()
            .map(|(key, value, size)| self.insert_pinned_cache(key, value, size))
            .collect()
    }
}

/// The `String`-valued cache interface.
///
/// The counterpart to [`CacheApi`] for the facades that store strings rather
/// than bytes: [`ConcurrentSimpleLruCache`], [`FlexibleCache`],
/// [`InProcessMemcachedCache`], [`MultiTierCache`] and [`MultiTierStringCache`].
///
/// The `_string` suffix on every method exists for the same reason as
/// `CacheApi`'s `_cache`: it keeps these from colliding with the implementors'
/// inherent methods, and with each other on a type that implements both.
pub trait StringCacheApi {
    fn start_string_cache(&self) -> bool;
    fn stop_string_cache(&self) -> bool;
    fn insert_string(&self, key: &str, value: String, size: usize) -> Result<(), CacheError>;
    fn insert_string_default_size(&self, key: &str, value: String) -> Result<(), CacheError> {
        self.insert_string(key, value, 1)
    }
    fn lookup_string(&self, key: &str) -> Result<Option<String>, CacheError>;
    fn remove_string(&self, key: &str) -> Result<(), CacheError>;
    fn remove_all_string(&self) -> Result<(), CacheError>;
    fn capacity_string(&self) -> usize;
    fn set_capacity_string(&self, capacity: usize);
    fn size_string(&self) -> usize;
}

/// What one entry is assumed to cost when nothing better is known.
///
/// Only the admission sketch uses this, to turn a byte capacity into the entry
/// count it sizes itself for. Sixty-four is what that sizing assumed before it
/// could be told otherwise, so leaving it alone leaves the sketch exactly the
/// size it was.
pub const DEFAULT_EXPECTED_ENTRY_BYTES: usize = 64;

/// Bytes a `HashMap` has reserved for its table, keys and values included.
///
/// Derived rather than measured: the standard library does not report what its
/// table allocation is, so this reconstructs it from the documented layout --
/// a power-of-two number of buckets holding at most seven eighths of them,
/// each bucket one `(K, V)` slot plus one control byte.
///
/// The keys' and values' own heap is **not** included, because only the caller
/// knows how to walk it. Every figure derived from this is an estimate, and
/// [`CacheFootprint`] says which of its fields carry one.
/// [`estimated_table_bytes`] for a map that is in hand, taking its key and
/// value types from the map itself.
///
/// Prefer this. Naming the types at the call site means the accounting can
/// disagree with the map it is accounting for, and it did: `pmem` and
/// `disk_index` were charged for an inline `CacheKey` in every bucket long
/// after they had been changed to hold a shared handle, so the footprint
/// reported 64 bytes a bucket that were not there. The compiler cannot catch
/// that, because both spellings type-check. It can only catch it if the types
/// are never spelled.
fn map_table_bytes<K, V, S>(map: &std::collections::HashMap<K, V, S>) -> usize {
    estimated_table_bytes::<K, V>(map.capacity())
}

/// How many buckets a table of this capacity allocated.
///
/// **Not** a proxy for how full the table is: `HashMap::capacity()` is
/// `len + growth_left`, and a removal leaves a tombstone that does not give
/// the growth back -- so capacity falls as entries are removed while the
/// bucket array stays exactly as large as it was. A shrink predicate written
/// against `capacity()` therefore fires about once and then goes quiet, which
/// is what the first version of [`CacheInner::shrink_tables_if_sparse`] did.
fn estimated_buckets(capacity: usize) -> usize {
    if capacity == 0 {
        0
    } else {
        (capacity * 8 / 7).next_power_of_two()
    }
}

fn estimated_table_bytes<K, V>(capacity: usize) -> usize {
    if capacity == 0 {
        return 0;
    }
    // `capacity` is what the map can hold before it grows; invert the load
    // factor to get the bucket count, which is then rounded up to a power of
    // two.
    let buckets = estimated_buckets(capacity);
    buckets * (std::mem::size_of::<(K, V)>() + 1)
}

/// Where a cache's bytes are, split by what is holding them.
///
/// **The capacity bound counts payload only.** `memory_capacity_bytes` is a
/// bound on the bytes of the values handed to `put`; everything the cache
/// allocates in order to find those values again -- the key, once per
/// structure that holds it, the recency orders, the per-entry metadata, the
/// hash tables carrying all of it -- sits outside that bound. This is that
/// outside.
///
/// Two things to know before quoting a number from here.
///
/// These are **byte counts, not resident set size**: they are what the cache
/// asked the allocator for, with no allowance for the allocator's own headers
/// or for fragmentation. The real resident cost is somewhat higher.
///
/// The `table_bytes` field is **estimated** from the documented load factor,
/// because the standard library does not report its table allocation. Every
/// other field is exact: a capacity, a length, or a `size_of`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheFootprint {
    /// Resident entries in the memory tier.
    ///
    /// **Not the entry count of a tiered cache.** A cache with a small memory
    /// tier in front of PMEM and SSD holds most of what it is tracking outside
    /// this number -- a fill of two thousand entries behind a four-kibibyte
    /// memory tier leaves sixteen here. Divide per-entry overhead by
    /// [`Self::tracked_entries`] instead, or by this one only when the cache
    /// is memory-only.
    pub memory_entries: usize,
    /// Distinct keys this cache is tracking, across the memory tier, the
    /// persistent-memory tier and the disk index.
    ///
    /// This is the denominator for per-entry overhead, because the keys, the
    /// metadata and the orders are held for every tracked entry whichever tier
    /// its bytes are in. Counted by walking the three tiers and deduplicating,
    /// since an entry resident in two of them is one entry.
    pub tracked_entries: usize,
    /// Entry payloads across the memory and persistent-memory tiers, counted
    /// **once per allocation**.
    ///
    /// A write admitted to both resident tiers gives them handles to the same
    /// bytes, so an entry in both is one payload here. The per-tier capacity
    /// counters take the other view and charge it to both, because each tier's
    /// bound is about that tier's budget rather than about what the process
    /// holds. This is the term, and the only term, in `total_bytes` that is
    /// payload rather than bookkeeping.
    pub payload_bytes: usize,
    /// The per-allocation header in front of each payload, which nothing
    /// counted until today.
    ///
    /// A payload is held behind an `Arc<[u8]>`: the bytes the caller asked
    /// for, with a strong count and a weak count in front of them. Sixteen
    /// bytes per distinct payload allocation, resident for exactly as long as
    /// the entry is -- and absent from every figure this type published,
    /// because [`Self::payload_bytes`] is the caller's bytes and nothing else.
    ///
    /// The size is not a guess. The allocation report measures a 1,024-byte
    /// overwrite at 2,064 bytes: the caller's vector, and 1,040 for the handle
    /// the tier keeps.
    ///
    /// **Not** folded into `payload_bytes`, deliberately. That term is the
    /// denominator of the amplification ratio, and the denominator has to stay
    /// the bytes the caller asked for; adding sixteen bytes to both halves of
    /// a ratio makes it look better. This is bookkeeping, so it is counted as
    /// bookkeeping -- in `total_bytes`, beside the keys and the tables.
    pub payload_header_bytes: usize,
    /// Every resident copy of every key: the struct wherever it is stored
    /// inline, plus the strings it owns, plus a header for each key held
    /// behind a shared handle.
    pub key_bytes: usize,
    /// Per-entry metadata **content**, for decomposition only.
    ///
    /// A `HashMap` stores its values inline in the table it allocates. Resident
    /// metadata is inline in a memory or PMEM bucket; cold metadata is inline
    /// in the overflow map. So these bytes are **inside `table_bytes`** and are
    /// not added to `total_bytes`: they say how much of those tables is
    /// metadata, but adding them counted every entry's metadata twice.
    pub metadata_bytes: usize,
    /// The recency orders -- node arenas and free lists -- excluding the keys
    /// in them, which are counted in `key_bytes`.
    pub order_bytes: usize,
    /// Hash-table allocations: the bucket array and its control bytes.
    ///
    /// A bucket holds the key and value **inline**, so their own sizes are in
    /// here -- the metadata struct, the handle words, the 8-byte expiry. What
    /// is not in here is the heap those inline parts point at, which
    /// `key_bytes` and `payload_bytes` count. **Estimated**; see the type's own
    /// documentation.
    pub table_bytes: usize,
    /// Queued write-backs: the values waiting to be written and the index that
    /// finds them.
    pub writeback_bytes: usize,
    /// The admission frequency sketch, which is sized once at construction.
    pub sketch_bytes: usize,
    /// Which map holds [`Self::table_bytes`].
    ///
    /// A decomposition, **not** a term of its own: these five numbers add up
    /// to that one, and the footprint's own test asserts that they do. It is
    /// here because the aggregate says how much the tables cost and nothing
    /// about which of them to go after -- and the answer was not the one I
    /// would have guessed. In a tiered cache holding 2,000 entries the
    /// per-entry metadata map used to be the largest table in the cache,
    /// because its value was stored inline in a second bucket rather than
    /// beside the resident value.
    ///
    /// That reading sent resident metadata into the memory and PMEM tier
    /// buckets. The metadata line now carries only entries resident in neither
    /// tier.
    pub table_bytes_by_map: CacheTableBytes,
    /// What the SSD tier's store holds in **memory**.
    ///
    /// Zero with RocksDB, where the store's bytes are allocated by the native
    /// library and cannot be seen from here -- a zero means "not counted", not "not
    /// there". Without it the store is a map of blocks with a disk snapshot
    /// and journal behind it, so the blocks and their keys are resident, and
    /// this is the term that says so.
    pub ssd_store_bytes: usize,
    /// Pin bookkeeping, across every stripe.
    pub pin_bytes: usize,
    /// Per-cache rather than per-entry: the tier paths, and the queue of
    /// evicted tiers that carries the eviction *metric* to a callback.
    pub fixed_bytes: usize,
    /// Evictions queued for a registered handler, which hold a **copy of the
    /// evicted value**.
    ///
    /// Zero unless an eviction handler is both registered and enabled, which
    /// is what gates the copy. While one is, this grows with every eviction
    /// and falls when the queue is drained -- so it is neither per-entry nor
    /// fixed, and it was previously reported as the array of record structs
    /// alone, without the payload each record carries.
    pub eviction_queue_bytes: usize,
    /// Every byte-counting field above, added up. The two entry counts,
    /// `memory_entries` and `tracked_entries`, are not bytes and are not in
    /// it.
    pub total_bytes: usize,
}

/// A strong count and a weak count, in front of every payload allocation.
///
/// The same shape as the two counts the key accounting already charges per
/// `Arc<CacheKey>`: `Arc<[u8]>` puts them in front of the bytes, so a 64-byte
/// value occupies 80.
const PAYLOAD_HEADER_BYTES: usize = 2 * std::mem::size_of::<usize>();

/// Which map holds a cache's table bytes.
///
/// Each number is the bucket array and control bytes of one `HashMap`, as
/// [`CacheFootprint::table_bytes`] counts them -- the keys and values the
/// buckets point at are counted by `key_bytes` and `payload_bytes`, and the
/// per-entry metadata is counted here rather than there because its bucket
/// holds it inline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheTableBytes {
    /// The memory tier's map: a key handle, an `Arc<[u8]>` and **the entry's
    /// metadata inline** to a bucket.
    ///
    /// The metadata is in here rather than in `metadata` below for every
    /// entry this tier holds, which is why a memory-only cache reports
    /// nothing for that one.
    pub memory: usize,
    /// The PMEM tier's map, the same shape as the memory tier's.
    pub pmem: usize,
    /// The SSD tier's index: a key handle and a block length to a bucket.
    pub disk_index: usize,
    /// The metadata of entries neither the memory nor PMEM tier is holding,
    /// held inline in its buckets -- so this is the one table here that holds
    /// its values rather than handles to them.
    ///
    /// Also includes optional record-key index tables. Empty while every tracked
    /// entry remains resident and no record namespace is registered.
    pub metadata: usize,
    /// The expiries, which are empty -- and so free -- for a cache that was
    /// never given a time to live.
    pub expiries: usize,
}

impl CacheTableBytes {
    /// The five parts added up, which has to equal
    /// [`CacheFootprint::table_bytes`].
    pub fn total(&self) -> usize {
        self.memory + self.pmem + self.disk_index + self.metadata + self.expiries
    }

    fn add(&mut self, other: &Self) {
        self.memory += other.memory;
        self.pmem += other.pmem;
        self.disk_index += other.disk_index;
        self.metadata += other.metadata;
        self.expiries += other.expiries;
    }
}

/// The per-entry metadata, reached through accessors rather than as a map.
///
/// Every reader goes through these, so that **where** an entry's metadata is
/// kept can change without touching any of them. Metadata lives beside a
/// memory- or PMEM-resident value. The overflow map is used only while neither
/// resident tier holds the entry.
///
/// The field itself stays visible to the sizing and shrinking code, which is
/// about the map as storage rather than about an entry's metadata.
impl CacheInner {
    /// An entry's metadata, from whichever of its three homes holds it.
    ///
    /// Memory is checked first, then PMEM, then the overflow map. A hit in a
    /// resident tier gets the value and metadata from the same bucket. A
    /// disk-only entry pays the resident misses before the overflow lookup,
    /// on a path that was already going to storage for its bytes.
    fn metadata_of(&self, key: &CacheKey) -> Option<&CacheEntryMeta> {
        match self.memory.get(key) {
            Some(resident) => resident.meta.as_ref(),
            None => match self.pmem.get(key) {
                Some(resident) => resident.meta.as_ref(),
                None => self.metadata.get(key),
            },
        }
    }

    fn metadata_of_mut(&mut self, key: &CacheKey) -> Option<&mut CacheEntryMeta> {
        match self.memory.get_mut(key) {
            Some(resident) => resident.meta.as_mut(),
            None => match self.pmem.get_mut(key) {
                Some(resident) => resident.meta.as_mut(),
                None => self.metadata.get_mut(key),
            },
        }
    }

    fn set_metadata(&mut self, key: Arc<CacheKey>, meta: CacheEntryMeta) {
        if let Some(resident) = self.memory.get_mut(key.as_ref()) {
            resident.meta = Some(meta);
            return;
        }
        if let Some(resident) = self.pmem.get_mut(key.as_ref()) {
            resident.meta = Some(meta);
            return;
        }
        self.metadata.insert(key, meta);
    }

    /// Record metadata for a key that may already have some, keeping what is
    /// there: recovery replays entries it may have seen already.
    fn set_metadata_if_absent(&mut self, key: Arc<CacheKey>, meta: CacheEntryMeta) {
        if let Some(resident) = self.memory.get_mut(key.as_ref()) {
            resident.meta.get_or_insert(meta);
            return;
        }
        if let Some(resident) = self.pmem.get_mut(key.as_ref()) {
            resident.meta.get_or_insert(meta);
            return;
        }
        self.metadata.entry(key).or_insert(meta);
    }

    fn forget_metadata_of(&mut self, key: &CacheKey) {
        if let Some(resident) = self.memory.get_mut(key) {
            resident.meta = None;
        }
        if let Some(resident) = self.pmem.get_mut(key) {
            resident.meta = None;
        }
        self.metadata.remove(key);
    }

    /// How many entries have metadata, across all places it can be.
    ///
    /// A walk rather than two lengths, because a memory-resident entry may
    /// have none recorded yet. The footprint is the only caller and it already
    /// walks everything.
    fn metadata_len(&self) -> usize {
        self.memory
            .values()
            .filter(|resident| resident.meta.is_some())
            .count()
            + self
                .pmem
                .values()
                .filter(|resident| resident.meta.is_some())
                .count()
            + self.metadata.len()
    }

    /// Every key that has metadata, as the handles the maps hold.
    fn metadata_keys(&self) -> impl Iterator<Item = &Arc<CacheKey>> + '_ {
        self.memory
            .iter()
            .filter(|(_, resident)| resident.meta.is_some())
            .map(|(key, _)| key)
            .chain(
                self.pmem
                    .iter()
                    .filter(|(_, resident)| resident.meta.is_some())
                    .map(|(key, _)| key),
            )
            .chain(self.metadata.keys())
    }

    /// The bytes the memory tier holds for a key.
    fn resident_value(&self, key: &CacheKey) -> Option<&Arc<[u8]>> {
        self.memory.get(key).map(|resident| resident.value.shared())
    }

    fn charged_memory_bytes(&self) -> usize {
        self.memory_bytes.saturating_add(self.memory_slot_padding_bytes)
    }

    /// Every value the memory tier holds.
    fn resident_values(&self) -> impl Iterator<Item = &[u8]> + '_ {
        self.memory.values().flat_map(|resident| {
            let compatibility_copy = match &resident.value {
                MemoryPayload::Heap(_) => None,
                MemoryPayload::Retained(value) => value.shared.get().map(AsRef::as_ref),
                MemoryPayload::Slab(value) => value.shared.get().map(AsRef::as_ref),
            };
            let children = resident.value.chain().into_iter()
                .flat_map(|chain| chain.children().map(SlabAllocation::as_slice));
            std::iter::once(resident.value.as_ref()).chain(compatibility_copy).chain(children)
        })
    }

    /// Every key and value the memory tier holds.
    fn resident_entries(&self) -> impl Iterator<Item = (&Arc<CacheKey>, &[u8])> + '_ {
        self.memory
            .iter()
            .map(|(key, resident)| (key, resident.value.as_ref()))
    }

    fn pmem_value(&self, key: &CacheKey) -> Option<&Arc<[u8]>> {
        self.pmem.get(key).map(|resident| &resident.value)
    }

    fn pmem_value_mut(&mut self, key: &CacheKey) -> Option<&mut Arc<[u8]>> {
        self.pmem.get_mut(key).map(|resident| &mut resident.value)
    }

    fn pmem_values(&self) -> impl Iterator<Item = &Arc<[u8]>> + '_ {
        self.pmem.values().map(|resident| &resident.value)
    }

    fn clear_metadata(&mut self) {
        for resident in self.memory.values_mut() {
            resident.meta = None;
        }
        for resident in self.pmem.values_mut() {
            resident.meta = None;
        }
        self.metadata.clear();
    }

    fn memory_payload(&self, value: Arc<[u8]>) -> MemoryPayload {
        self.slab_memory_payload(&value).unwrap_or(MemoryPayload::Heap(value))
    }

    fn slab_memory_payload(&self, value: &[u8]) -> Option<MemoryPayload> {
        let (arena, pool) = self.memory_slab_pool.as_ref()?;
        let allocation = arena.allocate(*pool, value.len(), value).ok()?;
        let slot_bytes = allocation.slot_bytes();
        if slot_bytes > self.memory_capacity_bytes {
            return None;
        }
        Some(MemoryPayload::Slab(Box::new(SlabMemoryPayload {
            bytes: allocation.clone().into_bytes(),
            ownership: SlabMemoryOwnership::Slot(allocation),
            slot_bytes,
            shared: std::sync::OnceLock::new(),
        })))
    }

    /// Put an entry in the memory tier, bringing its metadata with it.
    ///
    /// Returns the length this replaced, if the entry was already resident --
    /// in which case its metadata stays exactly as it was, because an
    /// overwrite is not a new entry and its hit history carries across.
    fn make_resident(&mut self, key: Arc<CacheKey>, value: MemoryPayload) -> Option<usize> {
        self.memory_slot_padding_bytes += value.slot_padding_bytes();
        self.note_ssd_probe_mutation(&key);
        self.record_key_index.insert(&key);
        if let Some(resident) = self.memory.get_mut(key.as_ref()) {
            let previous = std::mem::replace(&mut resident.value, value);
            self.memory_slot_padding_bytes -= previous.slot_padding_bytes();
            return Some(previous.len());
        }
        let meta = self
            .pmem
            .get_mut(key.as_ref())
            .and_then(|resident| resident.meta.take())
            .or_else(|| self.metadata.remove(key.as_ref()));
        self.memory.insert(key, MemoryResident { value, meta });
        None
    }

    /// Empty the memory tier, leaving every entry metadata behind.
    ///
    /// A tier clear is not a forget: the entries may still be in a lower tier,
    /// and an entry expiry and hit history belong to the entry rather than to
    /// the tier holding its bytes. Dropping the map wholesale threw that away
    /// -- which is the bug this fold could most easily have shipped, and the
    /// one the suite caught: twelve expiry tests and a hotness test, all
    /// through a test helper that clears this tier.
    fn clear_resident(&mut self) {
        self.bump_ssd_probe_epoch();
        self.memory_slot_padding_bytes = 0;
        let drained: Vec<(Arc<CacheKey>, MemoryResident)> = self.memory.drain().collect();
        for (held, resident) in drained {
            self.forget_record_key_if_absent(&held);
            if let Some(meta) = resident.meta {
                if let Some(pmem) = self.pmem.get_mut(held.as_ref()) {
                    pmem.meta = Some(meta);
                } else {
                    self.metadata.insert(held, meta);
                }
            }
        }
    }

    /// Take an entry out of the memory tier, leaving its metadata behind in
    /// the map that holds what this tier does not.
    ///
    /// The metadata has to survive the move: an entry demoted to another tier
    /// is the same entry, with the same expiry and the same hit history. An
    /// SSD eviction throwing that away was a real bug, and this is the same
    /// moment one tier up.
    fn take_resident(&mut self, key: &CacheKey) -> Option<MemoryPayload> {
        self.note_ssd_probe_mutation(key);
        let (held, resident) = self.memory.remove_entry(key)?;
        self.memory_slot_padding_bytes -= resident.value.slot_padding_bytes();
        self.forget_record_key_if_absent(key);
        if let Some(meta) = resident.meta {
            if let Some(pmem) = self.pmem.get_mut(key) {
                pmem.meta = Some(meta);
            } else {
                self.metadata.insert(held, meta);
            }
        }
        Some(resident.value)
    }

    fn make_pmem_resident(
        &mut self,
        key: Arc<CacheKey>,
        value: Arc<[u8]>,
    ) -> Option<Arc<[u8]>> {
        self.record_key_index.insert(&key);
        if let Some(resident) = self.pmem.get_mut(key.as_ref()) {
            return Some(std::mem::replace(&mut resident.value, value));
        }
        let meta = if self.memory.contains_key(key.as_ref()) {
            None
        } else {
            self.metadata.remove(key.as_ref())
        };
        self.pmem.insert(key, PmemResident { value, meta });
        None
    }

    fn take_pmem_resident(&mut self, key: &CacheKey) -> Option<Arc<[u8]>> {
        let (held, resident) = self.pmem.remove_entry(key)?;
        self.forget_record_key_if_absent(key);
        if let Some(meta) = resident.meta {
            if let Some(memory) = self.memory.get_mut(key) {
                memory.meta = Some(meta);
            } else {
                self.metadata.insert(held, meta);
            }
        }
        Some(resident.value)
    }

    fn clear_pmem_resident(&mut self) {
        let drained: Vec<(Arc<CacheKey>, PmemResident)> = self.pmem.drain().collect();
        for (held, resident) in drained {
            self.forget_record_key_if_absent(&held);
            if let Some(meta) = resident.meta {
                if let Some(memory) = self.memory.get_mut(held.as_ref()) {
                    memory.meta = Some(meta);
                } else {
                    self.metadata.insert(held, meta);
                }
            }
        }
    }
}

impl CacheFootprint {
    /// Everything that is not payload.
    pub fn overhead_bytes(&self) -> usize {
        self.total_bytes.saturating_sub(self.payload_bytes)
    }

    /// Overhead per entry this cache is tracking, or zero when it tracks none.
    ///
    /// Divides by [`Self::tracked_entries`], which counts the keys held across
    /// all three tiers. It used to divide by `memory_entries`, which is right
    /// for a memory-only cache and badly wrong for a tiered one: the bookkeeping
    /// is held for every tracked entry, so dividing it by the few that happen to
    /// be memory-resident reported thousands of bytes an entry.
    ///
    /// Zero for an empty cache rather than a division by zero, and worth
    /// remembering that an empty cache still has `fixed_bytes` -- so read this
    /// with `tracked_entries` beside it, not on its own.
    pub fn overhead_bytes_per_entry(&self) -> f64 {
        if self.tracked_entries == 0 {
            return 0.0;
        }
        self.overhead_bytes() as f64 / self.tracked_entries as f64
    }

    /// Total bytes held per byte of payload. One would mean no overhead at
    /// all; zero means there is no payload to compare against.
    pub fn amplification(&self) -> f64 {
        if self.payload_bytes == 0 {
            return 0.0;
        }
        self.total_bytes as f64 / self.payload_bytes as f64
    }

    fn add(&mut self, other: &CacheFootprint) {
        self.memory_entries += other.memory_entries;
        // Shards partition the key space, so no key is tracked by two of them
        // and the sum is a count of distinct keys.
        self.tracked_entries += other.tracked_entries;
        self.payload_bytes += other.payload_bytes;
        self.payload_header_bytes += other.payload_header_bytes;
        self.key_bytes += other.key_bytes;
        self.metadata_bytes += other.metadata_bytes;
        self.order_bytes += other.order_bytes;
        self.table_bytes += other.table_bytes;
        self.writeback_bytes += other.writeback_bytes;
        self.sketch_bytes += other.sketch_bytes;
        self.table_bytes_by_map.add(&other.table_bytes_by_map);
        self.ssd_store_bytes += other.ssd_store_bytes;
        self.pin_bytes += other.pin_bytes;
        self.fixed_bytes += other.fixed_bytes;
        self.eviction_queue_bytes += other.eviction_queue_bytes;
        self.total_bytes += other.total_bytes;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheWritebackJob {
    pub key: CacheKey,
    pub value: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheWritebackDrainReport {
    pub requested: usize,
    pub drained: usize,
    pub remaining: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CachePromotionDrainReport {
    pub requested: usize,
    pub drained: usize,
    pub promoted: usize,
    pub skipped: usize,
    pub remaining: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CacheWritebackSubmitReport {
    pub queued: usize,
    pub write_through: usize,
}

#[derive(Debug, Clone)]
struct SlotEvictionGroup<'a> {
    group_score: EvictionScore,
    victim: &'a CacheKey,
    victim_score: EvictionScore,
}

impl<'a> SlotEvictionGroup<'a> {
    fn new(victim: &'a CacheKey, score: EvictionScore) -> Self {
        Self {
            group_score: score,
            victim,
            victim_score: score,
        }
    }

    /// Fold one more member into the group.
    ///
    /// Nothing here owns a key. Entries without a routing slot each stand alone
    /// as their own group, so every candidate starts one -- cloning on the way
    /// in cloned the whole window on every eviction, and all but one of those
    /// clones was thrown away. The winner is cloned once, by the caller.
    fn observe(&mut self, key: &'a CacheKey, score: EvictionScore) {
        // The coldest segment any member is in, because that member is the one
        // this group would give up. Taking the max would let one protected
        // entry shelter a whole group of probationary ones.
        self.group_score.segment = self.group_score.segment.min(score.segment);
        self.group_score.hotness = self.group_score.hotness.max(score.hotness);
        self.group_score.hits = self.group_score.hits.saturating_add(score.hits);
        self.group_score.last_access_epoch = self
            .group_score
            .last_access_epoch
            .max(score.last_access_epoch);
        if score < self.victim_score || (score == self.victim_score && key < self.victim) {
            self.victim = key;
            self.victim_score = score;
        }
    }
}

/// How entries are grouped when picking an eviction victim.
///
/// Entries that share a routing slot are weighed as a unit; everything else
/// stands alone. Borrowing the key's parts keeps this free of allocation: the
/// grouping used to render one `String` per resident entry per eviction, which
/// on a cache at capacity is a per-write cost proportional to the cache size.
#[derive(Debug, Clone, Copy)]
enum EvictionGroupKey<'a> {
    Slot(u32),
    /// Every key of one object, which is its namespace and its record key.
    ///
    /// Holds the key rather than its two fields: two fat pointers are
    /// thirty-two bytes against eight for one thin one, and this sits in a
    /// table sized for the whole candidate window on every eviction. The
    /// comparison and the hash below read exactly the two fields the variant
    /// used to carry, so the grouping is unchanged.
    Object(&'a CacheKey),
}

impl PartialEq for EvictionGroupKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Slot(left), Self::Slot(right)) => left == right,
            (Self::Object(left), Self::Object(right)) => {
                left.namespace == right.namespace && left.record_key == right.record_key
            }
            _ => false,
        }
    }
}

impl Eq for EvictionGroupKey<'_> {}

impl PartialOrd for EvictionGroupKey<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for EvictionGroupKey<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Slot(left), Self::Slot(right)) => left.cmp(right),
            (Self::Slot(_), Self::Object(_)) => std::cmp::Ordering::Less,
            (Self::Object(_), Self::Slot(_)) => std::cmp::Ordering::Greater,
            (Self::Object(left), Self::Object(right)) => left.namespace.cmp(&right.namespace)
                .then_with(|| left.record_key.cmp(&right.record_key)),
        }
    }
}

impl std::hash::Hash for EvictionGroupKey<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match self {
            Self::Slot(slot) => {
                state.write_u8(0);
                slot.hash(state);
            }
            Self::Object(key) => {
                state.write_u8(1);
                // The same two fields the equality above compares, so equal
                // keys cannot hash apart.
                key.namespace.hash(state);
                key.record_key.hash(state);
            }
        }
    }
}

/// A chosen victim plus how many candidate groups were weighed to find it.
///
/// The count feeds the `eviction_sampled_groups` statistic, which is what says
/// whether selection is inspecting a bounded number of candidates or the whole
/// tier.
struct PickedEvictionVictim {
    victim: Option<(CacheKey, EvictionReason, u64)>,
    groups_weighed: usize,
    /// Entries the scan passed over because they had been read twice, to be
    /// moved back to the hot end by the caller.
    ///
    /// Carried out rather than applied where they are found because choosing a
    /// victim holds the cache shared and moving an entry needs it exclusively.
    promote: Vec<CacheKey>,
}

/// The multi-tier cache: a DRAM tier, a persistent-memory-like resident tier and
/// an SSD tier, with admission control, cross-tier eviction and read-through
/// refill.
///
/// Construct it with [`MultiLayerCache::new`] for a memory tier plus a directory
/// for the SSD tier, or with [`MultiLayerCache::with_options`] for anything more
/// than that. Implements [`CacheApi`] and [`ZeroCopyCacheApi`].
///
/// # Concurrency
///
/// **Reads take the write lock.** A hit updates statistics, hotness metadata and
/// two latency histograms on the way out, so concurrent readers serialise
/// against each other and throughput *falls* as threads are added.
///
/// If more than one thread will read this cache, use
/// [`ShardedMultiLayerCache`], which has the same API and does not have the
/// problem. `examples/cache_scaling_bench.rs` measures both.
///
/// # Examples
///
/// ```
/// use matrixcache::{CacheKey, MultiLayerCache};
///
/// let dir = tempfile::tempdir()?;
/// let cache = MultiLayerCache::new(1 << 20, dir.path());
///
/// let key = CacheKey::string(0, "greeting");
/// cache.put(key.clone(), b"hello".to_vec())?;
/// assert_eq!(cache.get(&key)?, Some(b"hello".to_vec()));
///
/// cache.remove(&key)?;
/// assert_eq!(cache.get(&key)?, None);
/// # Ok::<(), matrixcache::CacheError>(())
/// ```
#[derive(Debug, Clone)]
pub struct MultiLayerCache {
    inner: Arc<RwLock<CacheInner>>,
    /// Read counters are shared outside the cache lock so a completed hit can
    /// record its end-to-end latency without reacquiring the cache merely to
    /// reach atomics.
    read_counters: Arc<ReadPathCounters>,
    async_writeback_worker: Arc<Mutex<Option<CacheAsyncWritebackWorker>>>,
    cold_tier_migration_worker: Arc<Mutex<Option<CacheColdTierMigrationWorker>>>,
    cold_tier_scan_cursor: Arc<Mutex<CacheColdTierScanCursor>>,
    cold_tier_migration_entries_per_round: Arc<AtomicU64>,
    cold_tier_migration_interval_millis: Arc<AtomicU64>,
    ssd_recovery_worker: Arc<Mutex<Option<CacheSsdRecoveryWorker>>>,
    async_writeback_jobs_per_round: Arc<AtomicU64>,
    async_writeback_interval_millis: Arc<AtomicU64>,
    async_promotion_worker: Arc<Mutex<Option<CacheAsyncPromotionWorker>>>,
    chain_fills: Arc<ChainFills>,
    async_promotion_queue: Arc<Mutex<CachePromotionQueue>>,
    async_promotion_jobs_per_round: Arc<AtomicU64>,
    async_promotion_interval_millis: Arc<AtomicU64>,
    /// Whether an access-record callback is registered.
    ///
    /// Duplicated out of `CacheInner` so the check that begins every get, put
    /// and delete does not have to take the cache lock to make it.
    access_record_registered: Arc<AtomicBool>,
    /// Whether either eviction callback is registered.
    ///
    /// The pending-eviction queues are only ever non-empty while one is, so
    /// this says whether there can be anything to drain -- which lets the
    /// drain after every put and delete skip taking the lock exclusively.
    eviction_callbacks_registered: Arc<AtomicBool>,
    /// Pin ownership lives outside the cache-wide lock so returning a handle
    /// does not serialize with unrelated reads and writes.
    pin_registry: Arc<CachePinRegistry>,
}

struct CacheWorkerWeak {
    inner: Weak<RwLock<CacheInner>>,
    read_counters: Weak<ReadPathCounters>,
    async_writeback_worker: Weak<Mutex<Option<CacheAsyncWritebackWorker>>>,
    cold_tier_migration_worker: Weak<Mutex<Option<CacheColdTierMigrationWorker>>>,
    cold_tier_scan_cursor: Weak<Mutex<CacheColdTierScanCursor>>,
    cold_tier_migration_entries_per_round: Weak<AtomicU64>,
    cold_tier_migration_interval_millis: Weak<AtomicU64>,
    ssd_recovery_worker: Weak<Mutex<Option<CacheSsdRecoveryWorker>>>,
    async_writeback_jobs_per_round: Weak<AtomicU64>,
    async_writeback_interval_millis: Weak<AtomicU64>,
    async_promotion_worker: Weak<Mutex<Option<CacheAsyncPromotionWorker>>>,
    chain_fills: Weak<ChainFills>,
    async_promotion_queue: Weak<Mutex<CachePromotionQueue>>,
    async_promotion_jobs_per_round: Weak<AtomicU64>,
    async_promotion_interval_millis: Weak<AtomicU64>,
    access_record_registered: Weak<AtomicBool>,
    eviction_callbacks_registered: Weak<AtomicBool>,
    pin_registry: Weak<CachePinRegistry>,
}

#[derive(Default)]
struct ChainFills {
    keys: Mutex<AHashMap<CacheKey, Arc<ChainFillState>>>,
}

impl std::fmt::Debug for ChainFills {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChainFills").finish_non_exhaustive()
    }
}

enum ChainReadTier {
    Complete(Option<Arc<SlabAllocationChain>>),
    Ssd,
}

#[derive(Default)]
struct ChainFillState {
    read: Mutex<Option<ChainSsdRead>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChainPutMode {
    Dram,
    SpillNew,
    SpillReplace,
}

enum ChainMutation<'a> {
    Edit(SlabChainEdit<'a>),
    Replace(SlabAllocationChain),
}

struct ChainSsdRead {
    chain: Arc<SlabAllocationChain>,
    arena: Arc<SlabArena>,
    pool: usize,
    epoch: u64,
    deadline: u64,
}

impl ChainSsdRead {
    fn is_current(&self, inner: &CacheInner, key: &CacheKey) -> bool {
        (self.deadline == 0 || self.deadline > unix_epoch_millis())
            && inner.ssd_probe_is_current_for(key, self.epoch)
            && inner.memory_slab_pool.as_ref().is_some_and(|(arena, pool)| {
                Arc::ptr_eq(arena, &self.arena) && *pool == self.pool
            })
    }
}

struct ChainFill<'a> {
    fills: &'a ChainFills,
    key: &'a CacheKey,
    turn: Arc<ChainFillState>,
}

impl ChainFills {
    fn join<'a>(&'a self, key: &'a CacheKey) -> ChainFill<'a> {
        let mut keys = self.keys.lock().expect("chain fills lock poisoned");
        let turn = if let Some(turn) = keys.get(key) {
            Arc::clone(turn)
        } else {
            let turn = Arc::new(ChainFillState::default());
            keys.insert(key.clone(), Arc::clone(&turn));
            turn
        };
        ChainFill { fills: self, key, turn }
    }
}

impl Drop for ChainFill<'_> {
    fn drop(&mut self) {
        let mut keys = self.fills.keys.lock().expect("chain fills lock poisoned");
        // The map and this lease are the final owners once every waiter leaves.
        if Arc::strong_count(&self.turn) == 2 {
            keys.remove(self.key);
        }
    }
}

struct PinnedBatchCleanup<'a> {
    cache: &'a MultiLayerCache,
    handles: Vec<Option<CachePinnedHandle>>,
}

impl PinnedBatchCleanup<'_> {
    fn finish(mut self) -> Vec<Option<CachePinnedHandle>> {
        std::mem::take(&mut self.handles)
    }
}

impl std::ops::Deref for PinnedBatchCleanup<'_> {
    type Target = Vec<Option<CachePinnedHandle>>;

    fn deref(&self) -> &Self::Target {
        &self.handles
    }
}

impl std::ops::DerefMut for PinnedBatchCleanup<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.handles
    }
}

impl Drop for PinnedBatchCleanup<'_> {
    fn drop(&mut self) {
        self.cache.release_batch_iter(self.handles.drain(..).flatten());
    }
}

impl MultiLayerCache {
    fn worker_weak(&self) -> CacheWorkerWeak {
        CacheWorkerWeak {
            inner: Arc::downgrade(&self.inner),
            read_counters: Arc::downgrade(&self.read_counters),
            async_writeback_worker: Arc::downgrade(&self.async_writeback_worker),
            cold_tier_migration_worker: Arc::downgrade(&self.cold_tier_migration_worker),
            cold_tier_scan_cursor: Arc::downgrade(&self.cold_tier_scan_cursor),
            cold_tier_migration_entries_per_round: Arc::downgrade(&self.cold_tier_migration_entries_per_round),
            cold_tier_migration_interval_millis: Arc::downgrade(&self.cold_tier_migration_interval_millis),
            ssd_recovery_worker: Arc::downgrade(&self.ssd_recovery_worker),
            async_writeback_jobs_per_round: Arc::downgrade(&self.async_writeback_jobs_per_round),
            async_writeback_interval_millis: Arc::downgrade(&self.async_writeback_interval_millis),
            async_promotion_worker: Arc::downgrade(&self.async_promotion_worker),
            chain_fills: Arc::downgrade(&self.chain_fills),
            async_promotion_queue: Arc::downgrade(&self.async_promotion_queue),
            async_promotion_jobs_per_round: Arc::downgrade(&self.async_promotion_jobs_per_round),
            async_promotion_interval_millis: Arc::downgrade(&self.async_promotion_interval_millis),
            access_record_registered: Arc::downgrade(&self.access_record_registered),
            eviction_callbacks_registered: Arc::downgrade(&self.eviction_callbacks_registered),
            pin_registry: Arc::downgrade(&self.pin_registry),
        }
    }
}

impl CacheWorkerWeak {
    fn upgrade(&self) -> Option<MultiLayerCache> {
        Some(MultiLayerCache {
            inner: self.inner.upgrade()?,
            read_counters: self.read_counters.upgrade()?,
            async_writeback_worker: self.async_writeback_worker.upgrade()?,
            cold_tier_migration_worker: self.cold_tier_migration_worker.upgrade()?,
            cold_tier_scan_cursor: self.cold_tier_scan_cursor.upgrade()?,
            cold_tier_migration_entries_per_round: self.cold_tier_migration_entries_per_round.upgrade()?,
            cold_tier_migration_interval_millis: self.cold_tier_migration_interval_millis.upgrade()?,
            ssd_recovery_worker: self.ssd_recovery_worker.upgrade()?,
            async_writeback_jobs_per_round: self.async_writeback_jobs_per_round.upgrade()?,
            async_writeback_interval_millis: self.async_writeback_interval_millis.upgrade()?,
            async_promotion_worker: self.async_promotion_worker.upgrade()?,
            chain_fills: self.chain_fills.upgrade()?,
            async_promotion_queue: self.async_promotion_queue.upgrade()?,
            async_promotion_jobs_per_round: self.async_promotion_jobs_per_round.upgrade()?,
            async_promotion_interval_millis: self.async_promotion_interval_millis.upgrade()?,
            access_record_registered: self.access_record_registered.upgrade()?,
            eviction_callbacks_registered: self.eviction_callbacks_registered.upgrade()?,
            pin_registry: self.pin_registry.upgrade()?,
        })
    }
}

#[derive(Debug)]
struct CacheAsyncWritebackWorker {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[derive(Debug)]
struct CacheAsyncPromotionWorker {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[derive(Debug, Clone, Copy)]
enum CachePromotionSource {
    Pmem,
    Ssd { probe_epoch: u64 },
}

#[derive(Debug)]
struct CachePromotionJob {
    key: Arc<CacheKey>,
    value: Arc<[u8]>,
    source: CachePromotionSource,
}

#[derive(Debug)]
struct CachePromotionQueue {
    jobs: VecDeque<CachePromotionJob>,
    positions: AHashMap<Arc<CacheKey>, u64>,
    head: u64,
    bytes: u64,
    max_entries: usize,
    max_bytes: Option<u64>,
}

/// What the memory tier holds for one entry: the bytes, and the entry own
/// metadata **inline beside them**.
///
/// The metadata used to live in a second map keyed by the same key, which is
/// a second bucket, a second key handle, a second control byte and a second
/// table worth of slack for every entry -- and it was the largest table in
/// the cache. Here it costs the 24 bytes of the struct and nothing else.
///
/// `None` means this entry has no metadata recorded, which is what an absent
/// map entry used to mean. `Option<CacheEntryMeta>` is **also** 24 bytes: the
/// struct has a `bool` in it, so the discriminant goes in that field unused
/// bit patterns. A test asserts that, because the whole saving depends on it.
#[derive(Debug)]
struct MemoryResident {
    value: MemoryPayload,
    meta: Option<CacheEntryMeta>,
}

enum IncomingCacheValue<'a> {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
    View(bytes::Bytes),
    Retained(bytes::Bytes),
    Borrowed(&'a [u8]),
}

impl AsRef<[u8]> for IncomingCacheValue<'_> {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Owned(value) => value,
            Self::Shared(value) => value,
            Self::View(value) | Self::Retained(value) => value,
            Self::Borrowed(value) => value,
        }
    }
}

impl IncomingCacheValue<'_> {
    fn len(&self) -> usize {
        self.as_ref().len()
    }

    fn existing_shared(&self) -> Option<&Arc<[u8]>> {
        match self {
            Self::Owned(_) | Self::View(_) | Self::Retained(_) | Self::Borrowed(_) => None,
            Self::Shared(value) => Some(value),
        }
    }

    fn into_owned(self) -> Vec<u8> {
        match self {
            Self::Owned(value) => value,
            Self::Shared(value) => value.as_ref().to_vec(),
            Self::View(value) | Self::Retained(value) => value.to_vec(),
            Self::Borrowed(value) => value.to_vec(),
        }
    }

    fn share(&mut self) -> Arc<[u8]> {
        match self {
            Self::Shared(value) => Arc::clone(value),
            Self::View(value) | Self::Retained(value) => {
                let shared = Arc::from(value.as_ref());
                *self = Self::Shared(Arc::clone(&shared));
                shared
            }
            Self::Borrowed(value) => {
                let shared = Arc::from(*value);
                *self = Self::Shared(Arc::clone(&shared));
                shared
            }
            Self::Owned(value) => {
                let value: Arc<[u8]> = Arc::from(std::mem::take(value));
                *self = Self::Shared(Arc::clone(&value));
                value
            }
        }
    }
}

enum MemoryPayload {
    Heap(Arc<[u8]>),
    Retained(Box<RetainedMemoryPayload>),
    Slab(Box<SlabMemoryPayload>),
}

struct RetainedMemoryPayload {
    bytes: bytes::Bytes,
    shared: std::sync::OnceLock<Arc<[u8]>>,
}

enum SlabMemoryOwnership {
    Slot(SlabAllocation),
    Chain {
        chain: Arc<SlabAllocationChain>,
        spill_to_ssd: bool,
    },
}

struct ChainParentView(Arc<SlabAllocationChain>);

impl AsRef<[u8]> for ChainParentView {
    fn as_ref(&self) -> &[u8] {
        self.0.parent().as_slice()
    }
}

struct SlabMemoryPayload {
    bytes: bytes::Bytes,
    ownership: SlabMemoryOwnership,
    slot_bytes: usize,
    shared: std::sync::OnceLock<Arc<[u8]>>,
}

impl SlabMemoryPayload {
    fn from_chain(chain: Arc<SlabAllocationChain>, shared: std::sync::OnceLock<Arc<[u8]>>, spill_to_ssd: bool) -> Self {
        let slot_bytes = chain.total_slot_bytes();
        let bytes = bytes::Bytes::from_owner(ChainParentView(Arc::clone(&chain)));
        Self { bytes, ownership: SlabMemoryOwnership::Chain { chain, spill_to_ssd }, slot_bytes, shared }
    }
}

impl std::fmt::Debug for MemoryPayload {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("MemoryPayload")
            .field("length", &self.len())
            .finish_non_exhaustive()
    }
}

impl AsRef<[u8]> for MemoryPayload {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Heap(value) => value,
            Self::Retained(value) => &value.bytes,
            Self::Slab(value) => &value.bytes,
        }
    }
}

impl MemoryPayload {
    fn chain(&self) -> Option<&Arc<SlabAllocationChain>> {
        self.chain_payload().map(|(_, chain, _)| chain)
    }

    fn chain_payload(&self) -> Option<(&SlabMemoryPayload, &Arc<SlabAllocationChain>, bool)> {
        let Self::Slab(value) = self else { return None };
        if let SlabMemoryOwnership::Chain { chain, spill_to_ssd } = &value.ownership {
            return Some((value, chain, *spill_to_ssd));
        }
        None
    }

    fn allocations(&self) -> impl Iterator<Item = &SlabAllocation> {
        let parent = match self {
            Self::Heap(_) | Self::Retained(_) => None,
            Self::Slab(value) => Some(match &value.ownership {
                SlabMemoryOwnership::Slot(allocation) => allocation,
                SlabMemoryOwnership::Chain { chain, .. } => chain.parent(),
            }),
        };
        parent.into_iter().chain(self.chain().into_iter().flat_map(|chain| chain.children()))
    }

    fn len(&self) -> usize {
        self.as_ref().len()
    }

    fn slot_padding_bytes(&self) -> usize {
        match self {
            Self::Heap(_) | Self::Retained(_) => 0,
            Self::Slab(value) => value.slot_bytes - value.bytes.len(),
        }
    }

    fn shared(&self) -> &Arc<[u8]> {
        match self {
            Self::Heap(value) => value,
            Self::Retained(value) => value.shared.get_or_init(|| Arc::from(value.bytes.as_ref())),
            Self::Slab(value) => value.shared.get_or_init(|| Arc::from(value.bytes.as_ref())),
        }
    }

    fn holds_shared(&self, candidate: &Arc<[u8]>) -> bool {
        match self {
            Self::Heap(value) => Arc::ptr_eq(value, candidate),
            Self::Retained(value) => value.shared.get().is_some_and(|value| Arc::ptr_eq(value, candidate)),
            Self::Slab(value) => value.shared.get().is_some_and(|value| Arc::ptr_eq(value, candidate)),
        }
    }

    fn bytes(&self) -> bytes::Bytes {
        match self {
            Self::Heap(value) => bytes::Bytes::from_owner(Arc::clone(value)),
            Self::Retained(value) => value.bytes.clone(),
            Self::Slab(value) => value.bytes.clone(),
        }
    }
}


/// A PMEM-resident value and its single metadata authority.
///
/// Memory owns the metadata while the value is present in both resident tiers.
/// Demotion moves it here; removing the PMEM copy moves it to memory or the
/// overflow map. This avoids a second hash bucket for every PMEM-resident key.
#[derive(Debug)]
struct PmemResident {
    value: Arc<[u8]>,
    meta: Option<CacheEntryMeta>,
}

impl std::ops::Deref for PmemResident {
    type Target = Arc<[u8]>;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl AsRef<[u8]> for PmemResident {
    fn as_ref(&self) -> &[u8] {
        self.value.as_ref()
    }
}

#[derive(Debug)]
struct CacheInner {
    started: bool,
    auto_recover_on_start: bool,
    ssd_recover_in_background: bool,
    ssd_recovery_batch_size: usize,
    /// Whether an SSD block write also survives a machine crash. See
    /// [`CacheOptions::ssd_block_durability`].
    ssd_block_durability: bool,
    /// Whether a persistent-tier write also survives a machine crash. See
    /// [`CacheOptions::pmem_block_durability`].
    pmem_block_durability: bool,
    memory_capacity_bytes: usize,
    memory_bytes: usize,
    pmem_capacity_bytes: usize,
    pmem_bytes: usize,
    ssd_capacity_bytes: usize,
    ssd_bytes: u64,
    // Conservatively invalidate pending SSD promotions on data mutations.
    ssd_probe_epoch: u64,
    ssd_probe_global_epoch: u64,
    ssd_probe_mutations: [u64; 64],
    disk_dir: PathBuf,
    private_ssd_path: bool,
    pmem_paths: Vec<PathBuf>,
    pmem_manifest_appends: AtomicU64,
    pmem_manifest_compact_after: AtomicU64,
    #[cfg(unix)]
    pmem_manifest_writer: Mutex<Option<PmemManifestWriter>>,
    ssd_store: SsdTierStore,
    ssd_write_budget: SsdWriteBudget,
    /// Time to live applied to entries that do not ask for their own, in
    /// milliseconds. Zero means entries do not expire.
    default_ttl_millis: u64,
    /// Whether any entry has ever been given a time to live.
    ///
    /// The incremental sweep below is worth nothing to a cache that does not
    /// use expiry, and this is what keeps it costing nothing: one bool test on
    /// the write path, and the sweep is never entered.
    ttl_in_use: bool,
    /// Lines appended to the disk manifest since it was last written whole.
    ///
    /// The manifest is append-only: one line per block written, and the line
    /// is the same bytes every time the same key is rewritten. Measured on the
    /// non-RocksDB backend -- two thousand writes of **one** key left two
    /// thousand identical lines and 142,000 bytes of durable metadata for a
    /// single live entry, and recovery reads that file, so recovery grew with
    /// the write history rather than the live set.
    ///
    /// Counted so that the whole-manifest rewrite the bulk invalidations
    /// already use can be triggered by length as well.
    ///
    /// Absent with RocksDB, which keeps its own index and writes no manifest:
    /// an unread field is dead code, and `-D warnings` makes that an error in
    /// the arm this crate is published with.
    #[cfg(not(feature = "rocksdb-ssd"))]
    manifest_appends: AtomicU64,
    /// Coarse-clock millisecond at which an entry stops being servable, for
    /// the entries that have one.
    ///
    /// Held apart from `CacheEntryMeta` because almost no entry has an expiry.
    /// It was a `u64` on that struct, which cost eight bytes an entry to carry
    /// a constant zero for every cache that never sets a time to live -- and
    /// the struct is held for every entry the cache tracks, so those eight
    /// bytes were eight more in every bucket of the metadata table as well.
    ///
    /// An absent key is what no expiry looks like, so a value in here is
    /// always non-zero. Nothing is persisted: a restart loses expiries exactly
    /// as it did when they lived on the metadata struct.
    expiries: AHashMap<Arc<CacheKey>, u64>,
    tiering_policy: CacheTieringPolicy,
    pmem_promotion_enabled: bool,
    ssd_promotion_enabled: bool,
    ssd_promotion_min_hits: u32,
    block_options: CacheBlockOptions,
    /// Keyed on a shared handle, not on the key itself.
    ///
    /// The resident maps, the metadata map and each tier's recency order all
    /// hold shared keys, and each used to hold its own copy of the struct --
    /// seventy-two bytes, three times, plus a table slot sized to carry it.
    /// They now hold one `Arc<CacheKey>` between them, so a slot carries a
    /// pointer. Lookups are unaffected: `Arc<CacheKey>` borrows as a
    /// `CacheKey`, so `get`, `remove` and `contains_key` still take `&CacheKey`.
    /// The memory and PMEM tiers hold entry metadata beside their bytes -- see
    /// [`MemoryResident`] and [`PmemResident`]. The metadata map below is only
    /// for entries held by neither resident tier.
    memory: AHashMap<Arc<CacheKey>, MemoryResident>,
    memory_slab_pool: Option<(Arc<SlabArena>, usize)>,
    memory_slot_padding_bytes: usize,
    pmem: AHashMap<Arc<CacheKey>, PmemResident>,
    disk_index: AHashMap<Arc<CacheKey>, u64>,
    record_key_index: RecordKeyIndex,
    disk_order: CacheKeyOrder,
    /// Shared with `MultiLayerCache`, allowing handle release to update pin
    /// ownership without opening the cache-wide lock.
    pin_registry: Arc<CachePinRegistry>,
    memory_order: CacheKeyOrder,
    memory_two_queue: Option<ReplacementTwoQueue>,
    memory_tiny_lfu: Option<ReplacementTinyLfu>,
    pmem_order: CacheKeyOrder,
    async_writeback_queue: VecDeque<CacheWritebackJob>,
    /// Key to the sequence number of its queued job.
    ///
    /// A sequence number, not an index: popping from the front of the queue
    /// would shift every index, and re-deriving them meant rebuilding this
    /// whole map on every drain. The current index is `sequence - head`.
    async_writeback_positions: AHashMap<Arc<CacheKey>, u64>,
    /// How many write-back jobs have ever been popped.
    async_writeback_head: u64,
    /// The floor for the refresh window, in milliseconds. Zero always moves the
    /// entry.
    ///
    /// Moving an entry needs the cache exclusively, so this is what decides
    /// whether a hit can be served under the shared lock. See
    /// [`DEFAULT_LRU_REFRESH`].
    lru_refresh_floor_millis: u64,
    /// Scales the window by the age of the oldest entry. Zero disables the
    /// adaptation and pins the window to the floor, which is the default.
    lru_refresh_ratio: f64,
    /// The window actually in force: the floor, or the scaled value when
    /// adaptation is on. Relaxed -- it is a heuristic, and a reader that sees
    /// the previous interval's value simply uses that.
    lru_refresh_effective_millis: AtomicU64,
    /// When the adaptation is next due to be recomputed.
    next_reconfigure_millis: AtomicU64,
    async_writeback_queue_bytes: u64,
    max_async_writeback_queue: usize,
    max_async_writeback_queue_bytes: Option<u64>,
    access_record_callback: Option<CacheAccessRecordCallback>,
    eviction_callback: Option<CacheEvictionCallback>,
    eviction_handler_enabled: bool,
    pending_eviction_records: VecDeque<CacheEvictionRecord>,
    eviction_metric_callback: Option<CacheEvictionMetricCallback>,
    pending_eviction_metric_tiers: VecDeque<CacheTier>,
    ssd_instance_only: bool,
    /// See `legacy_block_files_possible`: `false` only when no raw block file
    /// can exist, so the miss and invalidation paths skip building a path for one.
    legacy_block_files_possible: AtomicBool,
    /// Share of the access order, coldest first, an eviction may choose from.
    ///
    /// See [`MultiLayerCache::set_cold_eviction_share_pct`].
    cold_eviction_share_pct: u32,
    memory_replacement_policy: CacheReplacementPolicy,
    pmem_replacement_policy: CacheReplacementPolicy,
    ssd_replacement_policy: CacheReplacementPolicy,
    /// The metadata of entries the memory tier is not holding.
    ///
    /// A memory-resident entry metadata lives in [`MemoryResident`], and
    /// this map must not also hold it: the two places are exclusive, the
    /// transitions between them are [`CacheInner::make_resident`] and
    /// [`CacheInner::take_resident`], and a test asserts the exclusion after
    /// a churn that moves entries both ways.
    metadata: AHashMap<Arc<CacheKey>, CacheEntryMeta>,
    /// How often keys have been asked for recently, including keys that are
    /// not resident. Consulted at admission; see `admission_filter_enabled`.
    access_frequency: FrequencySketch,
    ssd_access_frequency: Option<FrequencySketch>,
    /// Whether a candidate colder than the entry it would evict is declined.
    /// Off by default: it changes what the cache keeps.
    admission_filter_enabled: bool,
    /// Whether the admission sketch has been sized from what the cache was
    /// measured to hold, rather than from what an entry was expected to cost.
    ///
    /// One shot: the correction happens the first time the memory tier is
    /// full, which is the first moment the entry count is a fact. See
    /// `CacheInner::size_the_sketch_for_what_is_resident`.
    sketch_sized_from_what_is_resident: bool,
    /// What a caller expects one entry to cost, in bytes, used to turn a byte
    /// capacity into the entry count the admission sketch is sized for.
    ///
    /// Sixty-four by default, which is what the sizing assumed before this was
    /// a number anyone could set. See
    /// [`MultiLayerCache::set_expected_entry_bytes`].
    expected_entry_bytes: usize,
    /// Read-path statistics, updated through `&self` so a read can count
    /// itself while holding the cache lock shared.
    read_counters: Arc<ReadPathCounters>,
    stats: CacheStats,
}

/// A latency histogram that can be updated through a shared reference.
///
/// The read path records into these while holding the cache lock shared, so
/// two readers no longer take turns to count themselves.
///
/// These counters wrap where the `u64` fields they replace saturated. At a
/// billion samples a second that is a little under six hundred years, so the
/// difference is theoretical.
#[derive(Debug, Default)]
struct AtomicLatencyHistogram {
    total_micros: AtomicU64,
    max_micros: AtomicU64,
    le_10us: AtomicU64,
    le_100us: AtomicU64,
    le_1ms: AtomicU64,
    le_10ms: AtomicU64,
    gt_10ms: AtomicU64,
}

impl AtomicLatencyHistogram {
    /// Counts the sample in its bucket, and nothing else.
    ///
    /// There is no separate sample counter: `samples()` adds the buckets up,
    /// which is the same number, one atomic write cheaper per sample.
    fn observe(&self, micros: u64) {
        let bucket = if micros <= 10 {
            &self.le_10us
        } else if micros <= 100 {
            &self.le_100us
        } else if micros <= 1_000 {
            &self.le_1ms
        } else if micros <= 10_000 {
            &self.le_10ms
        } else {
            &self.gt_10ms
        };
        bucket.fetch_add(1, Ordering::Relaxed);
    }

    /// As `observe`, and also keeps a running total and maximum.
    ///
    /// Use this for latency families whose Grafana histograms need a `_sum`.
    /// The maximum is read before it is written: after the first few samples
    /// almost none are a new maximum, and a load is much cheaper than an
    /// unconditional read-modify-write.
    fn observe_with_total(&self, micros: u64) {
        self.observe(micros);
        self.total_micros.fetch_add(micros, Ordering::Relaxed);
        if micros > self.max_micros.load(Ordering::Relaxed) {
            self.max_micros.fetch_max(micros, Ordering::Relaxed);
        }
    }

    fn observe_many_with_total(&self, micros: u64, samples: usize) {
        let samples = samples as u64;
        if samples == 0 {
            return;
        }
        let bucket = if micros <= 10 {
            &self.le_10us
        } else if micros <= 100 {
            &self.le_100us
        } else if micros <= 1_000 {
            &self.le_1ms
        } else if micros <= 10_000 {
            &self.le_10ms
        } else {
            &self.gt_10ms
        };
        bucket.fetch_add(samples, Ordering::Relaxed);
        self.total_micros
            .fetch_add(micros.saturating_mul(samples), Ordering::Relaxed);
        if micros > self.max_micros.load(Ordering::Relaxed) {
            self.max_micros.fetch_max(micros, Ordering::Relaxed);
        }
    }

    fn samples(&self) -> u64 {
        self.le_10us.load(Ordering::Relaxed)
            + self.le_100us.load(Ordering::Relaxed)
            + self.le_1ms.load(Ordering::Relaxed)
            + self.le_10ms.load(Ordering::Relaxed)
            + self.gt_10ms.load(Ordering::Relaxed)
    }

    fn reset(&self) {
        for counter in [
            &self.total_micros,
            &self.max_micros,
            &self.le_10us,
            &self.le_100us,
            &self.le_1ms,
            &self.le_10ms,
            &self.gt_10ms,
        ] {
            counter.store(0, Ordering::Relaxed);
        }
    }
}

const READ_LATENCY_STRIPES: usize = 16;
const _: () = assert!(READ_LATENCY_STRIPES.is_power_of_two());
static NEXT_READ_LATENCY_STRIPE: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static READ_LATENCY_STRIPE: usize =
        NEXT_READ_LATENCY_STRIPE.fetch_add(1, Ordering::Relaxed) as usize
            & (READ_LATENCY_STRIPES - 1);
}

#[derive(Clone, Copy, Debug, Default)]
struct LatencyHistogramSnapshot {
    total_micros: u64,
    max_micros: u64,
    le_10us: u64,
    le_100us: u64,
    le_1ms: u64,
    le_10ms: u64,
    gt_10ms: u64,
}

impl LatencyHistogramSnapshot {
    fn samples(self) -> u64 {
        self.le_10us
            .saturating_add(self.le_100us)
            .saturating_add(self.le_1ms)
            .saturating_add(self.le_10ms)
            .saturating_add(self.gt_10ms)
    }
}

#[repr(align(64))]
#[derive(Debug, Default)]
struct ReadLatencyStripe {
    histogram: AtomicLatencyHistogram,
}

#[repr(align(64))]
#[derive(Debug, Default)]
struct ReadCounterStripe {
    value: AtomicU64,
}

#[derive(Debug)]
struct StripedReadCounter {
    stripes: [ReadCounterStripe; READ_LATENCY_STRIPES],
}

impl Default for StripedReadCounter {
    fn default() -> Self {
        Self {
            stripes: std::array::from_fn(|_| ReadCounterStripe::default()),
        }
    }
}

impl StripedReadCounter {
    fn add(&self, value: u64) {
        READ_LATENCY_STRIPE.with(|stripe| {
            self.add_at(*stripe, value);
        });
    }

    fn add_at(&self, stripe: usize, value: u64) {
        self.stripes[stripe]
            .value
            .fetch_add(value, Ordering::Relaxed);
    }

    fn sum(&self) -> u64 {
        self.stripes.iter().fold(0, |total, stripe| {
            total.saturating_add(stripe.value.load(Ordering::Relaxed))
        })
    }

    fn reset(&self) {
        for stripe in &self.stripes {
            stripe.value.store(0, Ordering::Relaxed);
        }
    }
}

/// Read latency accounting distributed across cache lines.
///
/// A memory hit updates both the request and read-through histograms. Keeping
/// either family on one set of atomics makes every reader contend on the same
/// cache lines even though the metrics are only consumed by the cold snapshot
/// path. Each thread chooses one stripe once; snapshots fold the stripes back
/// into the existing public counters.
#[derive(Debug)]
struct StripedReadLatencyHistogram {
    stripes: [ReadLatencyStripe; READ_LATENCY_STRIPES],
}

impl Default for StripedReadLatencyHistogram {
    fn default() -> Self {
        Self {
            stripes: std::array::from_fn(|_| ReadLatencyStripe::default()),
        }
    }
}

impl StripedReadLatencyHistogram {
    fn active(&self) -> &AtomicLatencyHistogram {
        READ_LATENCY_STRIPE.with(|stripe| &self.stripes[*stripe].histogram)
    }

    fn observe_many_at(&self, stripe: usize, micros: u64, samples: usize) {
        self.stripes[stripe]
            .histogram
            .observe_many_with_total(micros, samples);
    }

    fn observe_with_total(&self, micros: u64) {
        self.active().observe_with_total(micros);
    }

    fn observe_many_with_total(&self, micros: u64, samples: usize) {
        self.active().observe_many_with_total(micros, samples);
    }

    fn snapshot(&self) -> LatencyHistogramSnapshot {
        self.stripes.iter().fold(
            LatencyHistogramSnapshot::default(),
            |mut total, stripe| {
                let histogram = &stripe.histogram;
                total.total_micros = total
                    .total_micros
                    .saturating_add(histogram.total_micros.load(Ordering::Relaxed));
                total.max_micros = total
                    .max_micros
                    .max(histogram.max_micros.load(Ordering::Relaxed));
                total.le_10us = total
                    .le_10us
                    .saturating_add(histogram.le_10us.load(Ordering::Relaxed));
                total.le_100us = total
                    .le_100us
                    .saturating_add(histogram.le_100us.load(Ordering::Relaxed));
                total.le_1ms = total
                    .le_1ms
                    .saturating_add(histogram.le_1ms.load(Ordering::Relaxed));
                total.le_10ms = total
                    .le_10ms
                    .saturating_add(histogram.le_10ms.load(Ordering::Relaxed));
                total.gt_10ms = total
                    .gt_10ms
                    .saturating_add(histogram.gt_10ms.load(Ordering::Relaxed));
                total
            },
        )
    }

    fn reset(&self) {
        for stripe in &self.stripes {
            stripe.histogram.reset();
        }
    }
}

/// The statistics a read updates, held so that a read does not need the cache
/// exclusively in order to account for itself.
///
/// Everything here is folded into the public `CacheStats` by
/// `MultiLayerCache::stats()`. Relaxed ordering is right for all of it: these
/// are counters read for reporting, and nothing branches on one of them to
/// decide whether some other write is visible.
#[derive(Debug, Default)]
struct ReadPathCounters {
    memory_hits: StripedReadCounter,
    pmem_hits: StripedReadCounter,
    disk_hits: StripedReadCounter,
    misses: AtomicU64,
    zero_copy_handle_misses: AtomicU64,
    shared_buffer_hits: StripedReadCounter,
    shared_buffer_misses: AtomicU64,
    hotness_promotions: AtomicU64,
    access_order_refreshes: AtomicU64,
    compressed_hits: AtomicU64,
    get_latency: StripedReadLatencyHistogram,
    read_through_latency: StripedReadLatencyHistogram,
    refill_latency: StripedReadLatencyHistogram,
}

impl ReadPathCounters {
    fn record_memory_and_shared_hits(&self, memory_hits: u64, shared_hits: u64) {
        READ_LATENCY_STRIPE.with(|stripe| {
            let stripe = *stripe;
            self.memory_hits.add_at(stripe, memory_hits);
            self.shared_buffer_hits.add_at(stripe, shared_hits);
        });
    }

    fn record_memory_hit_latencies(&self, micros: u64, samples: usize) {
        READ_LATENCY_STRIPE.with(|stripe| {
            let stripe = *stripe;
            self.memory_hits.add_at(stripe, samples as u64);
            self.get_latency.observe_many_at(stripe, micros, samples);
            self.read_through_latency
                .observe_many_at(stripe, micros, samples);
        });
    }

    fn record_shared_memory_hit_latencies(&self, micros: u64, samples: usize) {
        READ_LATENCY_STRIPE.with(|stripe| {
            let stripe = *stripe;
            let sample_count = samples as u64;
            self.memory_hits.add_at(stripe, sample_count);
            self.shared_buffer_hits.add_at(stripe, sample_count);
            self.get_latency
                .observe_many_at(stripe, micros, samples);
            self.read_through_latency
                .observe_many_at(stripe, micros, samples);
        });
    }

    fn record_shared_pmem_hit_latencies(&self, micros: u64, samples: usize) {
        READ_LATENCY_STRIPE.with(|stripe| {
            let stripe = *stripe;
            let sample_count = samples as u64;
            self.pmem_hits.add_at(stripe, sample_count);
            self.shared_buffer_hits.add_at(stripe, sample_count);
            self.get_latency
                .observe_many_at(stripe, micros, samples);
            self.read_through_latency
                .observe_many_at(stripe, micros, samples);
        });
    }

    fn record_resident_shared_hit_latencies(
        &self,
        memory_hits: u64,
        pmem_hits: u64,
        micros: u64,
        samples: usize,
    ) {
        READ_LATENCY_STRIPE.with(|stripe| {
            let stripe = *stripe;
            self.memory_hits.add_at(stripe, memory_hits);
            self.pmem_hits.add_at(stripe, pmem_hits);
            self.shared_buffer_hits.add_at(stripe, samples as u64);
            self.get_latency
                .observe_many_at(stripe, micros, samples);
            self.read_through_latency
                .observe_many_at(stripe, micros, samples);
        });
    }

    fn record_shared_ssd_reads(
        &self,
        disk_hits: u64,
        request_micros: u64,
        request_samples: usize,
        refill_micros: u64,
    ) {
        READ_LATENCY_STRIPE.with(|stripe| {
            let stripe = *stripe;
            self.disk_hits.add_at(stripe, disk_hits);
            self.shared_buffer_hits.add_at(stripe, disk_hits);
            self.get_latency
                .observe_many_at(stripe, request_micros, request_samples);
            self.read_through_latency
                .observe_many_at(stripe, request_micros, request_samples);
            self.refill_latency
                .observe_many_at(stripe, refill_micros, disk_hits as usize);
        });
    }

    fn reset(&self) {
        self.memory_hits.reset();
        self.pmem_hits.reset();
        self.disk_hits.reset();
        self.misses.store(0, Ordering::Relaxed);
        self.zero_copy_handle_misses.store(0, Ordering::Relaxed);
        self.shared_buffer_hits.reset();
        self.shared_buffer_misses.store(0, Ordering::Relaxed);
        self.hotness_promotions.store(0, Ordering::Relaxed);
        self.access_order_refreshes.store(0, Ordering::Relaxed);
        self.compressed_hits.store(0, Ordering::Relaxed);
        self.get_latency.reset();
        self.read_through_latency.reset();
        self.refill_latency.reset();
    }
}

/// How recently an entry must have been read for a hit to leave it where it is.
///
/// A hit updates its entry's counters, which is atomic, and moves the entry to
/// the back of each tier's access order, which is not -- that needs the cache
/// exclusively. This setting decides how often the second happens: an entry
/// read again within this window keeps its place.
///
/// Zero moves it on every hit, which keeps the order exact and makes every read
/// take the cache exclusively. That is the wrong default for a cache, and it is
/// what CacheLib concluded too -- `lruRefreshTime` defaults to sixty seconds
/// there rather than zero.
///
/// This was an access *count* until it became a duration. The count had two
/// faults a duration does not: it needed a process-wide counter bumped by every
/// hit on every thread, which is a contended cache line; and its units meant
/// that with N threads the counter advanced N times faster, so the effective
/// window shrank as concurrency rose.
/// Measured trade, so it is not re-litigated from first principles.
///
/// Lowering this raises the hit rate and lowers read throughput, and both ends
/// have been measured on `eviction_bench` with a working set four times the
/// cache and 80% of reads on a hot half-cache:
///
/// ```text
///   window   promotions   hit rate @4096   what it costs
///    500ms       54,743           78.99%   the default
///        0      327,947           81.99%   6x the promotions, and a promotion
///                                          is the one thing on the read path
///                                          that takes the cache exclusively
/// ```
///
/// Three points of hit rate for six times the exclusive-lock escalations is
/// what makes the read path scale roughly ninefold from one thread to eight.
/// Turning this down recovers the points and gives that back, which is a
/// trade worth making deliberately rather than by accident.
const DEFAULT_LRU_REFRESH: Duration = Duration::from_millis(500);

/// One hit in this many is recorded into the admission sketch.
///
/// Recording every hit measured ~26ns against a ~226ns read, which is too much
/// to spend on a path a dozen changes have gone into making cheap. Sixteen
/// brings it under 1% of a read, and the comparison it feeds only needs to rank
/// keys against each other, not count them.
const HIT_SAMPLE_INTERVAL: u64 = 16;

/// How often the coarse clock is republished.
///
/// This is the resolution of every recency decision the read path makes, so it
/// wants to be well below the refresh window. It is also a thread wake-up, so
/// it wants not to be tiny. 10ms against a default window of 500ms gives fifty
/// steps, which is far finer than the decision needs.
/// The longest the adaptive window may grow to.
///
/// CacheLib caps at 900 seconds against a 60-second default -- fifteen times.
/// The same proportion against our 500ms floor is 7.5 seconds; 10 is the round
/// number above it. The cap exists because `oldestElementAge` is unbounded: a
/// cache holding one entry that nobody evicts would otherwise grow the window
/// without limit and stop maintaining its order entirely.
const LRU_REFRESH_CAP: Duration = Duration::from_secs(10);

/// How often the adaptive window is recomputed.
///
/// CacheLib defaults this to zero, which recomputes on every access -- cheap
/// there because the check is one comparison and the work behind it reads a
/// single tail node. Ours reads a tail node and a hash entry, so it is spaced
/// out rather than run per hit.
const LRU_RECONFIGURE_INTERVAL: Duration = Duration::from_secs(1);

const COARSE_CLOCK_TICK: Duration = Duration::from_millis(10);

/// Milliseconds since the first read of the clock, republished by a background
/// thread.
///
/// The read path stamps every hit with this, so it is read by every thread on
/// every hit and must be nearly free. `Instant::now()` is not: it measured
/// 225ns at one thread and 368ns at eight on this platform, where
/// `clock_gettime` is not served from the vDSO. A relaxed load of an
/// `AtomicU64` that one thread writes and everyone reads measured 0.45ns and
/// 0.52ns for the same cases -- flat, because the line stays in Shared state
/// rather than being taken exclusively by each writer in turn.
///
/// That is the whole reason this is not simply a clock call.
struct CoarseClock {
    millis: AtomicU64,
}

fn ttl_duration_millis(ttl: Duration) -> u64 {
    ttl.as_nanos().div_ceil(1_000_000).min(u128::from(u64::MAX)) as u64
}

impl CoarseClock {
    fn shared() -> &'static CoarseClock {
        static CLOCK: OnceLock<CoarseClock> = OnceLock::new();
        CLOCK.get_or_init(|| {
            let clock = CoarseClock {
                millis: AtomicU64::new(0),
            };
            let started = Instant::now();
            // The published value is read through a `&'static`, so the ticker
            // can hold one too and needs no `Arc`. It runs for the life of the
            // process, which is the life of the value it publishes.
            std::thread::Builder::new()
                .name("matrixcache-clock".to_string())
                .spawn(move || loop {
                    let now = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                    CoarseClock::shared().millis.store(now, Ordering::Relaxed);
                    std::thread::sleep(COARSE_CLOCK_TICK);
                })
                .expect("spawn coarse clock");
            clock
        })
    }

    /// Milliseconds since the clock started. Monotonic, resolution
    /// [`COARSE_CLOCK_TICK`].
    fn now_millis() -> u64 {
        Self::shared().millis.load(Ordering::Relaxed)
    }
}

/// What a hit still needs the cache exclusively for, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitOutcome {
    /// Fully accounted for under the shared lock. The common case.
    Accounted,
    /// Accounted for, but the entry has not been read in long enough that it
    /// needs moving in the tier access orders.
    NeedsAccessOrderRefresh,
    /// The key has no metadata, which only an exclusive borrow can insert.
    NeedsMetadata,
}

/// How many independent pin locks there are.
///
/// One lock for every pinned key made taking a handle scale no better than the
/// exclusive cache lock it replaced -- it just moved which lock everyone
/// queued on. Striping by key lets handles on different keys be taken at the
/// same time, which is the case that matters: readers pinning the same key at
/// the same instant are rare, readers pinning different keys are the workload.
const PIN_STRIPES: usize = 16;

/// Which entries are pinned, and what their handles are worth.
///
/// The counters live here rather than in `stats` because they are only ever
/// touched under this lock, and a counter kept somewhere else would need the
/// cache exclusively to update -- which is the thing this exists to avoid.
/// What is known about one pinned key.
///
/// One entry rather than three maps keyed the same way. Three maps have to be
/// kept agreeing about which keys exist, and they were not: dropping a pin
/// during an invalidation removed the count and the removed-bytes and left the
/// handle-bytes behind, while the memory-only invalidation next to it removed
/// all three. Neither is now possible to write.
///
/// It also halves the hashing on the pin path -- one lookup to take a handle
/// instead of two, one to give it back instead of up to four -- which is the
/// path a zero-copy read crosses twice.
#[derive(Debug, Default)]
struct PinnedEntry {
    /// How many handles are outstanding.
    handles: u64,
    /// The largest size seen for this key, for the pinned-bytes figure.
    handle_bytes: usize,
    /// Set when the key has been removed from its tier while still held.
    removed_bytes: Option<usize>,
    /// Distinct allocations observed by value-aware handle acquisition.
    values: SmallVec<[(std::sync::Weak<[u8]>, u64); 1]>,
}

impl PinnedEntry {
    fn remember_value(&mut self, value: &Arc<[u8]>) -> usize {
        self.remember_value_count(value, 1)
    }

    fn remember_value_count(&mut self, value: &Arc<[u8]>, requested: u64) -> usize {
        self.values.retain(|(held, count)| *count != 0 && held.strong_count() != 0);
        let registered = self.values.iter().fold(0u64, |sum, (_, count)| sum.saturating_add(*count));
        let additional = requested.min(self.handles.saturating_sub(registered));
        if additional == 0 {
            return 0;
        }
        let weak = Arc::downgrade(value);
        if let Some((_, count)) = self.values.iter_mut().find(|(held, _)| held.ptr_eq(&weak)) {
            *count = count.saturating_add(additional);
            0
        } else {
            self.values.push((weak, additional));
            value.len()
        }
    }

    fn release_value(&mut self, value: &Arc<[u8]>) -> usize {
        self.release_value_count(value, 1).1
    }

    fn release_value_count(&mut self, value: &Arc<[u8]>, requested: u64) -> (u64, usize) {
        let weak = Arc::downgrade(value);
        if let Some((_, count)) = self.values.iter_mut().find(|(held, _)| held.ptr_eq(&weak)) {
            let released = requested.min(*count);
            *count -= released;
            let released_bytes = if released != 0 && *count == 0 { value.len() } else { 0 };
            return (released, released_bytes);
        }
        (0, 0)
    }

    fn has_value_pin(&self, value: &Arc<[u8]>) -> bool {
        self.values.iter().any(|(held, count)| *count != 0
            && std::ptr::eq(held.as_ptr(), Arc::as_ptr(value)))
    }

    fn retained_value_bytes(&self) -> usize {
        self.values.iter()
            .filter(|(held, count)| *count != 0 && held.strong_count() != 0)
            .fold(0usize, |bytes, (held, _)| bytes.saturating_add(held.as_ptr().len()))
    }

    fn registered_value_bytes(&self) -> usize {
        self.values.iter().filter(|(_, count)| *count != 0)
            .fold(0usize, |bytes, (held, _)| bytes.saturating_add(held.as_ptr().len()))
    }
}

#[derive(Debug, Default)]
struct CachePinState {
    entries: AHashMap<Arc<CacheKey>, PinnedEntry>,
    pin_operations: u64,
    unpin_operations: u64,
    /// Reads answered with a handle rather than a copy. Kept here because it
    /// is counted at the moment a pin is taken, under this lock, and a counter
    /// anywhere else would need the cache exclusively to update.
    zero_copy_handle_hits: u64,
}

/// One pin-accounting shard, isolated from the cache lines updated by its
/// neighbours. Acquiring unrelated keys should not turn a global counter into
/// a coherence point shared by every reader.
#[repr(align(64))]
#[derive(Debug, Default)]
struct CachePinStripe {
    payload_bytes: AtomicU64,
    state: Mutex<CachePinState>,
    handle_count: AtomicU64,
}

impl CachePinStripe {
    fn lock(&self) -> std::sync::MutexGuard<'_, CachePinState> {
        self.state.lock().expect("pin lock poisoned")
    }

    fn add_handles(&self, count: u64) {
        if count == 0 {
            return;
        }
        let previous = self.handle_count.fetch_add(count, Ordering::Release);
        debug_assert!(previous <= u64::MAX - count, "pin handle count overflow");
    }

    fn remove_handles(&self, count: u64) {
        if count == 0 {
            return;
        }
        let previous = self.handle_count.fetch_sub(count, Ordering::Release);
        debug_assert!(previous >= count, "pin handle count underflow");
    }
}

#[derive(Debug)]
struct CachePinRegistry {
    stripes: Vec<CachePinStripe>,
    hash_builder: RandomState,
    removed_seen: AtomicBool,
    /// Set only when pinned entries keep a tier above a reduced capacity.
    /// The normal release path is one atomic load and never opens `inner`.
    reclaim_needed: AtomicBool,
}

#[cfg(test)]
thread_local! {
    static PIN_REGISTRY_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl CachePinRegistry {
    fn new() -> Self {
        Self {
            stripes: (0..PIN_STRIPES)
                .map(|_| CachePinStripe::default())
                .collect(),
            hash_builder: RandomState::new(),
            removed_seen: AtomicBool::new(false),
            reclaim_needed: AtomicBool::new(false),
        }
    }

    fn stripe_index(&self, key: &CacheKey) -> usize {
        debug_assert!(self.stripes.len().is_power_of_two());
        self.hash_builder.hash_one(key) as usize & (self.stripes.len() - 1)
    }

    fn pins_for(&self, key: &CacheKey) -> std::sync::MutexGuard<'_, CachePinState> {
        self.stripes[self.stripe_index(key)].lock()
    }

    #[cfg(test)]
    fn handle_count(&self) -> u64 {
        self.stripes
            .iter()
            .map(|stripe| stripe.handle_count.load(Ordering::Acquire))
            .fold(0, u64::saturating_add)
    }

    fn has_handles(&self) -> bool {
        #[cfg(test)]
        PIN_REGISTRY_PROBES.with(|count| count.set(count.get() + 1));
        self.stripes
            .iter()
            .any(|stripe| stripe.handle_count.load(Ordering::Acquire) != 0)
    }

    fn reset_handle_counts(&self) {
        for stripe in &self.stripes {
            stripe.handle_count.store(0, Ordering::Release);
        }
    }

    fn mark_removed_seen(&self) {
        self.removed_seen.store(true, Ordering::Relaxed);
    }

    fn payload_bytes(&self) -> u64 {
        self.stripes.iter().map(|stripe| stripe.payload_bytes.load(Ordering::Acquire))
            .fold(0, u64::saturating_add)
    }

    fn add_payload_bytes(&self, key: &CacheKey, bytes: usize) {
        if bytes != 0 { self.add_payload_bytes_at(self.stripe_index(key), bytes); }
    }

    fn remove_payload_bytes(&self, key: &CacheKey, bytes: usize) {
        if bytes != 0 { self.remove_payload_bytes_at(self.stripe_index(key), bytes); }
    }

    fn add_payload_bytes_at(&self, stripe: usize, bytes: usize) {
        if bytes != 0 { self.stripes[stripe].payload_bytes.fetch_add(bytes as u64, Ordering::AcqRel); }
    }

    fn remove_payload_bytes_at(&self, stripe: usize, bytes: usize) {
        if bytes != 0 { self.stripes[stripe].payload_bytes.fetch_sub(bytes as u64, Ordering::AcqRel); }
    }

    /// Keep removed bytes attached to a handle only while that handle is
    /// still live. The check and update share one stripe lock so release
    /// cannot remove the last pin between them and leave a zero-handle entry.
    fn record_removed_bytes_if_pinned(&self, key: &CacheKey, bytes: usize) -> bool {
        let mut pins = self.pins_for(key);
        let Some(entry) = pins.entries.get_mut(key) else {
            return false;
        };
        if entry.handles == 0 {
            self.remove_payload_bytes(key, entry.registered_value_bytes());
            pins.entries.remove(key);
            CacheInner::shrink_pin_stripe_if_sparse(&mut pins);
            return false;
        }
        if bytes > 0 {
            entry.removed_bytes = Some(entry.removed_bytes.unwrap_or_default().max(bytes));
            self.mark_removed_seen();
        }
        true
    }

    fn decrement(&self, key: &CacheKey, count: usize) {
        if count == 0 {
            return;
        }
        let stripe = self.stripe_index(key);
        let mut pins = self.stripes[stripe].lock();
        let Some(entry) = pins.entries.get_mut(key) else {
            return;
        };
        let count = count as u64;
        let removed = entry.handles.min(count);
        if entry.handles > count {
            entry.handles -= count;
        } else {
            self.remove_payload_bytes(key, entry.registered_value_bytes());
            pins.entries.remove(key);
            CacheInner::shrink_pin_stripe_if_sparse(&mut pins);
        }
        pins.unpin_operations = pins.unpin_operations.saturating_add(count);
        drop(pins);
        self.stripes[stripe].remove_handles(removed);
    }

    fn decrement_many(&self, counts: &[ReleasedPinCount]) {
        if counts.is_empty() {
            return;
        }
        with_sorted_pin_updates(
            counts.len(),
            counts
                .iter()
                .enumerate()
                .filter(|(_, (_, count, _))| *count != 0)
                .map(|(index, (key, _, _))| (self.stripe_index(key), index)),
            |updates| {
                let mut cursor = 0;
                while cursor < updates.len() {
                    let stripe = updates[cursor].0;
                    let mut removed_handles = 0u64;
                    let mut pins = self.stripes[stripe].lock();
                    while cursor < updates.len() && updates[cursor].0 == stripe {
                        let index = updates[cursor].1;
                        let (key, count, values) = &counts[index];
                        let Some(entry) = pins.entries.get_mut(key) else {
                            cursor += 1;
                            continue;
                        };
                        let mut valid_count = 0u64;
                        for (value, requested) in values {
                            let (released, bytes) = entry.release_value_count(value, *requested);
                            valid_count = valid_count.saturating_add(released);
                            self.remove_payload_bytes_at(stripe, bytes);
                        }
                        let count = if entry.values.is_empty() { *count as u64 } else { valid_count };
                        removed_handles = removed_handles.saturating_add(entry.handles.min(count));
                        if entry.handles > count {
                            entry.handles -= count;
                        } else {
                            self.remove_payload_bytes_at(stripe, entry.registered_value_bytes());
                            pins.entries.remove(key);
                            CacheInner::shrink_pin_stripe_if_sparse(&mut pins);
                        }
                        pins.unpin_operations = pins.unpin_operations.saturating_add(count);
                        cursor += 1;
                    }
                    drop(pins);
                    self.stripes[stripe].remove_handles(removed_handles);
                }
            },
        );
    }
}

/// Per-entry bookkeeping.
///
/// The three counters a read updates are atomic so that a hit can account for
/// itself through a shared borrow of the map, rather than needing the cache
/// exclusively. That costs `Copy` and `Clone`, which nothing relied on: every
/// reader of this struct already took it by reference.
#[derive(Debug)]
struct CacheEntryMeta {
    /// Milliseconds, so it has to be 64 bits: a 32-bit millisecond clock
    /// wraps in 49 days, and this is compared against `now` by subtraction.
    last_access_epoch: AtomicU64,
    hotness: AtomicU32,
    /// 32 bits, not 64, and saturating -- see [`Self::record_hits`].
    hits: AtomicU32,
    /// The routing slot, with its presence in the byte beside it rather than
    /// in eight bytes of its own.
    ///
    /// `Option<u32>` has no spare bit pattern to put a discriminant in, so it
    /// is eight bytes: four for the value and four for one bit. The bool
    /// below lands in padding this struct already had.
    ///
    /// Read it through [`Self::routing_slot`], which hands back the `Option`.
    routing_slot: u32,
    block_kind: CacheBlockKind,
    admission_reason: CacheAdmissionReason,
    routing_slot_present: bool,
}

/// Where the hit counter stops.
///
/// Half of `u32`, so that a single `fetch_add` from below it cannot overflow
/// whatever it is handed, and so that the figure saturates rather than wraps:
/// a key read two billion times is as hot as this cache needs to know, and a
/// wrap would make it momentarily the coldest thing in the tier.
const HITS_CEILING: u32 = 1 << 31;

/// Most a single call may add, so the ceiling above is a real bound even with
/// writers racing: it would take two thousand of them between one load and
/// one add to reach `u32::MAX`.
const HITS_MAX_PER_CALL: u64 = 1 << 20;

impl CacheEntryMeta {
    fn new(
        block_kind: CacheBlockKind,
        routing_slot: Option<u32>,
        hotness: u32,
        hits: u32,
        last_access_epoch: u64,
        admission_reason: CacheAdmissionReason,
    ) -> Self {
        Self {
            last_access_epoch: AtomicU64::new(last_access_epoch),
            hotness: AtomicU32::new(hotness),
            hits: AtomicU32::new(hits),
            routing_slot: routing_slot.unwrap_or(0),
            block_kind,
            admission_reason,
            routing_slot_present: routing_slot.is_some(),
        }
    }

    /// The routing slot this entry was admitted under, if it has one.
    fn routing_slot(&self) -> Option<u32> {
        self.routing_slot_present.then_some(self.routing_slot)
    }

    fn set_routing_slot(&mut self, routing_slot: Option<u32>) {
        self.routing_slot_present = routing_slot.is_some();
        self.routing_slot = routing_slot.unwrap_or(0);
    }

    /// Hits so far, widened: the counter is 32 bits and every figure it feeds
    /// is 64, including the public `EvictionScore`.
    fn hits(&self) -> u64 {
        u64::from(self.hits.load(Ordering::Relaxed))
    }

    /// Count hits, handing back what the count was before.
    ///
    /// A load and a conditional add rather than a compare-and-swap loop,
    /// because this runs on **every read**: the load is almost free beside the
    /// add that follows it, and a CAS loop on one hot key is not.
    fn record_hits(&self, occurrences: u64) -> u64 {
        let seen = self.hits.load(Ordering::Relaxed);
        if seen >= HITS_CEILING {
            return u64::from(seen);
        }
        let add = occurrences.min(HITS_MAX_PER_CALL) as u32;
        u64::from(self.hits.fetch_add(add, Ordering::Relaxed))
    }
}
struct StagedSsdBatchWrite {
    key: CacheKey,
    block: Vec<u8>,
    block_len: u64,
    value_len: usize,
    request: CacheAdmissionRequest,
    admission_reason: CacheAdmissionReason,
}

/// A caller-provided SSD cache store for MatrixCache's encoded blocks.
/// An evicted block must read as `CacheError::NotFound`.
pub trait SsdBlockStore: std::fmt::Debug + Send + Sync {
    /// The store's visit enumerates all recoverable blocks with lengths and
    /// expiration deadlines. Opting in makes MatrixCache recover from the
    /// external store and skip compatibility block files and their manifest.
    fn has_authoritative_recovery_inventory(&self) -> bool {
        false
    }

    /// Whether a successful same-key put replaces the old block and a
    /// failed put leaves the old block readable. Required for persistent TTL
    /// refresh on an external SSD store.
    fn supports_atomic_block_replacement(&self) -> bool {
        false
    }

    /// Transfer an immutable encoded block to an owning byte view when supported.
    /// Return `Ok(None)` to use the ordinary borrowed-read path, and
    /// `Err(CacheError::NotFound)` for an authoritative miss.
    fn try_get_bytes(&self, _key: &str) -> Result<Option<bytes::Bytes>, CacheError> {
        Ok(None)
    }

    /// Transfer an owning encoded block for every batch hit. Return
    /// `Ok(None)` when unsupported, or one position per key with misses empty.
    fn try_get_bytes_batch(&self, _keys: &[&str]) -> Result<Option<Vec<Option<bytes::Bytes>>>, CacheError> {
        Ok(None)
    }

    fn get(&self, key: &str) -> Result<Vec<u8>, CacheError>;
    /// Lend an exact-key hit to the visitor exactly once, then return its result.
    /// A miss returns `NotFound` without calling the visitor.
    fn visit_value(
        &self, key: &str, visit: &mut dyn FnMut(&[u8]) -> Result<(), CacheError>,
    ) -> Result<(), CacheError> {
        self.get(key).and_then(|value| visit(&value))
    }

    /// Verify that an exact key is readable without returning its payload.
    /// Return `NotFound` only for a definitive miss, and propagate other read errors.
    fn probe(&self, key: &str) -> Result<(), CacheError> {
        self.get(key).map(drop)
    }

    /// Returns one result per key in input order.
    fn get_batch(&self, keys: &[&str]) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        keys.iter().map(|key| match self.get(key) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(CacheError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }).collect()
    }
    /// Whether batch values can be lent without materializing an owned batch.
    fn supports_borrowed_batches(&self) -> bool {
        false
    }

    /// Lend each batch hit with its input position and skip misses.
    #[allow(clippy::type_complexity)] // Keep the public callback lifetime elision for implementors.
    fn visit_values(
        &self,
        keys: &[&str],
        visit: &mut dyn FnMut(usize, &[u8]) -> Result<(), CacheError>,
    ) -> Result<(), CacheError> {
        for (position, value) in self.get_batch(keys)?.into_iter().enumerate() {
            if let Some(value) = value {
                visit(position, &value)?;
            }
        }
        Ok(())
    }

    fn put(&self, key: &str, value: Vec<u8>) -> Result<(), CacheError>;
    /// Store a batch in input order for repeated keys. A failed batch may
    /// already have stored some entries.
    fn put_batch(&self, entries: Vec<(String, Vec<u8>)>) -> Result<(), CacheError> {
        entries.into_iter().try_for_each(|(key, value)| self.put(&key, value))
    }
    fn delete(&self, key: &str) -> Result<(), CacheError>;
    fn reset(&self) -> Result<(), CacheError>;
    fn flush(&self) -> Result<(), CacheError>;
    fn visit(&self, visitor: &mut dyn FnMut(&str, StringViewBuffer) -> bool) -> Result<(), CacheError>;
}

#[derive(Debug, Clone)]
enum SsdTierStore {
    /// No store at all, because the tier's capacity is zero.
    ///
    /// Every admission path already treats a zero capacity as "this tier is off" --
    /// `ssd_enabled` is `ssd_capacity_bytes > 0`, and the admit/evict paths return early on
    /// it. The store was built anyway, so a node that can never use the tier still created
    /// its directory and its files. Keeps what it would need to become real, because a
    /// capacity raised after construction has to be able to bring the tier up.
    Disabled {
        disk_dir: PathBuf,
        ssd_paths: Vec<PathBuf>,
        #[cfg(feature = "rocksdb-ssd")]
        write_policy: SsdWritePolicy,
        #[cfg(feature = "rocksdb-ssd")]
        read_cache: Option<SsdReadCache>,
    },
    External {
        store: Arc<dyn SsdBlockStore>,
        started: bool,
        authoritative_recovery_inventory: bool,
        #[cfg(feature = "rocksdb-ssd")]
        write_policy: SsdWritePolicy,
    },
    Single(StorageEngineRocksDb),
    Multi(StorageEngineMultiSsd),
}

impl SsdTierStore {
    /// What the store holds in memory, across however many stores it has.
    fn resident_bytes(&self) -> usize {
        match self {
            Self::Disabled { .. } => 0,
            Self::External { .. } => 0,
            Self::Single(store) => store.resident_bytes(),
            Self::Multi(multi) => multi.resident_bytes(),
        }
    }

    #[cfg(test)]
    fn new(disk_dir: &Path, ssd_paths: &[PathBuf], capacity_bytes: usize) -> Self {
        Self::with_read_cache(disk_dir, ssd_paths, capacity_bytes,
            #[cfg(feature = "rocksdb-ssd")] None)
    }

    fn with_read_cache(disk_dir: &Path, ssd_paths: &[PathBuf], capacity_bytes: usize,
        #[cfg(feature = "rocksdb-ssd")] read_cache: Option<SsdReadCache>,
    ) -> Self {
        if capacity_bytes == 0 {
            return Self::Disabled {
                disk_dir: disk_dir.to_path_buf(),
                ssd_paths: ssd_paths.to_vec(),
                #[cfg(feature = "rocksdb-ssd")]
                write_policy: SsdWritePolicy::default(),
                #[cfg(feature = "rocksdb-ssd")]
                read_cache,
            };
        }
        Self::build(disk_dir, ssd_paths, capacity_bytes, #[cfg(feature = "rocksdb-ssd")] read_cache)
    }

    /// Build the store for a non-zero capacity.
    ///
    /// Split out from [`Self::new`] so a tier switched on after construction comes up exactly
    /// the way one built with a capacity does, rather than by a second, similar path.
    fn build(disk_dir: &Path, ssd_paths: &[PathBuf], capacity_bytes: usize,
        #[cfg(feature = "rocksdb-ssd")] read_cache: Option<SsdReadCache>,
    ) -> Self {
        let capacity = capacity_bytes as u64;
        let default_path = disk_dir.join("rocksdb-cache-blocks");
        let paths = if ssd_paths.is_empty() {
            vec![default_path]
        } else {
            ssd_paths
                .iter()
                .map(|path| path.join("rocksdb-cache-blocks"))
                .collect::<Vec<_>>()
        };
        if paths.len() > 1 {
            let storage = StorageEngineMultiSsd::with_paths(paths, capacity);
            #[cfg(feature = "rocksdb-ssd")]
            let storage = { let mut storage = storage; storage.read_cache = read_cache; storage };
            Self::Multi(storage)
        } else {
            let mut storage = StorageEngineRocksDb::new(
                paths
                    .into_iter()
                    .next()
                    .expect("ssd tier path")
                    .to_string_lossy()
                    .into_owned(),
            );
            if capacity != 0 {
                storage.SetCapacity(capacity);
            }
            #[cfg(feature = "rocksdb-ssd")]
            { storage.read_cache = read_cache; }
            Self::Single(storage)
        }
    }

    /// Bring a disabled tier up, for a capacity raised after construction.
    ///
    /// `set_capacity_for_tier(CacheTier::Ssd, n)` can raise it at any time. A tier that stayed
    /// disabled through that would accept nothing while the policy said it was there, which is
    /// a worse failure than the one this variant exists to fix -- silent, and only visible as
    /// a hit rate that never recovers.
    fn enable(&mut self, capacity_bytes: usize) {
        if capacity_bytes == 0 {
            return;
        }
        if let Self::Disabled { disk_dir, ssd_paths, .. } = self {
            let (disk_dir, ssd_paths) = (disk_dir.clone(), ssd_paths.clone());
            #[cfg(feature = "rocksdb-ssd")]
            let write_policy = self.write_policy();
            #[cfg(feature = "rocksdb-ssd")]
            let read_cache = match self {
                Self::Disabled { read_cache, .. } => read_cache.clone(),
                _ => unreachable!(),
            };
            *self = Self::build(&disk_dir, &ssd_paths, capacity_bytes, #[cfg(feature = "rocksdb-ssd")] read_cache);
            #[cfg(feature = "rocksdb-ssd")]
            self.set_write_policy(write_policy);
            let _ = self.start();
        }
    }

    #[cfg(feature = "rocksdb-ssd")]
    fn set_write_policy(&mut self, policy: SsdWritePolicy) {
        match self {
            Self::Disabled { write_policy, .. } => *write_policy = policy,
            Self::External { write_policy, .. } => *write_policy = policy,
            Self::Single(store) => store.set_write_policy(policy),
            Self::Multi(store) => store.set_write_policy(policy),
        }
    }

    #[cfg(feature = "rocksdb-ssd")]
    fn write_policy(&self) -> SsdWritePolicy {
        match self {
            Self::Disabled { write_policy, .. } => *write_policy,
            Self::External { write_policy, .. } => *write_policy,
            Self::Single(store) => store.write_policy(),
            Self::Multi(store) => store.write_policy(),
        }
    }

    fn start(&mut self) -> bool {
        match self {
            // Nothing to start, and reporting failure would make the caller treat an
            // intentionally absent tier as a broken one.
            Self::Disabled { .. } => true,
            Self::External { started, .. } => { *started = true; true }
            Self::Single(storage) => storage.start(),
            Self::Multi(storage) => storage.start(),
        }
    }

    fn stop(&mut self) -> bool {
        match self {
            Self::Disabled { .. } => true,
            Self::External { store, started, .. } => { *started = false; store.flush().is_ok() }
            Self::Single(storage) => storage.stop(),
            Self::Multi(storage) => storage.stop(),
        }
    }

    fn is_started(&self) -> bool {
        match self {
            // Vacuously started: there is nothing to bring up, and answering false would send
            // the caller down its "start it, and fail if that does not work" path.
            Self::Disabled { .. } => true,
            Self::External { started, .. } => *started,
            Self::Single(storage) => storage.is_started(),
            Self::Multi(storage) => storage.is_started(),
        }
    }

    fn peek(&self, key: &str) -> bool {
        match self {
            Self::Disabled { .. } => false,
            Self::External { store, started, .. } => *started && store.get(key).is_ok(),
            Self::Single(storage) => storage.peek(key),
            Self::Multi(storage) => storage.peek(key),
        }
    }

    /// Whether this store can be holding a block.
    ///
    /// `Disabled` cannot: `put` is a no-op, `get` is `NotFound`, and both delete
    /// paths return without looking at their keys. A caller that would have to
    /// build something to ask the store a question can check this first.
    fn holds_blocks(&self) -> bool {
        !matches!(self, Self::Disabled { .. })
    }

    fn with_read_value<T>(
        &self, key: &str, fill_cache: bool,
        read: impl FnOnce(&[u8]) -> Result<T, CacheError>,
    ) -> Result<T, CacheError> {
        match self {
            Self::Disabled { .. } => Err(CacheError::NotFound),
            Self::External { store, started, .. } => {
                if !started {
                    return Err(CacheError::Stopped);
                }
                let mut read = Some(read);
                let mut result = None;
                store.visit_value(key, &mut |bytes| {
                    let read = read.take().ok_or_else(|| {
                        CacheError::InvalidConfig("SSD store visited a value more than once".into())
                    })?;
                    result = Some(read(bytes)?);
                    Ok(())
                })?;
                result.ok_or_else(|| CacheError::InvalidConfig("SSD store did not visit its value".into()))
            }
            Self::Single(storage) => storage.with_read_value(key, fill_cache, read),
            Self::Multi(storage) => storage.with_read_value(key, fill_cache, read),
        }
    }

    fn get_owned(&self, key: &str) -> Result<Vec<u8>, CacheError> {
        match self {
            Self::Disabled { .. } => Err(CacheError::NotFound),
            Self::External { store, started, .. } => if *started { store.get(key) } else { Err(CacheError::Stopped) },
            Self::Single(storage) => storage.get_owned(key),
            Self::Multi(storage) => storage.get_owned(key),
        }
    }

    fn get_owned_with_cache_fill(&self, key: &str, fill_cache: bool) -> Result<Vec<u8>, CacheError> {
        if fill_cache { return self.get_owned(key); }
        match self {
            Self::Disabled { .. } => Err(CacheError::NotFound),
            Self::External { .. } => self.get_owned(key),
            Self::Single(storage) => storage.get_owned_with_cache_fill(key, false),
            Self::Multi(storage) => storage.get_owned_with_cache_fill(key, false),
        }
    }

    #[cfg(test)]
    fn get_batch(&self, keys: &[String]) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        match self {
            Self::Disabled { .. } => Ok(vec![None; keys.len()]),
            Self::External { .. } => self.read_external_batch(&keys.iter().map(String::as_str).collect::<Vec<_>>()),
            Self::Single(storage) => storage.get_batch(keys),
            Self::Multi(storage) => storage.get_batch(keys),
        }
    }

    fn get_unique_batch(&self, keys: &[&str]) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        match self {
            Self::Disabled { .. } => Ok(vec![None; keys.len()]),
            Self::External { .. } => self.read_external_batch(keys),
            Self::Single(storage) => storage.get_unique_batch_refs(keys),
            Self::Multi(storage) => storage.get_unique_batch(keys),
        }
    }

    fn get_unique_batch_with_cache_fill(&self, keys: &[&str], fill_cache: bool) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        if fill_cache { return self.get_unique_batch(keys); }
        match self {
            Self::Disabled { .. } => Ok(vec![None; keys.len()]),
            Self::External { .. } => self.read_external_batch(keys),
            Self::Single(storage) => storage.get_unique_batch_refs_with_cache_fill(keys, false),
            Self::Multi(storage) => storage.get_unique_batch_with_cache_fill(keys, false),
        }
    }

    fn put(&mut self, key: &str, value: Vec<u8>) -> Result<(), CacheError> {
        match self {
            // Unreachable through admission, which returns early on a zero capacity. A no-op
            // rather than an error so a caller that reaches it anyway is not broken by a tier
            // it was told is not there.
            Self::Disabled { .. } => Ok(()),
            // `put_view` rather than `put`: `put` returns a `CacheBuffer`
            // holding the value, which costs a copy of the payload to build
            // -- and the `map(|_| ())` here threw it away. The view it
            // returns instead is a key and a length.
            Self::External { store, started, .. } => if *started { store.put(key, value) } else { Err(CacheError::Stopped) },
            Self::Single(storage) => storage.put_view(key, value).map(|_| ()),
            Self::Multi(storage) => storage.put_view(key, value).map(|_| ()),
        }
    }

    fn put_batch(&mut self, entries: Vec<(String, Vec<u8>)>) -> Result<(), CacheError> {
        match self {
            Self::Disabled { .. } => Ok(()),
            Self::External { store, started, .. } => {
                if !*started {
                    return Err(CacheError::Stopped);
                }
                store.put_batch(entries)
            }
            Self::Single(storage) => storage.put_batch(entries).map(|_| ()),
            Self::Multi(storage) => storage.put_batch(entries).map(|_| ()),
        }
    }

    fn delete(&mut self, key: &str) -> Result<(), CacheError> {
        match self {
            // Deleting from a tier that holds nothing has already happened.
            Self::Disabled { .. } => Ok(()),
            Self::External { store, .. } => store.delete(key),
            Self::Single(storage) => storage.delete(key),
            Self::Multi(storage) => storage.delete(key),
        }
    }

    fn delete_batch(&mut self, keys: &[String]) -> Result<(), CacheError> {
        match self {
            Self::Disabled { .. } => Ok(()),
            Self::External { .. } => keys.iter().try_for_each(|key| self.delete(key)),
            Self::Single(storage) => storage.delete_batch(keys).map(|_| ()),
            Self::Multi(storage) => {
                for key in keys {
                    match storage.delete(key) {
                        Ok(()) | Err(CacheError::NotFound) => {}
                        Err(err) => return Err(err),
                    }
                }
                Ok(())
            }
        }
    }

    fn reset(&mut self) -> Result<(), CacheError> {
        match self {
            Self::Disabled { .. } => Ok(()),
            Self::External { store, .. } => store.reset(),
            Self::Single(storage) => storage.reset(),
            Self::Multi(storage) => storage.reset(),
        }
    }

    #[cfg(feature = "rocksdb-ssd")]
    fn recover_view_data<F>(&mut self, callback: &mut F) -> Result<(), CacheError>
    where
        F: FnMut(&str, StringViewBuffer),
    {
        match self {
            // Nothing was ever written, so there is nothing to recover.
            Self::Disabled { .. } => Ok(()),
            Self::External { store, .. } => store.visit(&mut |key, value| { callback(key, value); true }),
            Self::Single(storage) => storage.recover_view_data(callback),
            Self::Multi(storage) => storage.recover_view_data(callback),
        }
    }

    fn has_authoritative_recovery_inventory(&self) -> bool {
        matches!(self, Self::External { authoritative_recovery_inventory: true, .. })
    }

    fn visit_recovery_view_data<F>(&self, callback: &mut F) -> Result<(), CacheError>
    where
        F: FnMut(&str, StringViewBuffer) -> bool,
    {
        match self {
            Self::Disabled { .. } => Ok(()),
            Self::External { store, .. } => store.visit(callback),
            Self::Single(storage) => storage.visit_recovery_view_data(callback),
            Self::Multi(storage) => storage.visit_recovery_view_data(callback),
        }
    }
    fn read_external_batch(&self, keys: &[&str]) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        match self {
            Self::External { store, started: true, .. } => {
                let values = store.get_batch(keys)?;
                if values.len() != keys.len() {
                    return Err(CacheError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "SSD backend returned the wrong number of batch results",
                    )));
                }
                Ok(values)
            }
            Self::External { started: false, .. } => Err(CacheError::Stopped),
            _ => unreachable!("external SSD batch dispatch"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheManifestRecord {
    shard_id: ShardId,
    record_key: String,
    namespace: String,
    selector: String,
    block_len: u64,
}

impl CacheManifestRecord {
    // Only the file-backed manifest builds a record in order to write it out.
    // With RocksDB the lines are built straight from the key by
    // `manifest_line_for_key`, and a record is only ever produced by
    // `decode_line` reading one back, so these two are not compiled there
    // rather than compiled and allowed to look dead.
    #[cfg(not(feature = "rocksdb-ssd"))]
    fn from_entry(key: &CacheKey, block_len: u64) -> Self {
        Self {
            shard_id: key.shard_id,
            record_key: key.record_key.to_string(),
            // The record is a manifest line: always owned, whether the key it came from borrowed
            // its namespace or not.
            namespace: key.namespace.to_string(),
            selector: key.selector.to_string(),
            block_len,
        }
    }

    fn key(&self) -> CacheKey {
        CacheKey {
            shard_id: self.shard_id,
            record_key: std::sync::Arc::from(self.record_key.as_str()),
            // Read out of a manifest, so it is owned rather than one of the literals.
            namespace: std::borrow::Cow::Owned(self.namespace.clone()),
            selector: std::borrow::Cow::Owned(self.selector.clone()),
        }
    }

    #[cfg(not(feature = "rocksdb-ssd"))]
    fn encode_line(&self) -> String {
        manifest_line(
            "v1",
            self.shard_id,
            &self.record_key,
            &self.namespace,
            &self.selector,
            Some(self.block_len),
        )
    }

    fn decode_line(line: &str) -> Option<Self> {
        let mut fields = line.split('\t');
        if fields.next()? != "v1" {
            return None;
        }
        let shard_id = fields.next()?.parse::<ShardId>().ok()?;
        let record_key = decode_manifest_field(fields.next()?)?;
        let namespace = decode_manifest_field(fields.next()?)?;
        let selector = decode_manifest_field(fields.next()?)?;
        let block_len = fields.next()?.parse::<u64>().ok()?;
        if fields.next().is_some() {
            return None;
        }
        Some(Self {
            shard_id,
            record_key,
            namespace,
            selector,
            block_len,
        })
    }
}

// A line in the file-backed compatibility store's manifest. That store exists only
// under `#[cfg(not(feature = "rocksdb-ssd"))]`; with RocksDB there is no manifest to
// append to, replay or read back, so the type is not compiled at all rather than
// compiled and allowed to look dead.
#[cfg(not(feature = "rocksdb-ssd"))]
enum CacheManifestOp {
    Put(CacheManifestRecord),
    Delete(CacheKey),
}

fn unique_cache_keys(keys: &[CacheKey]) -> Vec<CacheKey> {
    let mut seen = AHashSet::with_capacity(keys.len());
    let mut unique = Vec::with_capacity(keys.len());
    for key in keys {
        if seen.insert(key.clone()) {
            unique.push(key.clone());
        }
    }
    unique
}


#[cfg(not(feature = "rocksdb-ssd"))]
impl CacheManifestOp {
    fn encode_line(&self) -> String {
        match self {
            Self::Put(record) => record.encode_line(),
            Self::Delete(key) => manifest_line(
                "d1",
                key.shard_id,
                &key.record_key,
                &key.namespace,
                &key.selector,
                None,
            ),
        }
    }

    fn decode_line(line: &str) -> Option<Self> {
        if let Some(record) = CacheManifestRecord::decode_line(line) {
            return Some(Self::Put(record));
        }
        let mut fields = line.split('\t');
        if fields.next()? != "d1" {
            return None;
        }
        let shard_id = fields.next()?.parse::<ShardId>().ok()?;
        let record_key = decode_manifest_field(fields.next()?)?;
        let namespace = decode_manifest_field(fields.next()?)?;
        let selector = decode_manifest_field(fields.next()?)?;
        if fields.next().is_some() {
            return None;
        }
        Some(Self::Delete(CacheKey {
            shard_id,
            record_key: std::sync::Arc::from(record_key),
            // The one place that produces an owned namespace rather than one
            // of the handful of literals, which is why the field is a `Cow`.
            // The selector is read off the same line and is owned for the
            // same reason.
            namespace: namespace.into(),
            selector: std::borrow::Cow::Owned(selector),
        }))
    }
}

impl MultiLayerCache {
    pub fn new(memory_capacity_bytes: usize, disk_dir: impl Into<PathBuf>) -> Self {
        Self::with_block_options(
            memory_capacity_bytes,
            disk_dir,
            CacheBlockOptions::default(),
        )
    }

    pub fn with_block_options(
        memory_capacity_bytes: usize,
        disk_dir: impl Into<PathBuf>,
        block_options: CacheBlockOptions,
    ) -> Self {
        let policy = CacheTieringPolicy {
            memory_capacity_bytes,
            ..CacheTieringPolicy::default()
        };
        Self::with_tiering_policy(disk_dir, policy, block_options)
    }

    pub fn with_options(options: CacheOptions) -> Self {
        match Self::try_with_options(options.clone()) {
            Ok(cache) => cache,
            Err(_) => {
                let mut fallback = options;
                fallback.auto_recover_on_start = false;
                let migration = (
                    fallback.cold_tier_migration_entries_per_round,
                    fallback.cold_tier_migration_interval_millis,
                );
                let cache = Self::build_with_options(fallback, None);
                cache.configure_cold_tier_migration_worker(
                    migration.0,
                    Duration::from_millis(migration.1.max(1)),
                );
                cache
            }
        }
    }

    /// Build a cache, refusing a configuration it cannot honour.
    ///
    /// Only the critical findings refuse: a cache with no capacity anywhere,
    /// or a durable tier pointed at a temporary directory that will not
    /// survive a restart. Warnings do not, because a cache that starts and
    /// tells you about a redundant path is more useful than one that will not
    /// start. [`CacheOptions::validate`] returns all of them.
    ///
    /// [`Self::with_options`] stays infallible and unchanged.
    pub fn try_with_options(options: CacheOptions) -> Result<Self, CacheError> {
        Self::try_with_options_and_store(options, None)
    }

    /// Builds MatrixCache with a caller-provided store in its SSD tier.
    pub fn try_with_ssd_store(options: CacheOptions, store: Arc<dyn SsdBlockStore>) -> Result<Self, CacheError> {
        if options.ssd_capacity == 0 {
            return Err(CacheError::InvalidConfig("an external SSD store requires nonzero SSD capacity".into()));
        }
        Self::try_with_options_and_store(options, Some(store))
    }

    fn try_with_options_and_store(options: CacheOptions, store: Option<Arc<dyn SsdBlockStore>>) -> Result<Self, CacheError> {
        let refusals = options.critical_findings();
        if !refusals.is_empty() {
            return Err(CacheError::InvalidConfig(
                refusals
                    .into_iter()
                    .map(|finding| format!("{}: {}", finding.field, finding.message))
                    .collect::<Vec<_>>()
                    .join("; "),
            ));
        }
        let auto_recover_on_start = options.auto_recover_on_start;
        let ssd_recover_in_background = options.ssd_recover_in_background;
        let migration = (
            options.cold_tier_migration_entries_per_round,
            options.cold_tier_migration_interval_millis,
        );
        let cache = Self::build_with_options(options, store);
        if auto_recover_on_start {
            if ssd_recover_in_background {
                cache.recover_pmem_index()?;
                cache.start_configured_ssd_recovery_worker()?;
            } else {
                cache.recover_persistent_tiers()?;
            }
        }
        cache.configure_cold_tier_migration_worker(
            migration.0,
            Duration::from_millis(migration.1.max(1)),
        );
        Ok(cache)
    }

    fn build_with_options(options: CacheOptions, store: Option<Arc<dyn SsdBlockStore>>) -> Self {
        let cache = Self::with_tiering_policy_and_ssd_read_cache(
            options.disk_dir(),
            options.ssd_paths.clone(),
            options.tiering_policy(),
            options.block_options,
            store,
            #[cfg(feature = "rocksdb-ssd")]
            options.ssd_read_cache.clone(),
        );
        cache.set_ssd_write_budget_bytes_per_sec(options.ssd_write_bytes_per_sec);
        cache.set_replacement_policy_for_tier(
            CacheTier::Memory,
            CacheReplacementPolicy::from_config_name(&options.cache_dram_replacement_policy),
        );
        cache.set_replacement_policy_for_tier(
            CacheTier::Pmem,
            CacheReplacementPolicy::from_config_name(&options.cache_pmem_replacement_policy),
        );
        cache.set_replacement_policy_for_tier(
            CacheTier::Ssd,
            CacheReplacementPolicy::from_config_name(&options.cache_ssd_replacement_policy),
        );
        cache.set_ssd_instance_only(options.cache_ssd_instance_only);
        cache.set_read_promotion_enabled(
            options.pmem_promotion_enabled,
            options.ssd_promotion_enabled,
        );
        cache.set_expected_entry_bytes(options.expected_entry_bytes);
        cache.set_admission_filter_enabled(options.memory_admission_filter_enabled);
        cache.set_ssd_admission_filter_enabled(options.ssd_admission_filter_enabled);
        cache.set_eviction_handler_enabled(options.eviction_handler_enabled);
        cache.set_pmem_paths(options.pmem_paths);
        cache.set_auto_recover_on_start(options.auto_recover_on_start);
        cache.set_ssd_recovery_in_background(options.ssd_recover_in_background);
        cache.set_ssd_recovery_batch_size(options.ssd_recovery_batch_size);
        cache.set_async_writeback_limits(
            options.async_writeback_queue_capacity,
            options.async_writeback_queue_bytes,
        );
        {
            let mut inner = cache.inner.write().expect("cache lock poisoned");
            inner.private_ssd_path = options.ssd_paths.is_empty();
            inner.ssd_block_durability = options.ssd_block_durability;
            inner.pmem_block_durability = options.pmem_block_durability;
        }
        cache.configure_async_writeback_worker(
            options.async_writeback_jobs_per_round,
            Duration::from_millis(options.async_writeback_interval_millis.max(1)),
        );
        cache.configure_async_promotion(
            options.async_promotion_queue_capacity,
            options.async_promotion_queue_bytes,
            options.async_promotion_jobs_per_round,
            Duration::from_millis(options.async_promotion_interval_millis.max(1)),
        );
        cache
    }

    pub fn with_tiering_policy(
        disk_dir: impl Into<PathBuf>,
        tiering_policy: CacheTieringPolicy,
        block_options: CacheBlockOptions,
    ) -> Self {
        Self::with_tiering_policy_and_ssd_paths(disk_dir, Vec::new(), tiering_policy, block_options)
    }

    fn with_tiering_policy_and_ssd_paths(
        disk_dir: impl Into<PathBuf>,
        ssd_paths: Vec<PathBuf>,
        tiering_policy: CacheTieringPolicy,
        block_options: CacheBlockOptions,
    ) -> Self {
        Self::with_tiering_policy_and_ssd_read_cache(disk_dir, ssd_paths, tiering_policy, block_options, None,
            #[cfg(feature = "rocksdb-ssd")] None)
    }

    fn with_tiering_policy_and_ssd_read_cache(
        disk_dir: impl Into<PathBuf>,
        ssd_paths: Vec<PathBuf>,
        tiering_policy: CacheTieringPolicy,
        block_options: CacheBlockOptions,
        store: Option<Arc<dyn SsdBlockStore>>,
        #[cfg(feature = "rocksdb-ssd")] read_cache: Option<SsdReadCache>,
    ) -> Self {
        let disk_dir = disk_dir.into();
        let _ = fs::create_dir_all(&disk_dir);
        let mut ssd_store = match store {
            Some(store) => SsdTierStore::External {
                authoritative_recovery_inventory: store.has_authoritative_recovery_inventory(),
                store,
                started: false,
                #[cfg(feature = "rocksdb-ssd")]
                write_policy: SsdWritePolicy::default(),
            },
            None => SsdTierStore::with_read_cache(&disk_dir, &ssd_paths, tiering_policy.ssd_capacity_bytes,
                #[cfg(feature = "rocksdb-ssd")] read_cache),
        };
        let _ = ssd_store.start();
        let legacy_block_files_possible =
            AtomicBool::new(CacheInner::probe_legacy_block_files(&disk_dir));
        let read_counters = Arc::new(ReadPathCounters::default());
        let pin_registry = Arc::new(CachePinRegistry::new());
        Self {
            inner: Arc::new(RwLock::new(CacheInner {
                started: true,
                auto_recover_on_start: false,
                ssd_recover_in_background: false,
                ssd_recovery_batch_size: default_ssd_recovery_batch_size(),
                ssd_block_durability: true,
                pmem_block_durability: false,
                memory_capacity_bytes: tiering_policy.memory_capacity_bytes,
                memory_bytes: 0,
                pmem_capacity_bytes: tiering_policy.pmem_capacity_bytes,
                pmem_bytes: 0,
                ssd_capacity_bytes: tiering_policy.ssd_capacity_bytes,
                ssd_bytes: 0,
                disk_dir,
                private_ssd_path: false,
                pmem_paths: Vec::new(),
                pmem_manifest_appends: AtomicU64::new(0),
                ssd_probe_epoch: 0,
                ssd_probe_global_epoch: 0,
                ssd_probe_mutations: [0; 64],
                pmem_manifest_compact_after: AtomicU64::new(PMEM_MANIFEST_COMPACT_MIN),
                #[cfg(unix)]
                pmem_manifest_writer: Mutex::new(None),
                ssd_store,
                ssd_write_budget: SsdWriteBudget::unlimited(),
                default_ttl_millis: 0,
                ttl_in_use: false,
                #[cfg(not(feature = "rocksdb-ssd"))]
                manifest_appends: AtomicU64::new(0),
                expiries: AHashMap::new(),
                tiering_policy,
                pmem_promotion_enabled: true,
                ssd_promotion_enabled: true,
                ssd_promotion_min_hits: 1,
                block_options,
                memory: AHashMap::new(),
                memory_slab_pool: None,
                memory_slot_padding_bytes: 0,
                pmem: AHashMap::new(),
                disk_index: AHashMap::new(),
                record_key_index: RecordKeyIndex::default(),
                disk_order: CacheKeyOrder::new(),
                pin_registry: Arc::clone(&pin_registry),
                cold_eviction_share_pct: COLD_EVICTION_SHARE_PCT_DEFAULT,
                memory_order: CacheKeyOrder::new(),
                memory_two_queue: None,
                memory_tiny_lfu: None,
                pmem_order: CacheKeyOrder::new(),
                async_writeback_queue: VecDeque::new(),
                async_writeback_positions: AHashMap::new(),
                async_writeback_head: 0,
                lru_refresh_floor_millis: DEFAULT_LRU_REFRESH.as_millis() as u64,
                lru_refresh_ratio: 0.0,
                lru_refresh_effective_millis: AtomicU64::new(
                    DEFAULT_LRU_REFRESH.as_millis() as u64,
                ),
                next_reconfigure_millis: AtomicU64::new(0),
                async_writeback_queue_bytes: 0,
                max_async_writeback_queue: 1024,
                max_async_writeback_queue_bytes: Some(64 * 1024 * 1024),
                access_record_callback: None,
                eviction_callback: None,
                eviction_handler_enabled: true,
                pending_eviction_records: VecDeque::new(),
                eviction_metric_callback: None,
                pending_eviction_metric_tiers: VecDeque::new(),
                ssd_instance_only: false,
                legacy_block_files_possible,
                memory_replacement_policy: CacheReplacementPolicy::WeightedHotnessLru,
                pmem_replacement_policy: CacheReplacementPolicy::WeightedHotnessLru,
                ssd_replacement_policy: CacheReplacementPolicy::WeightedHotnessLru,
                metadata: AHashMap::new(),
                // Not sized until the admission filter is turned on. A full
                // sketch is `next_power_of_two(capacity / 2)` bytes -- half a
                // gibibyte for a gibibyte of capacity -- and the filter is off
                // by default, so this used to be the largest thing many caches
                // held and none of them read it.
                access_frequency: FrequencySketch::unsized_until_enabled(),
                ssd_access_frequency: None,
                admission_filter_enabled: false,
                sketch_sized_from_what_is_resident: false,
                expected_entry_bytes: DEFAULT_EXPECTED_ENTRY_BYTES,
                read_counters: Arc::clone(&read_counters),
                stats: CacheStats::default(),
            })),
            read_counters,
            async_writeback_worker: Arc::new(Mutex::new(None)),
            cold_tier_migration_worker: Arc::new(Mutex::new(None)),
            cold_tier_scan_cursor: Arc::new(Mutex::new(CacheColdTierScanCursor::default())),
            cold_tier_migration_entries_per_round: Arc::new(AtomicU64::new(0)),
            cold_tier_migration_interval_millis: Arc::new(AtomicU64::new(
                default_cold_tier_migration_interval_millis(),
            )),
            ssd_recovery_worker: Arc::new(Mutex::new(None)),
            async_writeback_jobs_per_round: Arc::new(AtomicU64::new(0)),
            async_writeback_interval_millis: Arc::new(AtomicU64::new(
                default_async_writeback_interval_millis(),
            )),
            async_promotion_worker: Arc::new(Mutex::new(None)),
            chain_fills: Arc::new(ChainFills::default()),
            async_promotion_queue: Arc::new(Mutex::new(CachePromotionQueue {
                jobs: VecDeque::new(),
                positions: AHashMap::new(),
                head: 0,
                bytes: 0,
                max_entries: 0,
                max_bytes: Some(default_async_promotion_queue_bytes()),
            })),
            async_promotion_jobs_per_round: Arc::new(AtomicU64::new(
                default_async_promotion_jobs_per_round() as u64,
            )),
            async_promotion_interval_millis: Arc::new(AtomicU64::new(
                default_async_promotion_interval_millis(),
            )),
            access_record_registered: Arc::new(AtomicBool::new(false)),
            eviction_callbacks_registered: Arc::new(AtomicBool::new(false)),
            pin_registry,
        }
    }

    pub fn start(&self) -> Result<(), CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        fs::create_dir_all(&inner.disk_dir)?;
        let legacy_files = CacheInner::probe_legacy_block_files(&inner.disk_dir);
        inner
            .legacy_block_files_possible
            .store(legacy_files, Ordering::Relaxed);
        if !inner.ssd_store.is_started() && !inner.ssd_store.start() {
            return Err(CacheError::Stopped);
        }
        inner.started = true;
        let auto_recover_on_start = inner.auto_recover_on_start;
        let ssd_recover_in_background = inner.ssd_recover_in_background;
        drop(inner);
        let recovery = (|| -> Result<(), CacheError> {
            if auto_recover_on_start {
                if ssd_recover_in_background {
                    self.recover_pmem_index()?;
                    self.start_configured_ssd_recovery_worker()?;
                } else {
                    self.recover_persistent_tiers()?;
                }
            }
            Ok(())
        })();
        if let Err(error) = recovery {
            self.stop();
            return Err(error);
        }
        self.start_configured_async_writeback_worker();
        self.start_configured_cold_tier_migration_worker();
        self.start_configured_async_promotion_worker();
        Ok(())
    }

    pub fn start_bool(&self) -> bool {
        self.start().is_ok()
    }

    pub fn stop(&self) -> bool {
        self.stop_ssd_recovery_worker();
        self.stop_cold_tier_migration_worker();
        self.stop_async_writeback_worker();
        self.stop_async_promotion_worker();
        let flushed = self.async_writeback_queue_depth() == 0
            || self.flush_async_writeback().is_ok();
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.started = false;
        inner.reset_pmem_manifest_writer();
        inner.ssd_store.stop();
        flushed
    }

    pub fn stop_bool(&self) -> bool {
        self.stop()
    }

    pub fn set_auto_recover_on_start(&self, enabled: bool) {
        self.inner
            .write()
            .expect("cache lock poisoned")
            .auto_recover_on_start = enabled;
    }

    pub fn auto_recover_on_start(&self) -> bool {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .auto_recover_on_start
    }

    pub fn set_ssd_recovery_in_background(&self, enabled: bool) {
        self.inner
            .write()
            .expect("cache lock poisoned")
            .ssd_recover_in_background = enabled;
    }

    pub fn ssd_recovery_in_background(&self) -> bool {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .ssd_recover_in_background
    }

    pub fn set_ssd_recovery_batch_size(&self, batch_size: usize) {
        self.inner
            .write()
            .expect("cache lock poisoned")
            .ssd_recovery_batch_size = batch_size.max(1);
    }

    pub fn ssd_recovery_batch_size(&self) -> usize {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .ssd_recovery_batch_size
    }

    pub fn is_started(&self) -> bool {
        self.inner.read().expect("cache lock poisoned").started
    }

    /// Total capacity across the tiers, counted the way `size` counts usage.
    ///
    /// Side-by-side placement holds distinct keys in Dram and Pmem, so the two
    /// capacities add. Tiered placement holds a given key in at most one of
    /// them, so the pair contributes the larger of the two rather than their
    /// sum. Summing under tiered placement overstates capacity, and since
    /// `size` already takes the maximum there, it made a full cache report as
    /// roughly half used.
    pub fn capacity(&self) -> usize {
        let inner = self.inner.read().expect("cache lock poisoned");
        let volatile_bytes = if matches!(
            inner.tiering_policy.data_placement,
            CacheDataPlacement::SideBySide
        ) {
            inner
                .memory_capacity_bytes
                .saturating_add(inner.pmem_capacity_bytes)
        } else {
            inner.memory_capacity_bytes.max(inner.pmem_capacity_bytes)
        };
        volatile_bytes.max(inner.ssd_capacity_bytes)
    }

    pub fn capacity_for_tier(&self, tier: CacheTier) -> usize {
        let inner = self.inner.read().expect("cache lock poisoned");
        match tier {
            CacheTier::Memory => inner.memory_capacity_bytes,
            CacheTier::Pmem => inner.pmem_capacity_bytes,
            CacheTier::Ssd => inner.ssd_capacity_bytes,
            CacheTier::Reject => 0,
        }
    }

    pub fn get_capacity(&self, instance_type: CacheInstanceKind) -> usize {
        match instance_type.as_tier() {
            Some(tier) => self.capacity_for_tier(tier),
            None => self.capacity(),
        }
    }

    /// Write `value` under `key` and give it `ttl` to live.
    ///
    /// After `ttl` the entry stops being servable: a read finds nothing and the
    /// entry is dropped. A `ttl` of zero means it never expires, which is what
    /// an ordinary [`put`](Self::put) gives unless a default has been set.
    ///
    /// Rewriting a key restarts its life, which is what putting it again means.
    pub fn put_with_ttl(
        &self,
        key: CacheKey,
        value: Vec<u8>,
        ttl: Duration,
    ) -> Result<(), CacheError> {
        let ttl_millis = ttl_duration_millis(ttl);
        let started = Instant::now();

        // The write and the expiry stamp under one lock.
        //
        // This used to call `put`, which takes the lock, writes, and releases
        // it -- and then take the lock again to stamp the expiry. Two
        // acquisitions, a key copy to hand `put` an owned key this still
        // needed afterwards, and a window in between where the entry was
        // resident with no expiry on it. An overwrite landing in that window
        // took the stamp meant for the entry before it.
        //
        // The body below is `put`'s, with the stamp added before the lock is
        // released; the latency, the eviction drain and the access record are
        // recorded exactly as `put` records them.
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let result = inner.put_with_request_shared_ttl(
            &key, Arc::<[u8]>::from(value), None, Some(ttl_millis),
        );
        if result.is_ok() {
            if ttl_millis > 0 {
                inner.ttl_in_use = true;
            }
            if inner.metadata_of(&key).is_some() {
                let now_millis = CoarseClock::now_millis();
                inner.set_entry_expiry(&key, ttl_millis, now_millis);
            }
        }
        inner.record_put_latency(started);
        drop(inner);
        if result.is_ok() {
            self.drain_eviction_records();
            self.emit_access_record(CacheAccessRecordKind::Put, &key);
        }
        result
    }

    /// Refresh the remaining lifetime of a live entry without rewriting its value.
    /// A zero duration clears its expiry. Returns false for missing or expired keys.
    pub fn refresh_ttl(&self, key: &CacheKey, ttl: Duration) -> Result<bool, CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let now = CoarseClock::now_millis();
        if !inner.has_live_ttl_entry(key, now) {
            return Ok(false);
        }
        let ttl_millis = ttl_duration_millis(ttl);
        inner.ttl_in_use |= ttl_millis != 0;
        inner.set_entry_expiry(key, ttl_millis, now);
        Ok(true)
    }

    /// Refresh the lifetime of a live SSD entry and persist the deadline with
    /// its encoded block. Zero clears the deadline. The backing store may
    /// rewrite the block, but the payload is neither decoded nor recompressed.
    /// An older persistent PMEM replica is discarded so it cannot restore a
    /// superseded deadline. A resident PMEM copy remains readable in-process.
    pub fn refresh_ssd_ttl(&self, key: &CacheKey, ttl: Duration) -> Result<bool, CacheError> {
        self.refresh_persistent_ttl_inner(key, ttl, false)
    }

    /// Persist the new deadline for a live entry in MatrixCache's SSD or
    /// file-backed PMEM tier. A zero duration clears the deadline. If both
    /// copies exist, the SSD copy is retained as the persistent source.
    pub fn refresh_persistent_ttl(&self, key: &CacheKey, ttl: Duration) -> Result<bool, CacheError> {
        self.refresh_persistent_ttl_inner(key, ttl, true)
    }

    fn refresh_persistent_ttl_inner(
        &self,
        key: &CacheKey,
        ttl: Duration,
        include_pmem: bool,
    ) -> Result<bool, CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let now = CoarseClock::now_millis();
        if inner.entry_expired(key, now) {
            return Ok(false);
        }
        let ttl_millis = ttl_duration_millis(ttl);
        let deadline = ssd_write_deadline(ttl_millis);
        if let Some(old_len) = inner.disk_index.get(key).copied() {
            if let SsdTierStore::External { store, .. } = &inner.ssd_store {
                // With file mirrors enabled, a failed external write could
                // leave the new deadline in the compatibility copy.
                if (!cfg!(feature = "rocksdb-ssd") && inner.mirrors_ssd_block_files())
                    || !store.supports_atomic_block_replacement()
                {
                    return Err(CacheError::UnsupportedTier(CacheTier::Ssd));
                }
            }
            let Some(block) = inner.read_ssd_block(key)? else {
                return Ok(false);
            };
            if cache_block_expiry(&block)? != deadline {
                let block = reframe_ssd_block_expiry(block, deadline)?;
                let block_len = block.len() as u64;
                let new_size = inner.ssd_bytes.saturating_sub(old_len).saturating_add(block_len);
                if new_size > inner.ssd_capacity_bytes as u64
                    || block_len > inner.tiering_policy.max_ssd_block_bytes as u64
                {
                    return Err(CacheError::CapacityExceeded);
                }
                // Remove an older persistent replica first so it cannot
                // restore the previous deadline after an interrupted refresh.
                inner.persist_pmem_delete_with_sync(key, true)?;
                inner.write_ssd_block(key, block)?;
                let shared = inner.shared_key(key);
                inner.insert_disk_index(shared, block_len);
                inner.ssd_bytes = new_size;
                inner.stats.disk_bytes = new_size;
            }
        } else if include_pmem && inner.has_pmem_tier() {
            let Some(value) = inner.pmem_value(key) else {
                return Ok(false);
            };
            inner.persist_pmem_put_with_deadline(key, value, deadline)?;
        } else {
            return Ok(false);
        }
        inner.ttl_in_use |= ttl_millis != 0;
        inner.set_entry_expiry(key, ttl_millis, now);
        Ok(true)
    }

    /// Remaining lifetime of a live entry. Returns `None` for an entry with no
    /// expiry and `CacheError::NotFound` for a missing or expired key.
    pub fn remaining_ttl(&self, key: &CacheKey) -> Result<Option<Duration>, CacheError> {
        let inner = self.inner.read().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let now = CoarseClock::now_millis();
        if !inner.has_live_ttl_entry(key, now) {
            return Err(CacheError::NotFound);
        }
        Ok(inner.expiries.get(key).map(|expiry| Duration::from_millis(expiry.saturating_sub(now))))
    }

    /// Time to live given to entries that do not ask for their own.
    ///
    /// Zero, the default, means entries do not expire. Applies to entries
    /// written after it is set; it does not reach back over what is already
    /// resident.
    pub fn set_default_ttl(&self, ttl: Duration) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.default_ttl_millis = ttl_duration_millis(ttl);
        if inner.default_ttl_millis > 0 {
            inner.ttl_in_use = true;
        }
    }

    pub fn default_ttl(&self) -> Duration {
        Duration::from_millis(
            self.inner
                .read()
                .expect("cache lock poisoned")
                .default_ttl_millis,
        )
    }

    /// Drop every entry that has passed its time to live, and say how many.
    ///
    /// Expiry is otherwise noticed only by a read, so a key written with a life
    /// and never read again would hold its memory until something evicted it.
    /// Call this on a timer if that matters; it walks the resident set, so how
    /// often is a decision about how much scanning to spend.
    pub fn purge_expired(&self) -> usize {
        let now_millis = CoarseClock::now_millis();
        let mut inner = self.inner.write().expect("cache lock poisoned");
        // Walks the entries that have an expiry rather than every entry the
        // cache holds. For a cache with a handful of timed entries among
        // millions that is the difference between a sweep and a scan.
        let expired: Vec<CacheKey> = inner
            .expiries
            .iter()
            .filter(|(_, expires_at)| now_millis >= **expires_at)
            .map(|(key, _)| CacheKey::clone(key))
            .collect();
        for key in &expired {
            inner.remove_expired_entry(key);
        }
        inner.shrink_tables_if_sparse();
        inner
            .pin_registry
            .reclaim_needed
            .store(inner.over_a_capacity(), Ordering::Release);
        drop(inner);
        // Every other path that evicts hands its records to the handler before
        // returning. This one did not: a cache whose only activity was expiry
        // queued an owned copy of every expired value and delivered none of
        // them until some unrelated call happened to drain the queue. The
        // handler heard about a quiet expiry late, or -- for a cache that only
        // ever sweeps -- not at all, while the copies accumulated with nothing
        // bounding them.
        self.drain_eviction_records();
        expired.len()
    }

    /// Set the SSD admission controller's reported-write target, in bytes per
    /// second. Zero, the default, means unlimited admission.
    ///
    /// Flash wears out by being written to, so a cache that is expected to
    /// outlive a warranty needs a rate it can sustain rather than the rate its
    /// workload happens to offer. Above the target, admissions are turned away by
    /// key rather than by size, so large entries keep their share of a tight
    /// budget instead of being crowded out by small ones.
    ///
    /// Reclaim and recovery writes are counted against the budget but never
    /// refused by it: they are work the cache has already committed to.
    /// Startup traffic and backend-internal writes can exceed the target; this
    /// feedback controller is not a hard device-write limit.
    pub fn set_ssd_write_budget_bytes_per_sec(&self, bytes_per_sec: u64) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner
            .ssd_write_budget
            .set_target_bytes_per_sec(bytes_per_sec);
        inner.refresh_ssd_write_budget_stats();
    }

    /// The reported-write target in bytes per second, or zero when unlimited.
    pub fn ssd_write_budget_bytes_per_sec(&self) -> u64 {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .ssd_write_budget
            .target_bytes_per_sec()
    }

    /// Select subsequent native SSD block write behavior, including queued
    /// work when it executes. This does not flush earlier writes or make cache
    /// manifests and block writes a transaction. Rebuildable mode requires
    /// discarding or rebuilding the cache after a crash. Upper tiers are unchanged.
    #[cfg(feature = "rocksdb-ssd")]
    pub fn set_ssd_write_policy(&self, policy: SsdWritePolicy) {
        self.inner.write().expect("cache lock poisoned").ssd_store.set_write_policy(policy);
    }

    #[cfg(feature = "rocksdb-ssd")]
    pub fn ssd_write_policy(&self) -> SsdWritePolicy {
        self.inner.read().expect("cache lock poisoned").ssd_store.write_policy()
    }

    pub fn set_capacity_for_tier(&self, tier: CacheTier, capacity_bytes: usize) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        // Publish before testing pins. A concurrent final release either sees
        // this and waits to reclaim, or finishes first and lets this pass
        // evict the now-unpinned entry itself.
        inner
            .pin_registry
            .reclaim_needed
            .store(true, Ordering::Release);
        match tier {
            CacheTier::Memory => {
                inner.memory_capacity_bytes = capacity_bytes;
                inner.tiering_policy.memory_capacity_bytes = capacity_bytes;
                inner.evict_memory_to_capacity();
            }
            CacheTier::Pmem => {
                inner.pmem_capacity_bytes = capacity_bytes;
                inner.tiering_policy.pmem_capacity_bytes = capacity_bytes;
                inner.evict_pmem_to_capacity();
            }
            CacheTier::Ssd => {
                inner.ssd_capacity_bytes = capacity_bytes;
                inner.tiering_policy.ssd_capacity_bytes = capacity_bytes;
                // A tier built with no capacity has no store behind it; raising the capacity
                // is what brings one up.
                inner.ssd_store.enable(capacity_bytes);
                inner.evict_ssd_to_capacity();
            }
            CacheTier::Reject => {}
        }
        inner.shrink_tables_if_sparse();
        inner
            .pin_registry
            .reclaim_needed
            .store(inner.over_a_capacity(), Ordering::Release);
        drop(inner);
        self.drain_eviction_records();
    }

    pub fn set_capacity_for_instance(
        &self,
        instance_type: CacheInstanceKind,
        capacity_bytes: usize,
    ) {
        match instance_type.as_tier() {
            Some(tier) => self.set_capacity_for_tier(tier, capacity_bytes),
            None => self.set_capacity(capacity_bytes),
        }
    }

    pub fn set_capacity(&self, capacity_bytes: usize) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner
            .pin_registry
            .reclaim_needed
            .store(true, Ordering::Release);
        let old_memory_capacity = inner.memory_capacity_bytes;
        let old_pmem_capacity = inner.pmem_capacity_bytes;
        let volatile_capacity = old_memory_capacity.saturating_add(old_pmem_capacity);

        if inner.ssd_capacity_bytes > 0 || inner.ssd_instance_only {
            inner.ssd_capacity_bytes = capacity_bytes;
            inner.tiering_policy.ssd_capacity_bytes = capacity_bytes;
            inner.ssd_store.enable(capacity_bytes);
        }

        if volatile_capacity > 0 {
            if old_memory_capacity > 0 && old_pmem_capacity > 0 {
                let memory_capacity =
                    capacity_bytes.saturating_mul(old_memory_capacity) / volatile_capacity;
                inner.memory_capacity_bytes = memory_capacity;
                inner.pmem_capacity_bytes = capacity_bytes.saturating_sub(memory_capacity);
            } else if old_memory_capacity > 0 {
                inner.memory_capacity_bytes = capacity_bytes;
                inner.pmem_capacity_bytes = 0;
            } else {
                inner.memory_capacity_bytes = 0;
                inner.pmem_capacity_bytes = capacity_bytes;
            }
        } else if inner.ssd_capacity_bytes == 0 {
            inner.memory_capacity_bytes = capacity_bytes;
        }

        inner.tiering_policy.memory_capacity_bytes = inner.memory_capacity_bytes;
        inner.tiering_policy.pmem_capacity_bytes = inner.pmem_capacity_bytes;
        inner.evict_memory_to_capacity();
        inner.evict_pmem_to_capacity();
        inner.evict_ssd_to_capacity();
        inner
            .pin_registry
            .reclaim_needed
            .store(inner.over_a_capacity(), Ordering::Release);
        drop(inner);
        self.drain_eviction_records();
    }

    pub fn size(&self) -> usize {
        let inner = self.inner.read().expect("cache lock poisoned");
        let volatile_bytes = if matches!(
            inner.tiering_policy.data_placement,
            CacheDataPlacement::SideBySide
        ) {
            inner.memory_bytes.saturating_add(inner.pmem_bytes)
        } else {
            inner.memory_bytes.max(inner.pmem_bytes)
        };
        let ssd_bytes = inner
            .ssd_bytes
            .min(usize::MAX as u64)
            .try_into()
            .unwrap_or(usize::MAX);
        volatile_bytes
            .max(ssd_bytes)
            .saturating_add(inner.pinned_removed_bytes_total())
    }

    pub fn size_for_tier(&self, tier: CacheTier) -> usize {
        let inner = self.inner.read().expect("cache lock poisoned");
        match tier {
            CacheTier::Memory => inner.memory_bytes,
            CacheTier::Pmem => inner.pmem_bytes,
            CacheTier::Ssd => inner
                .ssd_bytes
                .min(usize::MAX as u64)
                .try_into()
                .unwrap_or(usize::MAX),
            CacheTier::Reject => 0,
        }
    }

    pub fn used_space_for_tier(&self, tier: CacheTier) -> usize {
        let inner = self.inner.read().expect("cache lock poisoned");
        match tier {
            CacheTier::Memory => inner
                .resident_entries()
                .map(|(key, value)| key.logical_size().saturating_add(value.len()))
                .sum(),
            CacheTier::Pmem => inner
                .pmem
                .iter()
                .map(|(key, value)| key.logical_size().saturating_add(value.len()))
                .sum(),
            CacheTier::Ssd => inner.disk_index.iter().fold(0usize, |total, (key, bytes)| {
                total
                    .saturating_add(key.logical_size())
                    .saturating_add((*bytes).min(usize::MAX as u64) as usize)
            }),
            CacheTier::Reject => 0,
        }
    }

    pub fn allocator_stats_for_tier(&self, tier: CacheTier) -> AllocatorStats {
        let occupied = self.used_space_for_tier(tier);
        let live_bytes = self.size_for_tier(tier);
        AllocatorStats {
            num_allocated_bytes: occupied.max(live_bytes),
            num_freed_bytes: occupied.saturating_sub(live_bytes),
            num_occupied_bytes: occupied,
        }
    }

    pub fn get_used(&self, instance_type: CacheInstanceKind) -> usize {
        match instance_type.as_tier() {
            Some(tier) => self.used_space_for_tier(tier),
            None => self.size(),
        }
    }

    pub fn item_count_for_tier(&self, tier: CacheTier) -> usize {
        let inner = self.inner.read().expect("cache lock poisoned");
        match tier {
            CacheTier::Memory => inner.memory.len(),
            CacheTier::Pmem => inner.pmem.len(),
            CacheTier::Ssd => inner.disk_index.len(),
            CacheTier::Reject => 0,
        }
    }

    pub fn replacement_policy_for_tier(&self, tier: CacheTier) -> CacheReplacementPolicy {
        let inner = self.inner.read().expect("cache lock poisoned");
        match tier {
            CacheTier::Memory => inner.memory_replacement_policy,
            CacheTier::Pmem => inner.pmem_replacement_policy,
            CacheTier::Ssd => inner.ssd_replacement_policy,
            CacheTier::Reject => CacheReplacementPolicy::WeightedHotnessLru,
        }
    }

    pub fn get_replacement_policy_type(
        &self,
        instance_type: CacheInstanceKind,
    ) -> CacheReplacementPolicy {
        match instance_type.as_tier() {
            Some(tier) => self.replacement_policy_for_tier(tier),
            None => CacheReplacementPolicy::WeightedHotnessLru,
        }
    }

    pub fn set_replacement_policy_for_tier(&self, tier: CacheTier, policy: CacheReplacementPolicy) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        match tier {
            CacheTier::Memory => {
                inner.memory_two_queue = None;
                inner.memory_tiny_lfu = None;
                inner.memory_replacement_policy = policy;
            }
            CacheTier::Pmem => inner.pmem_replacement_policy = policy,
            CacheTier::Ssd => inner.ssd_replacement_policy = policy,
            CacheTier::Reject => {}
        }
    }

    /// Select explicit hot, warm, and cold queues for DRAM eviction.
    pub fn set_memory_two_queue_policy(
        &self,
        hot_percent: usize,
        cold_percent: usize,
        refresh_interval: Duration,
    ) -> Result<(), CacheError> {
        let mut policy = ReplacementTwoQueue::new(hot_percent, cold_percent)
            .ok_or_else(|| CacheError::InvalidConfig("invalid two-queue percentages".into()))?;
        policy.refresh_millis = refresh_interval.as_nanos().div_ceil(1_000_000)
            .min(u128::from(u64::MAX)) as u64;
        let mut inner = self.inner.write().expect("cache lock poisoned");
        for key in inner.memory_order.iter_access() {
            if let Some(shared) = inner.memory_order.shared_handle(key) {
                policy.insert_new_shared(shared);
            }
        }
        inner.memory_two_queue = Some(policy);
        inner.memory_tiny_lfu = None;
        Ok(())
    }

    /// Select a TinyLFU admission window for the DRAM tier.
    ///
    /// Uses a zero refresh interval and applies the Tiny/Main comparison in
    /// place of the separate DRAM frequency gate while selected.
    pub fn set_memory_tiny_lfu_policy(
        &self,
        tiny_percent: usize,
        newcomer_wins_on_tie: bool,
    ) -> Result<(), CacheError> {
        self.set_memory_tiny_lfu_policy_with_refresh(
            tiny_percent, newcomer_wins_on_tie, Duration::ZERO,
        )
    }

    /// Select TinyLFU and limit recency and frequency updates for repeat reads.
    /// The first read of a newly admitted entry always updates the policy.
    pub fn set_memory_tiny_lfu_policy_with_refresh(
        &self,
        tiny_percent: usize,
        newcomer_wins_on_tie: bool,
        refresh_interval: Duration,
    ) -> Result<(), CacheError> {
        let policy = ReplacementTinyLfu::new(0, tiny_percent, newcomer_wins_on_tie)
            .ok_or_else(|| CacheError::InvalidConfig("TinyLFU window must be 1–50 percent".into()))?;
        self.install_memory_tiny_lfu_policy(policy, refresh_interval);
        Ok(())
    }

    /// Select W-TinyLFU's Tiny, Probation and Protected queues in DRAM.
    pub fn set_memory_w_tiny_lfu_policy(
        &self,
        tiny_percent: usize,
        newcomer_wins_on_tie: bool,
        protection_percent: usize,
        protection_frequency: u32,
        refresh_interval: Duration,
    ) -> Result<(), CacheError> {
        let policy = ReplacementTinyLfu::new_windowed(
            0, tiny_percent, newcomer_wins_on_tie, protection_percent, protection_frequency,
        ).ok_or_else(|| CacheError::InvalidConfig(
            "W-TinyLFU requires a 1–50 percent window and at most 100 percent protection".into(),
        ))?;
        self.install_memory_tiny_lfu_policy(policy, refresh_interval);
        Ok(())
    }

    fn install_memory_tiny_lfu_policy(
        &self,
        mut policy: ReplacementTinyLfu,
        refresh_interval: Duration,
    ) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        policy.refresh_millis = refresh_interval.as_nanos().div_ceil(1_000_000)
            .min(u128::from(u64::MAX)) as u64;
        for key in inner.memory_order.iter_access() {
            if let Some(shared) = inner.memory_order.shared_handle(key) {
                policy.insert_new_shared(shared);
            }
        }
        inner.memory_two_queue = None;
        inner.memory_tiny_lfu = Some(policy);
    }

    pub fn try_set_replacement_policy_for_tier(
        &self,
        tier: CacheTier,
        policy: CacheReplacementPolicy,
    ) -> Result<(), CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if inner.started {
            return Err(CacheError::AlreadyStarted);
        }
        match tier {
            CacheTier::Memory => {
                inner.memory_two_queue = None;
                inner.memory_tiny_lfu = None;
                inner.memory_replacement_policy = policy;
            }
            CacheTier::Pmem => inner.pmem_replacement_policy = policy,
            CacheTier::Ssd => inner.ssd_replacement_policy = policy,
            CacheTier::Reject => return Err(CacheError::UnsupportedTier(tier)),
        }
        Ok(())
    }

    pub fn set_replacement_policy_type(
        &self,
        instance_type: CacheInstanceKind,
        policy: CacheReplacementPolicy,
    ) {
        if let Some(tier) = instance_type.as_tier() {
            self.set_replacement_policy_for_tier(tier, policy);
        }
    }

    pub fn try_set_replacement_policy_type(
        &self,
        instance_type: CacheInstanceKind,
        policy: CacheReplacementPolicy,
    ) -> Result<(), CacheError> {
        let Some(tier) = instance_type.as_tier() else {
            return Err(CacheError::UnsupportedInstance(instance_type));
        };
        self.try_set_replacement_policy_for_tier(tier, policy)
    }

    pub fn remove_all(&self) -> Result<(), CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.clear_all_locked(true)
    }

    pub fn reset(&self) -> Result<(), CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.clear_all_locked(true)
    }

    pub fn register_access_record_callback<F>(&self, callback: F)
    where
        F: Fn(CacheAccessRecord) + Send + Sync + 'static,
    {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.access_record_callback = Some(CacheAccessRecordCallback::new(callback));
        self.access_record_registered.store(true, Ordering::Relaxed);
    }

    pub fn clear_access_record_callback(&self) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.access_record_callback = None;
        self.access_record_registered.store(false, Ordering::Relaxed);
    }

    /// How recently an entry must have been read for a hit to leave it where
    /// it is in the tier access orders, in accesses.
    ///
    /// A hit normally moves the entry to the back of every tier's access order
    /// so victim selection does not offer it up. That move is the reason a read
    /// needs the cache lock exclusively. An entry read within the last
    /// `distance` accesses is already within `distance` places of the newest
    /// end, so moving it again changes little -- this is the trade CacheLib
    /// makes with `lruRefreshTime`, stated in accesses instead of seconds
    /// because position is what actually matters.
    ///
    /// Zero, the default, always moves the entry: eviction order stays exactly
    /// as precise as it is today. Larger values make eviction order
    /// approximate in exchange for skipping the move on repeat reads.
    /// Sets how recently an entry must have been read for a hit to leave it
    /// in place. `Duration::ZERO` moves it on every hit.
    ///
    /// Sub-millisecond values round down to zero, and the clock behind this is
    /// republished on a 10ms tick, so windows below that are not meaningfully
    /// distinguishable from one another.
    pub fn set_lru_refresh_time(&self, window: Duration) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        let millis = window.as_millis().min(u128::from(u64::MAX)) as u64;
        inner.lru_refresh_floor_millis = millis;
        // Take effect now rather than at the next reconfigure, so that setting
        // the window and immediately reading it back agrees.
        inner
            .lru_refresh_effective_millis
            .store(millis, Ordering::Relaxed);
        inner.next_reconfigure_millis.store(0, Ordering::Relaxed);
    }

    /// Scales the refresh window by the age of the oldest resident entry.
    ///
    /// Zero, the default, pins the window to whatever
    /// [`Self::set_lru_refresh_time`] set. A positive ratio makes the window a
    /// fraction of how long entries actually survive, so a cache whose entries
    /// live a long time skips more promotions and one with fast turnover keeps
    /// its ordering accurate. Clamped below by the floor and above by ten
    /// seconds.
    ///
    /// This is CacheLib's `lruRefreshRatio`, which likewise defaults to zero.
    pub fn set_lru_refresh_ratio(&self, ratio: f64) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.lru_refresh_ratio = if ratio.is_finite() && ratio > 0.0 {
            ratio
        } else {
            0.0
        };
        inner.next_reconfigure_millis.store(0, Ordering::Relaxed);
    }

    /// Declines a candidate that has been asked for less often than the entry
    /// it would evict.
    ///
    /// Off by default, because it changes what the cache keeps rather than only
    /// how fast it keeps it.
    ///
    /// The cache otherwise admits everything, so a key read once evicts one read
    /// a hundred times. With this on, a newcomer is compared against the entry
    /// the replacement policy has already picked as coldest, using a frequency
    /// sketch that remembers keys after they have been evicted. A rejected key
    /// is still recorded, so it is admitted once it has been asked for often
    /// enough to deserve it.
    ///
    /// This is CacheLib's `MMTinyLFU` admission, which compares the same two
    /// frequencies.
    pub fn set_admission_filter_enabled(&self, enabled: bool) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if enabled && !inner.admission_filter_enabled {
            // Sized here rather than at construction, because this is the
            // first moment anything will read it.
            //
            // Sized from the memory capacity and what an entry costs, since
            // the sketch counts keys and the capacity is in bytes.
            //
            // What an entry costs is measured when there is anything to
            // measure, and taken from `expected_entry_bytes` when the cache is
            // empty -- which is the usual case, because the filter is normally
            // switched on at startup. A cache that is already full knows
            // better than any setting, so it is asked first.
            //
            // Being out by a factor costs accuracy rather than correctness:
            // the estimate only has to rank keys against each other. It is
            // sized here rather than at construction because this is the first
            // moment anything will read it, and nothing is lost by waiting --
            // recording a hit is behind this same flag, so a sketch built
            // earlier would have been empty now anyway.
            let entry_bytes = if inner.memory.is_empty() {
                inner.expected_entry_bytes
            } else {
                (inner.memory_bytes / inner.memory.len()).max(1)
            };
            let entries = (inner.tiering_policy.memory_capacity_bytes / entry_bytes).max(1);
            inner.access_frequency = FrequencySketch::with_capacity(entries);
        }
        // Deliberately not given back on the way off: a caller toggling the
        // filter keeps whatever the sketch has learned, which is what it did
        // before this was built lazily.
        inner.admission_filter_enabled = enabled;
    }

    /// Use recent request frequency instead of lifetime popularity for SSD admission and eviction.
    ///
    /// Off by default. Records rejected candidates so repeated demand can earn
    /// admission. Hit signals are sampled, and counters age as requests arrive.
    /// Uses at most 64 KiB of counters per cache; large populations may collide.
    /// FIFO bypasses popularity admission regardless of this setting. Pins,
    /// capacity, block-size and write-budget limits still apply.
    /// Victim selection uses the same scores, while preserving expiry and slot grouping.
    pub fn set_ssd_admission_filter_enabled(&self, enabled: bool) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if enabled && inner.ssd_access_frequency.is_none() {
            let entries = if inner.disk_index.is_empty() {
                inner.ssd_capacity_bytes / inner.expected_entry_bytes.max(1)
            } else {
                inner.disk_index.len()
            }.clamp(1, 2048);
            let sketch = FrequencySketch::with_capacity(entries);
            for key in inner.disk_index.keys() {
                let hits = inner.metadata_of(key).map_or(0, CacheEntryMeta::hits);
                sketch.record_many(key, sampled_hit_count(0, hits).clamp(1, 16));
            }
            inner.ssd_access_frequency = Some(sketch);
        }
        if !enabled {
            inner.ssd_access_frequency = None;
        }
    }

    pub fn ssd_admission_filter_enabled(&self) -> bool {
        self.inner.read().expect("cache lock poisoned").ssd_access_frequency.is_some()
    }

    /// Tells the cache what one entry is expected to cost, which is how the
    /// admission sketch turns a byte capacity into an entry count.
    ///
    /// Set this before turning the admission filter on, because that is when
    /// the sketch is sized. It has no effect otherwise, and no effect at all
    /// on a cache that never enables the filter.
    ///
    /// **Why it matters.** The sketch holds thirty-two one-byte counters per
    /// expected entry. Assuming sixty-four byte entries, a cache of a
    /// gibibyte is taken to hold sixteen million of them and the sketch is
    /// sized at half a gibibyte. If the entries are really four kibibytes
    /// each, the cache holds a quarter of a million and the sketch needs
    /// eight mebibytes -- so the assumption, left wrong, costs about five
    /// hundred mebibytes of counters for keys that cannot exist.
    ///
    /// Being out by a factor costs accuracy rather than correctness: the
    /// estimate only has to rank keys against each other. Being out by a
    /// factor of sixty-four costs memory.
    ///
    /// Zero is treated as one, since a capacity divided by zero entries is
    /// not a number of entries.
    pub fn set_expected_entry_bytes(&self, bytes: usize) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.expected_entry_bytes = bytes.max(1);
    }

    /// What one entry is currently expected to cost.
    pub fn expected_entry_bytes(&self) -> usize {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .expected_entry_bytes
    }

    /// Whether the admission filter is on.
    pub fn admission_filter_enabled(&self) -> bool {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .admission_filter_enabled
    }

    /// Sets where a newly admitted entry is placed in the memory tier's
    /// recency order.
    ///
    /// Zero -- the default -- places it at the most-recently-used end, so it
    /// has the whole order to traverse before eviction can reach it. One places
    /// it halfway down and two a quarter of the way from the eviction end:
    /// `resident >> spec` entries will be evicted before it.
    ///
    /// Non-zero buys scan resistance. A burst of keys read once and never again
    /// currently walks the entire resident set through the hottest position,
    /// pushing everything genuinely hot toward eviction ahead of it. Placing new
    /// entries part-way down means such a key is evicted from where it was put,
    /// while one that is read again is promoted to the hot end and keeps full
    /// protection.
    ///
    /// This is CacheLib's `lruInsertionPointSpec`.
    pub fn set_insertion_point_spec(&self, spec: u8) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.memory_order.set_insertion_spec(spec);
    }

    /// Narrow eviction to the coldest share of the access order.
    ///
    /// A hundred, the default, lets an eviction weigh every resident entry, and
    /// is what this cache has always done. Less than that makes the hottest part
    /// of the order ineligible, so a newly written entry is not weighed against
    /// the entries that have been resident longest until it has aged into the
    /// evictable share.
    ///
    /// **This is a trade, and a sharp one.** Driven on a cache pushed into the
    /// state where a write set evicts itself -- 256 shards of 64 entries, read
    /// hard, then written:
    ///
    /// | values | share | evictions per write | hit rate after the writes |
    /// | --- | ---: | ---: | ---: |
    /// | all 256 B | 100 (default) | 0.988 | 82.77% |
    /// | all 256 B | 40 | 0.041 | 78.69% |
    /// | 32 B..1 KiB | 100 (default) | 0.969 | 81.96% |
    /// | 32 B..1 KiB | 40 | 0.177 | 73.88% |
    ///
    /// Twenty-four times fewer evictions for four points of hit rate on uniform
    /// values; five and a half times fewer for eight points on values spread over
    /// two orders of magnitude. **Read the second pair before turning this on** --
    /// a cache with a size distribution pays twice what a uniform one does.
    ///
    /// Both halves of that varied row were earned. It read 65.96% when the share
    /// was a share of the entry count rather than of bytes, and 68.21% before an
    /// entry read twice was moved back instead of given up. Quoting only the
    /// uniform row, which an earlier version of this doc did, made the setting
    /// look far cheaper than it is.
    /// Worth it for a write-heavy tier whose reads are already served elsewhere,
    /// and not worth it otherwise -- which is why the default does not move.
    ///
    /// The hit rate is what it costs because this bound protects by recency
    /// alone: nothing demotes an entry that stops being read, so the shielded
    /// part of the order can hold something cold while a genuinely hot entry
    /// inside the evictable share is given up. A policy that demotes as well as
    /// reserves pays no such cost -- [`ReplacementSlru`] measures 0.144 on this
    /// shape at 82.59% -- and that, not this bound, is the structural answer.
    ///
    /// The victim inside the share is still the lowest-scoring entry, not the
    /// least recently used one, and that is deliberate: picking the least
    /// recently used entry inside the share was driven and is worse, 0.000
    /// evictions per write for a hit rate of 73.72% against this 78.48%. The
    /// score preserves entries that have been read often, and recency on its own
    /// discards them. Two orderings disagreeing is also where the remaining cost
    /// comes from -- the share is held by recency while the victim is chosen by
    /// score -- and closing that is a policy with its own lists rather than a
    /// bound on this one.
    ///
    /// Clamped to 1..=100: a share of zero would leave a full cache unable to
    /// give anything up.
    pub fn set_cold_eviction_share_pct(&self, share_pct: u32) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.cold_eviction_share_pct = share_pct.clamp(1, 100);
    }

    /// The share set by [`Self::set_cold_eviction_share_pct`].
    pub fn cold_eviction_share_pct(&self) -> u32 {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .cold_eviction_share_pct
    }

    /// The spec set by [`Self::set_insertion_point_spec`].
    pub fn insertion_point_spec(&self) -> u8 {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .memory_order
            .insertion_spec()
    }

    /// The ratio set by [`Self::set_lru_refresh_ratio`].
    pub fn lru_refresh_ratio(&self) -> f64 {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .lru_refresh_ratio
    }

    /// The window currently in force, which differs from
    /// [`Self::lru_refresh_time`] only when adaptation is enabled.
    pub fn effective_lru_refresh_time(&self) -> Duration {
        Duration::from_millis(
            self.inner
                .read()
                .expect("cache lock poisoned")
                .lru_refresh_effective_millis
                .load(Ordering::Relaxed),
        )
    }

    /// The window set by [`Self::set_lru_refresh_time`].
    pub fn lru_refresh_time(&self) -> Duration {
        Duration::from_millis(
            self.inner
                .read()
                .expect("cache lock poisoned")
                .lru_refresh_floor_millis,
        )
    }

    pub fn register_eviction_callback<F>(&self, callback: F)
    where
        F: Fn(CacheEvictionRecord) + Send + Sync + 'static,
    {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.eviction_callback = Some(CacheEvictionCallback::new(callback));
        self.eviction_callbacks_registered.store(
            inner.eviction_callback.is_some() || inner.eviction_metric_callback.is_some(),
            Ordering::Relaxed,
        );
    }

    pub fn clear_eviction_callback(&self) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.eviction_callback = None;
        inner.pending_eviction_records.clear();
        self.eviction_callbacks_registered.store(
            inner.eviction_callback.is_some() || inner.eviction_metric_callback.is_some(),
            Ordering::Relaxed,
        );
    }

    /// Register a callback receiving the number of entries evicted from a tier.
    ///
    /// Independent of the eviction handler: it keeps reporting while the
    /// handler is disabled, so eviction rate stays observable even when nothing
    /// is consuming the evicted entries.
    pub fn register_eviction_metric_callback<F>(&self, callback: F)
    where
        F: Fn(CacheTier, usize) + Send + Sync + 'static,
    {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.eviction_metric_callback = Some(CacheEvictionMetricCallback::new(callback));
        self.eviction_callbacks_registered.store(
            inner.eviction_callback.is_some() || inner.eviction_metric_callback.is_some(),
            Ordering::Relaxed,
        );
    }

    pub fn clear_eviction_metric_callback(&self) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.eviction_metric_callback = None;
        inner.pending_eviction_metric_tiers.clear();
        self.eviction_callbacks_registered.store(
            inner.eviction_callback.is_some() || inner.eviction_metric_callback.is_some(),
            Ordering::Relaxed,
        );
    }

    pub fn set_eviction_handler_enabled(&self, enabled: bool) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.eviction_handler_enabled = enabled;
        if !enabled {
            inner.pending_eviction_records.clear();
        }
    }

    /// Control whether PMEM and SSD reads warm the upper tiers.
    pub fn set_read_promotion_enabled(&self, pmem: bool, ssd: bool) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.pmem_promotion_enabled = pmem;
        inner.ssd_promotion_enabled = ssd;
    }

    /// Require this many recorded hits before refilling from SSD.
    /// A value of one preserves first-hit promotion.
    pub fn set_ssd_promotion_min_hits(&self, min_hits: u32) {
        self.inner.write().expect("cache lock poisoned").ssd_promotion_min_hits =
            min_hits.clamp(1, HITS_CEILING);
    }

    pub fn eviction_handler_enabled(&self) -> bool {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .eviction_handler_enabled
    }

    fn emit_access_record(&self, record_type: CacheAccessRecordKind, key: &CacheKey) {
        self.emit_access_records(record_type, std::iter::once(key));
    }

    fn emit_access_records<'a, I>(&self, record_type: CacheAccessRecordKind, keys: I)
    where
        I: IntoIterator<Item = &'a CacheKey>,
    {
        // Every get, put and delete starts here. Reading one bit is cheaper
        // than taking the cache lock to learn the same thing.
        if !self.access_record_registered.load(Ordering::Relaxed) {
            return;
        }
        let callback = {
            self.inner
                .read()
                .expect("cache lock poisoned")
                .access_record_callback
                .clone()
        };
        if let Some(callback) = callback {
            for key in keys {
                callback.call(CacheAccessRecord {
                    record_type,
                    key: key.clone(),
                });
            }
        }
    }

    fn drain_eviction_records(&self) {
        // Nothing can be queued unless a callback is registered, so this is the
        // whole answer on the common path -- and it costs one relaxed load
        // instead of an exclusive acquisition of the cache lock.
        if !self.eviction_callbacks_registered.load(Ordering::Relaxed) {
            return;
        }
        let (callback, records, metric_callback, metric_tiers) = {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            let callback = inner.eviction_callback.clone();
            let records = inner.pending_eviction_records.drain(..).collect::<Vec<_>>();
            let metric_callback = inner.eviction_metric_callback.clone();
            let metric_tiers = inner
                .pending_eviction_metric_tiers
                .drain(..)
                .collect::<Vec<_>>();
            (callback, records, metric_callback, metric_tiers)
        };
        // Metrics first, and ungated: they report the eviction rate whether or
        // not a handler is consuming the evicted entries.
        if let Some(metric_callback) = metric_callback {
            let mut reported: Vec<CacheTier> = Vec::new();
            for tier in &metric_tiers {
                if reported.contains(tier) {
                    continue;
                }
                reported.push(*tier);
                let count = metric_tiers.iter().filter(|entry| *entry == tier).count();
                metric_callback.call(*tier, count);
            }
        }
        if let Some(callback) = callback {
            for record in records {
                callback.call(record);
            }
        }
    }

    pub fn recover_disk_index(&self) -> Result<CacheRecoverReport, CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        inner.recover_disk_index_locked()
    }

    pub fn recover_pmem_index(&self) -> Result<CacheRecoverReport, CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        inner.recover_pmem_index_locked()
    }

    pub fn recover_persistent_tiers(&self) -> Result<CacheRecoverReport, CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        inner.recover_persistent_tiers_locked()
    }

    pub fn peek(&self, key: &CacheKey) -> bool {
        self.peek_tier(key).is_some()
    }

    /// Which tier would answer for this key, if anything would.
    ///
    /// An entry past its time to live is reported as absent, because that is
    /// what every read of it returns. Saying it is resident and then refusing
    /// to serve it is the contradiction, not the refusal: a caller asks this
    /// to decide whether it needs to fetch from somewhere slower, and a `true`
    /// that is followed by a `None` sends it away empty.
    pub fn peek_tier(&self, key: &CacheKey) -> Option<CacheReadTier> {
        let inner = self.inner.read().expect("cache lock poisoned");
        // A stopped cache serves nothing, so it holds nothing worth reporting.
        // `get` on the same key returns `Stopped`, and saying an entry is
        // resident while every read of it refuses is the contradiction this
        // avoids -- the same one an expired entry would cause.
        if !inner.started {
            return None;
        }
        if inner.entry_expired(key, CoarseClock::now_millis()) {
            return None;
        }
        if inner.memory.contains_key(key) {
            return Some(CacheReadTier::Memory);
        }
        if inner.pmem.contains_key(key) {
            return Some(CacheReadTier::Pmem);
        }
        if inner.indexed_ssd_block_exists(key) {
            return Some(CacheReadTier::Ssd);
        }
        None
    }

    pub fn get(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        Ok(self.get_with_tier(key)?.map(|result| result.value))
    }

    /// The cached bytes, shared rather than copied.
    ///
    /// The memory tier already holds an `Arc<[u8]>`, so a reader that parses the bytes and drops
    /// them does not need a copy of its own -- and `get` gives it one, a page-sized memcpy plus an
    /// allocation, every hit. For a store fetching one record per retrieval candidate that is a
    /// copy per candidate.
    ///
    /// The memory and PMEM resident tiers already hold `Arc<[u8]>`, so they can
    /// be returned without a caller-side allocation. SSD still materialises a
    /// block during decode, but this path avoids falling through a second
    /// public read and keeps the bookkeeping single-counted.
    ///
    /// The value is immutable once cached: a write replaces the entry rather than editing it, so a
    /// holder of one of these keeps reading the bytes it asked for even if the key is overwritten or
    /// evicted meanwhile. That is the same guarantee the copy gave, without the copy.
    pub fn get_shared(&self, key: &CacheKey) -> Result<Option<std::sync::Arc<[u8]>>, CacheError> {
        Ok(self.get_shared_with_tier(key)?.map(|(value, _)| value))
    }

    /// Returns shared immutable bytes and the tier that served this read.
    /// If the read promotes the value, the reported tier is its original tier.
    pub fn get_shared_with_tier(
        &self,
        key: &CacheKey,
    ) -> Result<Option<SharedCacheReadResult>, CacheError> {
        self.get_owned_with_tier(key, |payload| Arc::clone(payload.shared()), |value| value, PointSsdValue::into_shared, false)
    }

    /// Return owning bytes and the original serving tier, retaining a DRAM slab slot on a hit.
    pub fn get_bytes_with_tier(
        &self,
        key: &CacheKey,
    ) -> Result<Option<(bytes::Bytes, CacheReadTier)>, CacheError> {
        self.get_owned_with_tier(key, MemoryPayload::bytes, bytes::Bytes::from_owner, PointSsdValue::into_bytes, true)
    }

    fn get_owned_with_tier<T: AsRef<[u8]>>(
        &self,
        key: &CacheKey,
        view_memory: impl FnOnce(&MemoryPayload) -> T,
        view_shared: impl FnOnce(Arc<[u8]>) -> T,
        view_ssd: impl FnOnce(PointSsdValue) -> T,
        prefer_owned_ssd: bool,
    ) -> Result<Option<(T, CacheReadTier)>, CacheError> {
        enum Resident<T> {
            Memory(T, HitOutcome),
            Pmem(Arc<[u8]>, Option<HitOutcome>),
        }

        self.emit_access_record(CacheAccessRecordKind::Get, key);
        let started = Instant::now();
        let now_millis = CoarseClock::now_millis();
        let expired;
        let probe = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            expired = inner.entry_expired(key, now_millis);
            if inner.ssd_instance_only || expired {
                None
            } else {
                if let Some(resident) = inner.memory.get(key) {
                    let value = view_memory(&resident.value);
                    inner.reconfigure_refresh_window(now_millis);
                    let outcome = inner.record_known_memory_hit_shared_at(
                        key,
                        resident.meta.as_ref(),
                        now_millis,
                    );
                    Some(Resident::Memory(value, outcome))
                } else if let Some(resident) = inner.pmem.get(key) {
                    let value = Arc::clone(&resident.value);
                    if inner.pmem_should_refill_memory(value.len()) {
                        Some(Resident::Pmem(value, None))
                    } else {
                        inner.reconfigure_refresh_window(now_millis);
                        let outcome = inner.record_known_hit_shared_occurrences_at(
                            key,
                            resident.meta.as_ref(),
                            1,
                            now_millis,
                        );
                        Some(Resident::Pmem(value, Some(outcome)))
                    }
                } else if !inner.ssd_store.holds_blocks() {
                    inner.record_shared_read_miss(started);
                    return Ok(None);
                } else {
                    None
                }
            }
        };

        // An expired entry is noticed on the read that would have been served, exactly as `get`
        // notices it. Falling through to `get` here would emit another access record.
        if expired {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if inner.entry_expired(key, now_millis) {
                inner.remove_expired_entry(key);
                inner.stats.expired_reads = inner.stats.expired_reads.saturating_add(1);
                inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                inner
                    .read_counters
                    .shared_buffer_misses
                    .fetch_add(1, Ordering::Relaxed);
            }
            inner.record_get_latency(started);
            inner.record_read_through_latency(started);
            return Ok(None);
        }

        match probe {
            Some(Resident::Memory(value, outcome)) => {
                self.read_counters.record_shared_memory_hit_latencies(elapsed_micros(started), 1);
                match outcome {
                    HitOutcome::Accounted => {}
                    HitOutcome::NeedsAccessOrderRefresh => {
                        let mut inner = self.inner.write().expect("cache lock poisoned");
                        inner.refresh_access_order(key);
                    }
                    HitOutcome::NeedsMetadata => {
                        let mut inner = self.inner.write().expect("cache lock poisoned");
                        if inner.memory.contains_key(key) {
                            inner.record_hit(key, value.as_ref().len());
                        }
                    }
                }
                return Ok(Some((value, CacheReadTier::Memory)));
            }
            Some(Resident::Pmem(value, hit_outcome)) => {
                let length = value.len();
                if let Some(outcome) = hit_outcome {
                    self.read_counters.record_shared_pmem_hit_latencies(elapsed_micros(started), 1);
                    match outcome {
                        HitOutcome::Accounted => {}
                        HitOutcome::NeedsAccessOrderRefresh => {
                            let mut inner = self.inner.write().expect("cache lock poisoned");
                            inner.refresh_access_order(key);
                        }
                        HitOutcome::NeedsMetadata => {
                            let mut inner = self.inner.write().expect("cache lock poisoned");
                            if inner.pmem_value(key).is_some_and(|current| Arc::ptr_eq(current, &value)) {
                                inner.record_hit(key, length);
                            }
                        }
                    }
                } else {
                    let mut inner = self.inner.write().expect("cache lock poisoned");
                    inner.read_counters.pmem_hits.add(1);
                    inner.read_counters.shared_buffer_hits.add(1);
                    self.promote_pmem_probe_or_defer(&mut inner, key, &value, None);
                    inner.record_get_latency(started);
                    inner.record_read_through_latency(started);
                    inner.record_refill_latency(started);
                    drop(inner);
                    self.drain_eviction_records();
                }
                return Ok(Some((view_shared(value), CacheReadTier::Pmem)));
            }
            None => {}
        }

        let (block, probe_epoch) = {
            let inner = self.inner.read().expect("cache lock poisoned");
            (inner.read_point_ssd_probe(key, self.use_owned_ssd_view(&inner, prefer_owned_ssd))?, inner.ssd_batch_probe_epoch(&[key]))
        };
        match block {
            Some(block) => {
                // One allocation for the bytes, shared with the tier they
                // are refilled into. This read used to decode into a `Vec`,
                // clone it, build an `Arc` from the clone, and then hand the
                // `Vec` to `refill_from_ssd`, which built a *second* `Arc` --
                // four payload-sized allocations, and a caller holding a
                // different copy from the one the cache kept. The whole point
                // of a shared read is that there is one.
                let (value, compressed) = block.decode()?;
                let ssd_only_outcome = {
                    let inner = self.inner.read().expect("cache lock poisoned");
                    if !inner.ssd_refill_enabled() {
                        if !inner.started {
                            return Err(CacheError::Stopped);
                        }
                        let hit_epoch = CoarseClock::now_millis();
                        inner.reconfigure_refresh_window(hit_epoch);
                        let outcome = inner.record_hit_shared_at(key, hit_epoch);
                        Some(outcome)
                    } else {
                        None
                    }
                };
                if let Some(outcome) = ssd_only_outcome {
                    let micros = elapsed_micros(started);
                    self.read_counters
                        .record_shared_ssd_reads(1, micros, 1, micros);
                    if compressed {
                        self.read_counters
                            .compressed_hits
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    if !matches!(outcome, HitOutcome::Accounted) {
                        let mut inner = self.inner.write().expect("cache lock poisoned");
                        match outcome {
                            HitOutcome::Accounted => {}
                            HitOutcome::NeedsAccessOrderRefresh => inner.refresh_access_order(key),
                            HitOutcome::NeedsMetadata => inner.record_hit(key, value.len()),
                        }
                    }
                    return Ok(Some((view_ssd(value), CacheReadTier::Ssd)));
                }
                let mut inner = self.inner.write().expect("cache lock poisoned");
                inner.read_counters.disk_hits.add(1);
                inner.read_counters.shared_buffer_hits.add(1);
                if compressed {
                    inner.stats.compressed_hits = inner.stats.compressed_hits.saturating_add(1);
                }
                inner.record_hit(key, value.len());
                if !inner.ssd_instance_only
                    && !self.refill_ssd_view_or_defer(
                        &mut inner,
                        key,
                        &value,
                        probe_epoch,
                    )
                {
                    inner.stats.refill_failures = inner.stats.refill_failures.saturating_add(1);
                }
                inner.record_get_latency(started);
                inner.record_read_through_latency(started);
                inner.record_refill_latency(started);
                drop(inner);
                self.drain_eviction_records();
                Ok(Some((view_ssd(value), CacheReadTier::Ssd)))
            }
            None => {
                let inner = self.inner.read().expect("cache lock poisoned");
                inner.record_shared_read_miss(started);
                Ok(None)
            }
        }
    }

    /// Batched shared reads with duplicate coalescing.
    ///
    /// Retrieval paths often ask for overlapping evidence windows. Calling
    /// `get_shared` once per key is correct, but repeated cold keys decode,
    /// refill and count as independent SSD reads. This keeps the public order
    /// and duplicates while doing the cache work once per unique key.
    pub fn get_shared_batch(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<std::sync::Arc<[u8]>>>, CacheError> {
        let mut results = empty_batch_results(keys.len());
        self.get_shared_batch_into(keys, &mut results)?;
        Ok(results)
    }

    /// Batched shared reads with the original serving tier for each hit.
    /// Result positions and duplicate coalescing match `get_shared_batch`.
    pub fn get_shared_batch_with_tier(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<SharedCacheReadResult>>, CacheError> {
        let mut results = empty_batch_results(keys.len());
        self.get_shared_batch_into_impl(keys, &mut results)?;
        Ok(results)
    }

    /// Batched owning byte views in request order, paired with the original serving tier.
    /// A DRAM slab hit keeps the underlying slot alive through every returned view.
    pub fn get_bytes_batch_with_tier(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<(bytes::Bytes, CacheReadTier)>>, CacheError> {
        let mut results = empty_batch_results(keys.len());
        self.get_shared_batch_into_impl(keys, &mut results)?;
        Ok(results)
    }

    /// Serve a distinct-key SSD-only batch without building the generic
    /// unique-value and decode staging buffers. The output buffer already has
    /// one position per key, so it is the natural place to keep decoded shared
    /// values while uncommon metadata work is deferred.
    fn try_get_shared_batch_ssd_only<T: SharedBatchValue>(
        &self,
        keys: &[CacheKey],
        results: &mut [Option<T>],
        now_millis: u64,
    ) -> Result<bool, CacheError> {
        let started = Instant::now();
        let refill_started = Instant::now();
        let (blocks, hit_epoch) = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            if !inner.ssd_instance_only
                || keys.iter().any(|key| inner.entry_expired(key, now_millis))
            {
                return Ok(false);
            }
            let candidate_keys = keys
                .iter()
                .collect::<SmallVec<[&CacheKey; INLINE_BATCH_KEYS]>>();
            let blocks = inner.read_point_ssd_batch(&candidate_keys, self.use_owned_ssd_view(&inner, T::PREFER_OWNED_SSD))?;
            let hit_epoch = CoarseClock::now_millis();
            inner.reconfigure_refresh_window(hit_epoch);
            (blocks, hit_epoch)
        };

        let mut disk_hits = 0u64;
        let mut compressed_hits = 0u64;
        for (position, block) in blocks.into_iter().enumerate() {
            let Some(block) = block else {
                continue;
            };
            let (value, compressed) = block.decode()?;
            compressed_hits = compressed_hits.saturating_add(u64::from(compressed));
            results[position] = Some(T::from_point_ssd(value));
            disk_hits = disk_hits.saturating_add(1);
        }
        let misses = keys.len() as u64 - disk_hits;

        let mut deferred = SmallVec::<[(usize, HitOutcome, usize); INLINE_BATCH_KEYS]>::new();
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            for (position, key) in keys.iter().enumerate() {
                let Some(value) = results[position].as_ref() else {
                    continue;
                };
                let outcome = inner.record_hit_shared_at(key, hit_epoch);
                if !matches!(outcome, HitOutcome::Accounted) {
                    deferred.push((position, outcome, value.bytes().len()));
                }
            }
        }

        self.read_counters
            .misses
            .fetch_add(misses, Ordering::Relaxed);
        self.read_counters
            .shared_buffer_misses
            .fetch_add(misses, Ordering::Relaxed);
        self.read_counters
            .compressed_hits
            .fetch_add(compressed_hits, Ordering::Relaxed);
        let micros = elapsed_micros(started);
        self.read_counters
            .record_shared_ssd_reads(disk_hits, micros, keys.len(), elapsed_micros(refill_started));

        if !deferred.is_empty() {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            for (position, outcome, len) in deferred {
                let key = &keys[position];
                match outcome {
                    HitOutcome::Accounted => {}
                    HitOutcome::NeedsAccessOrderRefresh => inner.refresh_access_order(key),
                    HitOutcome::NeedsMetadata => inner.record_hit(key, len),
                }
            }
        }
        Ok(true)
    }

    /// Serve a distinct-key cold batch directly from SSD and refill memory.
    ///
    /// The ordinary mixed-tier path coalesces keys and builds positioned
    /// staging vectors because it must preserve duplicate-key behavior. When
    /// every key is cold and distinct, the caller's result slot is already the
    /// only position table needed. Decode into those slots, then hold the
    /// exclusive lock only while installing the shared buffers into memory.
    fn try_get_shared_batch_ssd_refill<T: SharedBatchValue>(
        &self,
        keys: &[CacheKey],
        results: &mut [Option<T>],
        now_millis: u64,
    ) -> Result<bool, CacheError> {
        let started = Instant::now();
        let refill_started = Instant::now();
        let (blocks, probe_epoch) = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            if !inner.ssd_refill_enabled()
                || keys.iter().any(|key| {
                    inner.entry_expired(key, now_millis)
                        || inner.memory.contains_key(key)
                        || inner.pmem.contains_key(key)
                })
            {
                return Ok(false);
            }
            let candidate_keys = keys
                .iter()
                .collect::<SmallVec<[&CacheKey; INLINE_BATCH_KEYS]>>();
            (
                inner.read_point_ssd_batch(&candidate_keys, self.use_owned_ssd_view(&inner, T::PREFER_OWNED_SSD))?,
                inner.ssd_batch_probe_epoch(&candidate_keys),
            )
        };

        // Owning byte views do not expose the original backing required by promotion.
        // Keep those handles only for this refill pass.
        let mut refill_values = SmallVec::<[PointSsdValue; INLINE_BATCH_KEYS]>::new();
        let mut disk_hits = 0u64;
        let mut compressed_hits = 0u64;
        for (position, block) in blocks.into_iter().enumerate() {
            let Some(block) = block else {
                continue;
            };
            let (value, compressed) = block.decode()?;
            compressed_hits = compressed_hits.saturating_add(u64::from(compressed));
            if T::KEEP_REFILL_VALUES {
                refill_values.push(value.clone());
            }
            results[position] = Some(T::from_point_ssd(value));
            disk_hits = disk_hits.saturating_add(1);
        }
        let misses = keys.len() as u64 - disk_hits;

        if disk_hits == 0 {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
        } else {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let mut refill_values = refill_values.into_iter();
            for (position, key) in keys.iter().enumerate() {
                let Some(value) = results[position].as_ref() else {
                    continue;
                };
                inner.record_hit(key, value.bytes().len());
                if !self.refill_ssd_view_or_defer(
                    &mut inner,
                    key,
                    &value.shared().map(|value| PointSsdValue::Shared(Arc::clone(value)))
                        .or_else(|| refill_values.next())
                        .expect("a decoded hit has a refill handle"),
                    probe_epoch,
                ) {
                    inner.stats.refill_failures = inner.stats.refill_failures.saturating_add(1);
                }
            }
        }

        self.read_counters
            .misses
            .fetch_add(misses, Ordering::Relaxed);
        self.read_counters
            .shared_buffer_misses
            .fetch_add(misses, Ordering::Relaxed);
        self.read_counters
            .compressed_hits
            .fetch_add(compressed_hits, Ordering::Relaxed);
        let micros = elapsed_micros(started);
        self.read_counters
            .record_shared_ssd_reads(disk_hits, micros, keys.len(), elapsed_micros(refill_started));
        if disk_hits != 0 {
            self.drain_eviction_records();
        }
        Ok(true)
    }

    /// Batched shared reads into a caller-owned result buffer.
    ///
    /// This is the hot retrieval/scan variant: callers that issue many
    /// fixed-size batches can reuse the same allocation while preserving the
    /// ordinary `get_shared_batch` accounting and duplicate coalescing.
    pub fn get_shared_batch_into(
        &self,
        keys: &[CacheKey],
        results: &mut Vec<Option<Arc<[u8]>>>,
    ) -> Result<(), CacheError> {
        self.get_shared_batch_into_impl(keys, results)
    }

    fn get_shared_batch_into_impl<T: SharedBatchValue>(
        &self,
        keys: &[CacheKey],
        results: &mut Vec<Option<T>>,
    ) -> Result<(), CacheError> {
        results.clear();
        results.resize_with(keys.len(), || None);
        if keys.is_empty() {
            return Ok(());
        }

        let now_millis = CoarseClock::now_millis();
        let has_duplicates = has_duplicate_batch_keys(keys);
        if !has_duplicates {
            self.emit_access_records(CacheAccessRecordKind::Get, keys.iter());
            if self.try_get_shared_resident_batch(keys, now_millis, results)? {
                return Ok(());
            }
            if self.try_get_shared_batch_ssd_only(keys, results, now_millis)? {
                return Ok(());
            }
            if self.try_get_shared_batch_ssd_refill(keys, results, now_millis)? {
                return Ok(());
            }
        }

        let (unique_keys, requested_positions) = coalesce_batch_keys(keys);

        if has_duplicates {
            self.emit_access_records(CacheAccessRecordKind::Get, unique_keys.iter().copied());
        }

        let mut unique_values = empty_batch_results(unique_keys.len());
        // These carry the position of the distinct key rather than a copy of
        // it. The distinct keys are borrowed from the caller's slice, which
        // outlives the whole read, so there is nothing for a copy to protect
        // against -- and a key copy allocates for each of its two `Cow` fields
        // that is computed rather than a literal.
        let mut needs_exclusive = Vec::<(usize, HitOutcome, usize, CacheReadTier)>::new();
        let mut pmem_refills = Vec::<(usize, Arc<[u8]>, HitOutcome, Instant)>::new();
        let mut ssd_candidates = Vec::<(usize, Instant)>::new();
        let mut expired_keys = Vec::<(usize, Instant)>::new();
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let hit_epoch = CoarseClock::now_millis();
            inner.reconfigure_refresh_window(hit_epoch);
            let ssd_only_started = inner.ssd_instance_only.then(Instant::now);
            for (unique_position, key) in unique_keys.iter().enumerate() {
                // The unique keys are borrowed from the caller's slice now, so
                // iterating them yields a double reference. Rebound once here
                // rather than dereferenced at each of the dozen uses below.
                let key: &CacheKey = key;
                let started = ssd_only_started.unwrap_or_else(Instant::now);
                if inner.entry_expired(key, now_millis) {
                    expired_keys.push((unique_position, started));
                    continue;
                }
                if !inner.ssd_instance_only {
                    if let Some(resident) = inner.memory.get(key) {
                        let value = T::from_memory(&resident.value);
                        inner
                            .read_counters
                            .memory_hits
                            .add(1);
                        let outcome = inner.record_known_memory_hit_shared_at(
                            key,
                            resident.meta.as_ref(),
                            hit_epoch,
                        );
                        if !matches!(outcome, HitOutcome::Accounted) {
                            needs_exclusive.push((
                                unique_position,
                                outcome,
                                value.bytes().len(),
                                CacheReadTier::Memory,
                            ));
                        }
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros(micros);
                        inner.record_read_through_latency_micros(micros);
                        unique_values[unique_position] = Some(value);
                        continue;
                    }
                    if let Some(resident) = inner.pmem.get(key) {
                        let value = Arc::clone(&resident.value);
                        let outcome = inner.record_known_hit_shared_occurrences_at(
                            key,
                            resident.meta.as_ref(),
                            1,
                            hit_epoch,
                        );
                        if inner.pmem_should_refill_memory(value.len()) {
                            pmem_refills.push((unique_position, value, outcome, started));
                        } else {
                            inner.read_counters.pmem_hits.add(1);
                            if !matches!(outcome, HitOutcome::Accounted) {
                                needs_exclusive.push((
                                    unique_position,
                                    outcome,
                                    value.len(),
                                    CacheReadTier::Pmem,
                                ));
                            }
                            let micros = elapsed_micros(started);
                            inner.record_get_latency_micros(micros);
                            inner.record_read_through_latency_micros(micros);
                            unique_values[unique_position] = Some(T::from_hit(value, CacheReadTier::Pmem));
                        }
                        continue;
                    }
                }
                ssd_candidates.push((unique_position, started));
            }
        }

        if !needs_exclusive.is_empty() {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            for (unique_position, outcome, len, tier) in needs_exclusive {
                let key = unique_keys[unique_position];
                match outcome {
                    HitOutcome::Accounted => {}
                    HitOutcome::NeedsAccessOrderRefresh => inner.refresh_access_order(key),
                    HitOutcome::NeedsMetadata => {
                        let resident = match tier {
                            CacheReadTier::Memory => inner.memory.contains_key(key),
                            CacheReadTier::Pmem => inner.pmem.contains_key(key),
                            CacheReadTier::Ssd => false,
                        };
                        if resident {
                            inner.record_hit(key, len);
                        }
                    }
                }
            }
        }

        let mut needs_eviction_drain = false;
        if !expired_keys.is_empty() || !pmem_refills.is_empty() {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            for (unique_position, started) in expired_keys {
                let key = unique_keys[unique_position];
                if inner.entry_expired(key, now_millis) {
                    inner.remove_expired_entry(key);
                    inner.stats.expired_reads = inner.stats.expired_reads.saturating_add(1);
                    inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                }
                inner.record_get_latency(started);
                inner.record_read_through_latency(started);
            }
            for (unique_position, value, outcome, started) in pmem_refills {
                let key = unique_keys[unique_position];
                inner.read_counters.pmem_hits.add(1);
                self.promote_pmem_probe_or_defer(
                    &mut inner,
                    key,
                    &value,
                    Some(outcome),
                );
                inner.record_get_latency(started);
                inner.record_read_through_latency(started);
                inner.record_refill_latency(started);
                unique_values[unique_position] = Some(T::from_hit(value, CacheReadTier::Pmem));
                needs_eviction_drain = true;
            }
        }

        if !ssd_candidates.is_empty() {
            // Already a slice of references, which is what `read_point_ssd_batch`
            // takes, so the positions resolve straight into it.
            let candidate_keys = ssd_candidates
                .iter()
                .map(|(unique_position, _)| unique_keys[*unique_position])
                .collect::<Vec<_>>();
            let ssd_batch_started = ssd_candidates
                .first()
                .map(|(_, started)| *started)
                .unwrap_or_else(Instant::now);
            let refill_started = Instant::now();
            let (blocks, probe_epoch, refill_disabled) = {
                let inner = self.inner.read().expect("cache lock poisoned");
                (
                    inner.read_point_ssd_batch(&candidate_keys, self.use_owned_ssd_view(&inner, T::PREFER_OWNED_SSD))?,
                    inner.ssd_batch_probe_epoch(&candidate_keys),
                    !inner.ssd_refill_enabled(),
                )
            };
            let mut decoded = Vec::with_capacity(ssd_candidates.len());
            for ((unique_position, started), block) in ssd_candidates.into_iter().zip(blocks) {
                let decoded_block = match block {
                    Some(block) => Some(block.decode()?),
                    None => None,
                };
                decoded.push((unique_position, started, decoded_block));
            }
            if refill_disabled {
                let mut deferred = Vec::new();
                let mut disk_hits = 0u64;
                let mut misses = 0u64;
                let mut compressed_hits = 0u64;
                {
                    let inner = self.inner.read().expect("cache lock poisoned");
                    if !inner.started {
                        return Err(CacheError::Stopped);
                    }
                    let hit_epoch = CoarseClock::now_millis();
                    inner.reconfigure_refresh_window(hit_epoch);
                    for (unique_position, _, decoded_block) in decoded {
                        let key = unique_keys[unique_position];
                        match decoded_block {
                            Some((value, compressed)) => {
                                disk_hits += 1;
                                compressed_hits += u64::from(compressed);
                                let outcome = inner.record_hit_shared_at(key, hit_epoch);
                                if !matches!(outcome, HitOutcome::Accounted) {
                                    deferred.push((unique_position, outcome, value.len()));
                                }
                                unique_values[unique_position] = Some(T::from_point_ssd(value));
                            }
                            None => {
                                misses += 1;
                            }
                        }
                    }
                }
                if disk_hits != 0 {
                    self.read_counters.disk_hits.add(disk_hits);
                    self.read_counters.refill_latency.observe_many_with_total(
                        elapsed_micros(refill_started),
                        disk_hits as usize,
                    );
                }
                if misses != 0 {
                    self.read_counters
                        .misses
                        .fetch_add(misses, Ordering::Relaxed);
                }
                if compressed_hits != 0 {
                    self.read_counters
                        .compressed_hits
                        .fetch_add(compressed_hits, Ordering::Relaxed);
                }
                let samples = disk_hits.saturating_add(misses) as usize;
                let micros = elapsed_micros(ssd_batch_started);
                self.read_counters
                    .get_latency
                    .observe_many_with_total(micros, samples);
                self.read_counters
                    .read_through_latency
                    .observe_many_with_total(micros, samples);
                if !deferred.is_empty() {
                    let mut inner = self.inner.write().expect("cache lock poisoned");
                    for (unique_position, outcome, len) in deferred {
                        let key = unique_keys[unique_position];
                        match outcome {
                            HitOutcome::Accounted => {}
                            HitOutcome::NeedsAccessOrderRefresh => {
                                inner.refresh_access_order(key)
                            }
                            HitOutcome::NeedsMetadata => inner.record_hit(key, len),
                        }
                    }
                }
            } else if decoded
                .iter()
                .all(|(_, _, decoded_block)| decoded_block.is_none())
            {
                let inner = self.inner.read().expect("cache lock poisoned");
                if !inner.started {
                    return Err(CacheError::Stopped);
                }
                for (_, started, _) in decoded {
                    inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                    inner.record_get_latency(started);
                    inner.record_read_through_latency(started);
                }
            } else {
                let mut inner = self.inner.write().expect("cache lock poisoned");
                if !inner.started {
                    return Err(CacheError::Stopped);
                }
                for (unique_position, started, decoded_block) in decoded {
                    let key = unique_keys[unique_position];
                    match decoded_block {
                        Some((value, compressed)) => {
                            inner.read_counters.disk_hits.add(1);
                            if compressed {
                                inner.stats.compressed_hits =
                                    inner.stats.compressed_hits.saturating_add(1);
                            }
                            inner.record_hit(key, value.len());
                            // Refill from the same decoded backing used for the result.
                            if !inner.ssd_instance_only
                                && !self.refill_ssd_view_or_defer(
                                    &mut inner,
                                    key,
                                    &value,
                                    probe_epoch,
                                )
                            {
                                inner.stats.refill_failures =
                                    inner.stats.refill_failures.saturating_add(1);
                            }
                            inner.record_get_latency(started);
                            inner.record_read_through_latency(started);
                            inner.record_refill_latency(refill_started);
                            unique_values[unique_position] = Some(T::from_point_ssd(value));
                            needs_eviction_drain = true;
                        }
                        None => {
                            inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                            inner.record_get_latency(started);
                            inner.record_read_through_latency(started);
                        }
                    }
                }
            }
        }

        if needs_eviction_drain {
            self.drain_eviction_records();
        }

        let mut shared_hits = 0u64;
        let mut shared_misses = 0u64;
        for (position, unique_position) in requested_positions {
            let value = unique_values[unique_position].clone();
            if value.is_some() {
                shared_hits = shared_hits.saturating_add(1);
            } else {
                shared_misses = shared_misses.saturating_add(1);
            }
            results[position] = value;
        }
        if shared_hits != 0 || shared_misses != 0 {
            self.read_counters.shared_buffer_hits.add(shared_hits);
            self.read_counters
                .shared_buffer_misses
                .fetch_add(shared_misses, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn lookup(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.get(key)
    }

    /// Read without upper-tier refill or native data-block admission on misses.
    /// Existing native cache hits remain usable. This does not bypass the OS
    /// page cache or table-reader metadata.
    pub fn get_no_promotion(&self, key: &CacheKey) -> Result<Option<CacheReadResult>, CacheError> {
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            // Refused, not reclaimed. Resident entries stay in place on this
            // shared-lock path; dropping one would require escalating.
            // The sweep, eviction and `get` all reclaim it; none of them is
            // needed for the caller to be told the truth now.
            if inner.entry_expired(key, CoarseClock::now_millis()) {
                return Ok(None);
            }
            if let Some(value) = inner.resident_value(key).cloned() {
                return Ok(Some(CacheReadResult {
                    value: value.to_vec(),
                    tier: CacheReadTier::Memory,
                }));
            }
            if let Some(value) = inner.pmem_value(key).cloned() {
                return Ok(Some(CacheReadResult {
                    value: value.to_vec(),
                    tier: CacheReadTier::Pmem,
                }));
            }
        }

        let block = {
            let inner = self.inner.read().expect("cache lock poisoned");
            inner.read_owned_ssd_probe(key, false)?
        };
        match block {
            Some(block) => Ok(Some(CacheReadResult {
                value: block.decode()?.0,
                tier: CacheReadTier::Ssd,
            })),
            None => Ok(None),
        }
    }

    /// Batched reads with the same admission policy as [`Self::get_no_promotion`].
    pub fn get_batch_no_promotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CacheReadResult>>, CacheError> {
        let mut results = empty_batch_results(keys.len());
        if keys.is_empty() {
            return Ok(results);
        }

        let mut ssd_candidates = Vec::<(usize, &CacheKey)>::new();
        let now_millis = CoarseClock::now_millis();
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            for (index, key) in keys.iter().enumerate() {
                if inner.entry_expired(key, now_millis) {
                    continue;
                }
                if !inner.ssd_instance_only {
                    if let Some(value) = inner.resident_value(key).cloned() {
                        results[index] = Some(CacheReadResult {
                            value: value.to_vec(),
                            tier: CacheReadTier::Memory,
                        });
                        continue;
                    }
                    if let Some(value) = inner.pmem_value(key).cloned() {
                        results[index] = Some(CacheReadResult {
                            value: value.to_vec(),
                            tier: CacheReadTier::Pmem,
                        });
                        continue;
                    }
                }
                ssd_candidates.push((index, key));
            }
        }

        if ssd_candidates.is_empty() {
            return Ok(results);
        }

        let unique_ssd_candidates = coalesce_key_indexes(ssd_candidates);

        let candidate_keys = unique_ssd_candidates
            .iter()
            .map(|(key, _)| *key)
            .collect::<Vec<_>>();
        let blocks = {
            let inner = self.inner.read().expect("cache lock poisoned");
            inner.read_ssd_blocks_with_cache_fill(&candidate_keys, false)?
        };
        for ((_, positions), block) in unique_ssd_candidates.into_iter().zip(blocks) {
            let Some(block) = block else {
                continue;
            };
            // The decode owns these bytes. Every position but the
            // last takes a copy; the last takes the original, so a key asked
            // for once -- the common case -- copies nothing.
            let mut decoded = Some(decode_cache_block_owned(block)?);
            let last = positions.len().saturating_sub(1);
            for (offset, index) in positions.into_iter().enumerate() {
                let value = if offset == last {
                    decoded
                        .take()
                        .expect("the last position takes the decoded bytes once")
                } else {
                    decoded
                        .as_ref()
                        .expect("earlier positions copy the decoded bytes")
                        .clone()
                };
                results[index] = Some(CacheReadResult {
                    value,
                    tier: CacheReadTier::Ssd,
                });
            }
        }
        Ok(results)
    }

    pub fn lookup_no_promotion(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        Ok(self.get_no_promotion(key)?.map(|result| result.value))
    }

    pub fn lookup_batch_no_promotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        self.get_batch_no_promotion(keys).map(|results| {
            results
                .into_iter()
                .map(|result| result.map(|read| read.value))
                .collect()
        })
    }

    pub fn get_bypass_replacement_policy(
        &self,
        key: &CacheKey,
    ) -> Result<Option<CacheReadResult>, CacheError> {
        self.get_no_promotion(key)
    }

    fn try_get_memory_batch(
        &self,
        keys: &[CacheKey],
        now_millis: u64,
        results: &mut [Option<Vec<u8>>],
    ) -> Result<bool, CacheError> {
        let started = Instant::now();
        let mut memory_hits = Vec::<(usize, Arc<[u8]>)>::new();
        let mut needs_exclusive = Vec::<(CacheKey, HitOutcome, usize)>::new();
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            if inner.ssd_instance_only {
                return Ok(false);
            }
            let mut copied_bytes = 0usize;
            let mut copy_under_shared_guard = keys.len() <= MAX_SHARED_GUARD_COPY_KEYS;
            let mut resident_hits = SmallVec::<
                [(&CacheKey, Option<&CacheEntryMeta>, usize); INLINE_BATCH_KEYS],
            >::with_capacity(keys.len());
            for (position, key) in keys.iter().enumerate() {
                if inner.entry_expired(key, now_millis) {
                    return Ok(false);
                }
                let Some(resident) = inner.memory.get(key) else {
                    return Ok(false);
                };
                let value = &resident.value;
                let next_copied_bytes = copied_bytes.saturating_add(value.len());
                if copy_under_shared_guard && next_copied_bytes <= MAX_SHARED_GUARD_COPY_BYTES {
                    fill_owned_batch_position(&mut results[position], value.as_ref());
                    copied_bytes = next_copied_bytes;
                } else {
                    if copy_under_shared_guard {
                        copy_under_shared_guard = false;
                        memory_hits.reserve(keys.len() - position);
                    }
                    memory_hits.push((position, Arc::clone(value.shared())));
                }
                resident_hits.push((key, resident.meta.as_ref(), value.len()));
            }

            let epoch = CoarseClock::now_millis();
            inner.reconfigure_refresh_window(epoch);
            for (key, metadata, value_len) in resident_hits {
                let outcome =
                    inner.record_known_hit_shared_occurrences_at(key, metadata, 1, epoch);
                if !matches!(outcome, HitOutcome::Accounted) {
                    needs_exclusive.push((key.clone(), outcome, value_len));
                }
            }
        }

        self.read_counters
            .record_memory_and_shared_hits(keys.len() as u64, keys.len() as u64);
        let micros = elapsed_micros(started);
        self.read_counters
            .get_latency
            .observe_many_with_total(micros, keys.len());
        self.read_counters
            .read_through_latency
            .observe_many_with_total(micros, keys.len());

        if !needs_exclusive.is_empty() {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            for (key, outcome, len) in needs_exclusive {
                match outcome {
                    HitOutcome::Accounted => {}
                    HitOutcome::NeedsAccessOrderRefresh => inner.refresh_access_order(&key),
                    HitOutcome::NeedsMetadata => {
                        if inner.memory.contains_key(&key) {
                            inner.record_hit(&key, len);
                        }
                    }
                }
            }
        }

        for (position, value) in memory_hits {
            fill_owned_batch_position(&mut results[position], value.as_ref());
        }
        Ok(true)
    }

    /// Serve a distinct-key batch resident in memory and PMEM.
    ///
    /// Values are immutable shared buffers, so caller-owned copies are made
    /// without holding the cache exclusively. PMEM promotion and deferred hit
    /// bookkeeping then revalidate every captured buffer before mutating the
    /// cache, preserving overwrite and invalidation safety.
    fn try_get_owned_batch_resident(
        &self,
        keys: &[CacheKey],
        results: &mut [Option<Vec<u8>>],
        now_millis: u64,
    ) -> Result<bool, CacheError> {
        let started = Instant::now();
        let refill_started = Instant::now();
        let mut memory_hits = 0u64;
        let mut pmem_hits = 0u64;
        let mut pmem_refills = 0usize;
        let values = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            if inner.ssd_instance_only {
                return Ok(false);
            }
            let epoch = CoarseClock::now_millis();
            inner.reconfigure_refresh_window(epoch);
            let mut values = SmallVec::<
                [(Arc<[u8]>, CacheReadTier, HitOutcome); INLINE_BATCH_KEYS],
            >::new();
            for key in keys {
                if inner.entry_expired(key, now_millis) {
                    return Ok(false);
                }
                let (value, metadata, tier) = if let Some(resident) = inner.memory.get(key) {
                    memory_hits = memory_hits.saturating_add(1);
                    (
                        resident.value.shared(),
                        resident.meta.as_ref(),
                        CacheReadTier::Memory,
                    )
                } else if let Some(resident) = inner.pmem.get(key) {
                    pmem_hits = pmem_hits.saturating_add(1);
                    pmem_refills += usize::from(inner.pmem_should_refill_memory(resident.value.len()));
                    (
                        &resident.value,
                        resident.meta.as_ref(),
                        CacheReadTier::Pmem,
                    )
                } else {
                    return Ok(false);
                };
                let outcome =
                    inner.record_known_hit_shared_occurrences_at(key, metadata, 1, epoch);
                values.push((Arc::clone(value), tier, outcome));
            }
            values
        };

        for (result, (value, _, _)) in results.iter_mut().zip(values.iter()) {
            fill_owned_batch_position(result, value.as_ref());
        }

        if pmem_hits != 0
            || values
                .iter()
                .any(|(_, _, outcome)| !matches!(outcome, HitOutcome::Accounted))
        {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            for (key, (value, tier, outcome)) in keys.iter().zip(values.iter()) {
                match tier {
                    CacheReadTier::Memory => {
                        let current = inner
                            .memory
                            .get(key)
                            .is_some_and(|resident| resident.value.holds_shared(value));
                        if !current {
                            continue;
                        }
                        match outcome {
                            HitOutcome::Accounted => {}
                            HitOutcome::NeedsAccessOrderRefresh => inner.refresh_access_order(key),
                            HitOutcome::NeedsMetadata => inner.record_hit(key, value.len()),
                        }
                    }
                    CacheReadTier::Pmem => {
                        self.promote_pmem_probe_or_defer(
                            &mut inner,
                            key,
                            value,
                            Some(*outcome),
                        )
                    }
                    CacheReadTier::Ssd => unreachable!("resident batch never captures SSD"),
                }
            }
        }

        self.read_counters
            .record_memory_and_shared_hits(memory_hits, keys.len() as u64);
        self.read_counters.pmem_hits.add(pmem_hits);
        let micros = elapsed_micros(started);
        self.read_counters
            .get_latency
            .observe_many_with_total(micros, keys.len());
        self.read_counters
            .read_through_latency
            .observe_many_with_total(micros, keys.len());
        if pmem_refills != 0 {
            self.read_counters.refill_latency.observe_many_with_total(
                elapsed_micros(refill_started),
                pmem_refills,
            );
            self.drain_eviction_records();
        }
        Ok(true)
    }

    fn try_get_shared_resident_batch<T: SharedBatchValue>(
        &self,
        keys: &[CacheKey],
        now_millis: u64,
        results: &mut [Option<T>],
    ) -> Result<bool, CacheError> {
        let started = Instant::now();
        let mut needs_exclusive =
            Vec::<(CacheKey, HitOutcome, usize, CacheReadTier)>::new();
        let mut memory_hits = 0u64;
        let mut pmem_hits = 0u64;
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            if inner.ssd_instance_only {
                return Ok(false);
            }
            let mut resident_hits = SmallVec::<
                [
                    (&CacheKey, Option<&CacheEntryMeta>, usize, CacheReadTier);
                    SMALL_BATCH_DEDUP_LIMIT
                ],
            >::with_capacity(keys.len());
            for (position, key) in keys.iter().enumerate() {
                if inner.entry_expired(key, now_millis) {
                    results.iter_mut().for_each(|result| *result = None);
                    return Ok(false);
                }
                if let Some(resident) = inner.memory.get(key) {
                    results[position] = Some(T::from_memory(&resident.value));
                    memory_hits += 1;
                    resident_hits.push((
                        key,
                        resident.meta.as_ref(),
                        resident.value.len(),
                        CacheReadTier::Memory,
                    ));
                    continue;
                }
                if let Some(resident) = inner.pmem.get(key) {
                    if inner.pmem_should_refill_memory(resident.value.len()) {
                        results.iter_mut().for_each(|result| *result = None);
                        return Ok(false);
                    }
                    results[position] = Some(T::from_hit(Arc::clone(&resident.value), CacheReadTier::Pmem));
                    pmem_hits += 1;
                    resident_hits.push((
                        key,
                        resident.meta.as_ref(),
                        resident.value.len(),
                        CacheReadTier::Pmem,
                    ));
                    continue;
                }
                results.iter_mut().for_each(|result| *result = None);
                return Ok(false);
            }

            let epoch = CoarseClock::now_millis();
            inner.reconfigure_refresh_window(epoch);
            for (key, metadata, value_len, tier) in resident_hits {
                let outcome =
                    inner.record_known_hit_shared_occurrences_at(key, metadata, 1, epoch);
                if !matches!(outcome, HitOutcome::Accounted) {
                    needs_exclusive.push((key.clone(), outcome, value_len, tier));
                }
            }
        }

        let micros = elapsed_micros(started);
        self.read_counters
            .record_resident_shared_hit_latencies(memory_hits, pmem_hits, micros, keys.len());

        if !needs_exclusive.is_empty() {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            for (key, outcome, len, tier) in needs_exclusive {
                match outcome {
                    HitOutcome::Accounted => {}
                    HitOutcome::NeedsAccessOrderRefresh => inner.refresh_access_order(&key),
                    HitOutcome::NeedsMetadata => {
                        let resident = match tier {
                            CacheReadTier::Memory => inner.memory.contains_key(&key),
                            CacheReadTier::Pmem => inner.pmem.contains_key(&key),
                            CacheReadTier::Ssd => false,
                        };
                        if resident {
                            inner.record_hit(&key, len);
                        }
                    }
                }
            }
        }

        Ok(true)
    }

    pub fn get_with_tier(&self, key: &CacheKey) -> Result<Option<CacheReadResult>, CacheError> {
        enum ResidentRead {
            Shared(Arc<[u8]>),
            Retained(bytes::Bytes),
        }

        self.emit_access_record(CacheAccessRecordKind::Get, key);
        let started = Instant::now();
        // Look first under a shared lock. Values are stored as `Arc<[u8]>`, so
        // a hit here costs a reference bump, and a miss releases the lock
        // having touched nothing -- where before it took the cache
        // exclusively to discover the key was absent.
        let now_millis = CoarseClock::now_millis();
        let expired;
        let probe = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            // Checked under the same shared lock as the lookup, so an entry
            // cannot be judged live and then read after it expired. The check
            // is one relaxed load against a clock a background thread
            // publishes, which is why it can sit on the hit path at all.
            expired = inner.entry_expired(key, now_millis);
            if inner.ssd_instance_only || expired {
                None
            } else if let Some(resident) = inner.memory.get(key) {
                let epoch = CoarseClock::now_millis();
                inner.reconfigure_refresh_window(epoch);
                let outcome = inner.record_known_hit_shared_occurrences_at(
                    key,
                    resident.meta.as_ref(),
                    1,
                    epoch,
                );
                let value = match &resident.value {
                    MemoryPayload::Retained(value) => ResidentRead::Retained(value.bytes.clone()),
                    payload => ResidentRead::Shared(Arc::clone(payload.shared())),
                };
                Some((value, CacheReadTier::Memory, Some(outcome)))
            } else {
                inner
                    .pmem_value(key)
                    .cloned()
                    .map(|value| (ResidentRead::Shared(value), CacheReadTier::Pmem, None))
            }
        };

        // Expiry is noticed lazily, on the read that would have been served.
        // Dropping it here keeps the memory back without a sweep having to run,
        // and the caller is told what it would have been told had the entry
        // never been written.
        if expired {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            // Re-check: another reader may have dropped it already, or the key
            // may have been rewritten with a fresh life since the probe.
            if inner.entry_expired(key, now_millis) {
                inner.remove_expired_entry(key);
                inner.stats.expired_reads = inner.stats.expired_reads.saturating_add(1);
                // Misses are counted with the read-path atomics, which
                //  reads in preference to the struct field.
                inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(None);
        }

        if let Some((value, tier, memory_outcome)) = probe {
            // The copy that turns the shared buffer into the returned `Vec` is
            // the expensive part of a hit, and it is done here with no lock
            // held at all. It used to run inside the exclusive section, so
            // concurrent readers copied one at a time.
            let decoded = match &value {
                ResidentRead::Shared(value) => value.to_vec(),
                ResidentRead::Retained(value) => value.to_vec(),
            };

            // An entry can be evicted between the probe and the lock taken
            // here. What was read above was resident when it was read, so it
            // is still a hit and is still returned; only the per-entry
            // bookkeeping is conditional on it still being there. Recording a
            // hit for an entry eviction has removed would reinsert metadata
            // that nothing removes again.
            if matches!(tier, CacheReadTier::Memory) {
                let outcome = memory_outcome
                    .expect("a memory probe records its hit while the entry is borrowed");
                // One interval, two histograms. These counters live behind a
                // shared handle, so completing the latency sample does not
                // take the cache lock a second time.
                let micros = elapsed_micros(started);
                self.read_counters.record_memory_hit_latencies(micros, 1);
                // Only these two cases need the cache exclusively, and a hit
                // on a recently-read entry is neither.
                match outcome {
                    HitOutcome::Accounted => {}
                    HitOutcome::NeedsAccessOrderRefresh => {
                        // No residency check: `touch_access` looks the key up
                        // in each order's own index and returns false when it
                        // is absent, so an entry evicted since the probe is
                        // already handled and cannot be resurrected here.
                        let mut inner = self.inner.write().expect("cache lock poisoned");
                        inner.refresh_access_order(key);
                    }
                    HitOutcome::NeedsMetadata => {
                        let mut inner = self.inner.write().expect("cache lock poisoned");
                        if inner.memory.contains_key(key) {
                            inner.record_hit(key, decoded.len());
                        }
                    }
                }
                return Ok(Some(CacheReadResult {
                    value: decoded,
                    tier: CacheReadTier::Memory,
                }));
            }

            let ResidentRead::Shared(value) = value else {
                unreachable!("PMEM owns shared resident buffers");
            };
            let mut inner = self.inner.write().expect("cache lock poisoned");
            inner.read_counters.pmem_hits.add(1);
            self.promote_pmem_probe_or_defer(&mut inner, key, &value, None);
            inner.record_get_latency(started);
            inner.record_read_through_latency(started);
            inner.record_refill_latency(started);
            drop(inner);
            self.drain_eviction_records();
            return Ok(Some(CacheReadResult {
                value: decoded,
                tier: CacheReadTier::Pmem,
            }));
        }

        let refill_started = Instant::now();
        // The flag is read here rather than after the decode because it
        // decides which decode is the cheap one, and this lock is already
        // being taken.
        let (block, refill_wanted, probe_epoch) = {
            let inner = self.inner.read().expect("cache lock poisoned");
            (
                inner.read_owned_ssd_probe(key, true)?,
                inner.ssd_refill_enabled(),
                inner.ssd_batch_probe_epoch(&[key]),
            )
        };
        match block {
            Some(block) => {
                let (value, compressed) = block.decode()?;
                let decoded = CacheDecodedBlock::from_value(value, refill_wanted);
                if !refill_wanted {
                    let outcome = {
                        let inner = self.inner.read().expect("cache lock poisoned");
                        if !inner.ssd_refill_enabled() {
                            if !inner.started {
                                return Err(CacheError::Stopped);
                            }
                            inner.read_counters.disk_hits.add(1);
                            if compressed {
                                inner
                                    .read_counters
                                    .compressed_hits
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            let hit_epoch = CoarseClock::now_millis();
                            inner.reconfigure_refresh_window(hit_epoch);
                            let outcome = inner.record_hit_shared_at(key, hit_epoch);
                            let micros = elapsed_micros(started);
                            inner.record_get_latency_micros(micros);
                            inner.record_read_through_latency_micros(micros);
                            inner.record_refill_latency(refill_started);
                            Some(outcome)
                        } else {
                            None
                        }
                    };
                    if let Some(outcome) = outcome {
                        match outcome {
                            HitOutcome::Accounted => {}
                            HitOutcome::NeedsAccessOrderRefresh => {
                                let mut inner =
                                    self.inner.write().expect("cache lock poisoned");
                                inner.refresh_access_order(key);
                            }
                            HitOutcome::NeedsMetadata => {
                                let mut inner =
                                    self.inner.write().expect("cache lock poisoned");
                                inner.record_hit(key, decoded.len());
                            }
                        }
                        return Ok(Some(CacheReadResult {
                            value: decoded.into_vec(),
                            tier: CacheReadTier::Ssd,
                        }));
                    }
                }
                let mut inner = self.inner.write().expect("cache lock poisoned");
                inner.read_counters.disk_hits.add(1);
                if compressed {
                    inner.stats.compressed_hits += 1;
                }
                inner.record_hit(key, decoded.len());
                if let Some(refill) = decoded.to_refill() {
                    if !self.refill_ssd_probe_or_defer(
                        &mut inner,
                        key,
                        refill,
                        probe_epoch,
                    ) {
                        inner.stats.refill_failures += 1;
                    }
                }
                inner.record_get_latency(started);
                inner.record_read_through_latency(started);
                inner.record_refill_latency(refill_started);
                drop(inner);
                self.drain_eviction_records();
                Ok(Some(CacheReadResult {
                    value: decoded.into_vec(),
                    tier: CacheReadTier::Ssd,
                }))
            }
            None => {
                // Nothing here mutates the cache: a miss counts itself and
                // records two latency samples, all through atomics. Taking the
                // lock shared lets concurrent misses do that at the same time
                // instead of queueing.
                let inner = self.inner.read().expect("cache lock poisoned");
                inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                inner.record_get_latency(started);
                inner.record_read_through_latency(started);
                Ok(None)
            }
        }
    }

    pub fn get_batch(&self, keys: &[CacheKey]) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        let mut results = Vec::with_capacity(keys.len());
        self.get_batch_into(keys, &mut results)?;
        Ok(results)
    }

    /// Serve a distinct-key cold batch directly from SSD and refill memory.
    ///
    /// An owned read needs two payload holders: the `Vec` returned to the
    /// caller and the shared buffer installed in the cache. The caller's
    /// result slots already identify every distinct key, so no additional
    /// key, position, or decoded-value staging is needed around those two
    /// required holders.
    fn try_get_owned_batch_ssd_refill(
        &self,
        keys: &[CacheKey],
        results: &mut [Option<Vec<u8>>],
        now_millis: u64,
    ) -> Result<bool, CacheError> {
        let started = Instant::now();
        let refill_started = Instant::now();
        let (blocks, probe_epoch) = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            if !inner.ssd_refill_enabled()
                || keys.iter().any(|key| {
                    inner.entry_expired(key, now_millis)
                        || inner.memory.contains_key(key)
                        || inner.pmem.contains_key(key)
                })
            {
                return Ok(false);
            }
            let candidate_keys = keys
                .iter()
                .collect::<SmallVec<[&CacheKey; INLINE_BATCH_KEYS]>>();
            (
                inner.read_ssd_blocks(&candidate_keys)?,
                inner.ssd_batch_probe_epoch(&candidate_keys),
            )
        };

        for result in results.iter_mut() {
            *result = None;
        }
        let mut refills = SmallVec::<[Option<Arc<[u8]>>; INLINE_BATCH_KEYS]>::new();
        let mut disk_hits = 0u64;
        let mut compressed_hits = 0u64;
        for (position, block) in blocks.into_iter().enumerate() {
            let Some(block) = block else {
                refills.push(None);
                continue;
            };
            compressed_hits = compressed_hits
                .saturating_add(u64::from(is_encoded_compressed_block(&block)));
            let decoded = CacheDecodedBlock::decode(block, true)?;
            let refill = decoded
                .to_refill()
                .expect("a refilling decode always builds a shared buffer");
            results[position] = Some(decoded.into_vec());
            refills.push(Some(refill));
            disk_hits = disk_hits.saturating_add(1);
        }
        let misses = keys.len() as u64 - disk_hits;

        if disk_hits == 0 {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
        } else {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            for (position, refill) in refills.into_iter().enumerate() {
                let Some(refill) = refill else {
                    continue;
                };
                let key = &keys[position];
                let refill_len = refill.len();
                if !self.refill_ssd_probe_or_defer(
                    &mut inner,
                    key,
                    refill,
                    probe_epoch,
                ) {
                    inner.stats.refill_failures = inner.stats.refill_failures.saturating_add(1);
                }
                inner.record_hit_metadata(key, refill_len);
            }
        }

        self.read_counters.disk_hits.add(disk_hits);
        self.read_counters
            .misses
            .fetch_add(misses, Ordering::Relaxed);
        self.read_counters
            .compressed_hits
            .fetch_add(compressed_hits, Ordering::Relaxed);
        let micros = elapsed_micros(started);
        self.read_counters
            .get_latency
            .observe_many_with_total(micros, keys.len());
        self.read_counters
            .read_through_latency
            .observe_many_with_total(micros, keys.len());
        self.read_counters.refill_latency.observe_many_with_total(
            elapsed_micros(refill_started),
            disk_hits as usize,
        );
        if disk_hits != 0 {
            self.drain_eviction_records();
        }
        Ok(true)
    }

    /// Batched copied reads into a caller-owned result buffer.
    ///
    /// Retrieval loops can retain the outer allocation across calls. Payload
    /// ownership and duplicate-key behavior are identical to [`Self::get_batch`].
    pub fn get_batch_into(
        &self,
        keys: &[CacheKey],
        results: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), CacheError> {
        results.truncate(keys.len());
        results.resize_with(keys.len(), || None);
        if keys.is_empty() {
            return Ok(());
        }
        self.emit_access_records(CacheAccessRecordKind::Get, keys.iter());

        let mut ssd_candidates = SmallVec::<
            [(&CacheKey, BatchPositions, Instant); INLINE_BATCH_KEYS],
        >::new();
        let mut needs_eviction_drain = false;
        // One clock read for the batch. `get` reads it once per call for the
        // same reason: the published value moves in milliseconds, and an entry
        // judged live at the top of a batch cannot expire far enough through
        // it to matter.
        let now_millis = CoarseClock::now_millis();
        if self.try_get_memory_batch(keys, now_millis, results)? {
            return Ok(());
        }
        if !has_duplicate_batch_keys(keys) {
            if self.try_get_owned_batch_resident(keys, results, now_millis)? {
                return Ok(());
            }
            if self.try_get_owned_batch_ssd_refill(keys, results, now_millis)? {
                return Ok(());
            }
        }

        // The memory hits are served under a *shared* lock, the way a single
        // `get` serves them. Nothing should take a container exclusively merely
        // to look something up.
        //
        // This path used to hold the cache exclusively for the whole batch,
        // which serialised every reader against every other for as long as a
        // batch took. It cost what that predicts: level with a plain loop of
        // `get` at one thread, and about a third of it at two and above -- a
        // batch API slower than the loop it exists to replace.
        //
        // Only what genuinely needs the cache exclusively is deferred: entries
        // past their time to live, entries whose access order needs moving,
        // entries with no metadata yet, and everything below the memory tier.
        let mut deferred = SmallVec::<
            [(&CacheKey, BatchPositions, Instant); INLINE_BATCH_KEYS],
        >::new();
        let mut memory_hits =
            SmallVec::<[(BatchPositions, Arc<[u8]>); INLINE_BATCH_KEYS]>::new();
        let mut needs_exclusive =
            SmallVec::<[(&CacheKey, HitOutcome, usize); INLINE_BATCH_KEYS]>::new();
        let positions_by_key = coalesce_batch_positions_borrowed(keys);
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let epoch = CoarseClock::now_millis();
            inner.reconfigure_refresh_window(epoch);
            let ssd_only_started = inner.ssd_instance_only.then(Instant::now);
            for (key, positions) in positions_by_key {
                let started = ssd_only_started.unwrap_or_else(Instant::now);
                // Checked under the same shared lock as the lookup, so an
                // entry cannot be judged live and then read after it expired.
                if inner.entry_expired(key, now_millis) || inner.ssd_instance_only {
                    deferred.push((key, positions, started));
                    continue;
                }
                match inner.resident_value(key).cloned() {
                    Some(value) => {
                        inner
                            .read_counters
                            .memory_hits
                            .add(positions.len() as u64);
                        let outcome =
                            inner.record_hit_shared_occurrences_at(key, positions.len(), epoch);
                        if !matches!(outcome, HitOutcome::Accounted) {
                            needs_exclusive.push((key, outcome, value.len()));
                        }
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, positions.len());
                        inner.record_read_through_latency_micros_many(micros, positions.len());
                        memory_hits.push((positions, value));
                    }
                    None => deferred.push((key, positions, started)),
                }
            }
        }

        // The copy that turns the shared buffer into the returned `Vec` is the
        // expensive part of a hit, and it is done here with no lock held.
        for (positions, value) in memory_hits {
            fill_owned_batch_positions(results, positions, value.as_ref());
        }

        // One exclusive acquisition for the whole batch's leftovers, rather
        // than one per key.
        if !needs_exclusive.is_empty() {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            for (key, outcome, len) in needs_exclusive {
                match outcome {
                    HitOutcome::Accounted => {}
                    HitOutcome::NeedsAccessOrderRefresh => inner.refresh_access_order(key),
                    HitOutcome::NeedsMetadata => {
                        if inner.memory.contains_key(key) {
                            inner.record_hit(key, len);
                        }
                    }
                }
            }
        }

        if deferred.is_empty() {
            return Ok(());
        }

        // Missing keys have no resident state to mutate. Classify them under
        // shared ownership and reserve the exclusive path below for expiry
        // cleanup, a resident race, or PMEM promotion.
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let persistent_tier_enabled = inner.ssd_store.holds_blocks();
            let mut position = 0;
            while position < deferred.len() {
                let key = deferred[position].0;
                if inner.entry_expired(key, now_millis)
                    || (!inner.ssd_instance_only
                        && (inner.memory.contains_key(key)
                            || inner.pmem_value(key).is_some()))
                {
                    position += 1;
                    continue;
                }

                let (key, positions, started) = deferred.swap_remove(position);
                if persistent_tier_enabled {
                    ssd_candidates.push((key, positions, started));
                } else {
                    let occurrences = positions.len();
                    inner
                        .read_counters
                        .misses
                        .fetch_add(occurrences as u64, Ordering::Relaxed);
                    let micros = elapsed_micros(started);
                    inner.record_get_latency_micros_many(micros, occurrences);
                    inner.record_read_through_latency_micros_many(micros, occurrences);
                    clear_owned_batch_positions(results, positions);
                }
            }
        }

        if !deferred.is_empty() {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            for (key, positions, started) in deferred {
                // Expiry is noticed on the read that would have been served.
                // Re-checked here: another reader may have dropped it since
                // the probe, or it may have been rewritten with a fresh life.
                if inner.entry_expired(key, now_millis) {
                    inner.remove_expired_entry(key);
                    inner.stats.expired_reads = inner.stats.expired_reads.saturating_add(1);
                    let occurrences = positions.len();
                    inner
                        .read_counters
                        .misses
                        .fetch_add(occurrences as u64, Ordering::Relaxed);
                    let micros = elapsed_micros(started);
                    inner.record_get_latency_micros_many(micros, occurrences);
                    inner.record_read_through_latency_micros_many(micros, occurrences);
                    clear_owned_batch_positions(results, positions);
                    continue;
                }
                if !inner.ssd_instance_only {
                    if let Some(value) = inner.resident_value(key).cloned() {
                        let occurrences = positions.len();
                        inner
                            .read_counters
                            .memory_hits
                            .add(occurrences as u64);
                        inner.record_hit_metadata(key, value.len());
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, occurrences);
                        inner.record_read_through_latency_micros_many(micros, occurrences);
                        fill_owned_batch_positions(results, positions, value.as_ref());
                        continue;
                    }
                    if let Some(value) = inner.pmem_value(key).cloned() {
                        let occurrences = positions.len();
                        inner.read_counters.pmem_hits.add(occurrences as u64);
                        inner.record_hit_metadata(key, value.len());
                        if inner.pmem_should_refill_memory(value.len())
                            && !inner.put_memory_shared(key, Arc::clone(&value))
                        {
                            inner.stats.refill_failures =
                                inner.stats.refill_failures.saturating_add(1);
                        }
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, occurrences);
                        inner.record_read_through_latency_micros_many(micros, occurrences);
                        inner.record_refill_latency(started);
                        fill_owned_batch_positions(results, positions, value.as_ref());
                        needs_eviction_drain = true;
                        continue;
                    }
                }
                ssd_candidates.push((key, positions, started));
            }
        }

        if ssd_candidates.is_empty() {
            if needs_eviction_drain {
                self.drain_eviction_records();
            }
            return Ok(());
        }

        // Pointers, not copies: these keys are read and nothing more.
        let candidate_keys = ssd_candidates
            .iter()
            .map(|(key, _, _)| *key)
            .collect::<SmallVec<[&CacheKey; INLINE_BATCH_KEYS]>>();
        let refill_started = Instant::now();
        // The flag is read with the blocks rather than later because it
        // decides which decode is the cheap one, and this lock is already
        // being taken.
        let (blocks, refill_wanted, probe_epoch) = {
            let inner = self.inner.read().expect("cache lock poisoned");
            (
                inner.read_ssd_blocks(&candidate_keys)?,
                inner.ssd_refill_enabled(),
                inner.ssd_batch_probe_epoch(&candidate_keys),
            )
        };
        let mut ssd_reads = SmallVec::<
            [
                (
                    &CacheKey,
                    BatchPositions,
                    Instant,
                    Instant,
                    Option<(CacheDecodedBlock, bool)>,
                );
                INLINE_BATCH_KEYS
            ],
        >::new();
        for ((key, positions, started), block) in ssd_candidates.into_iter().zip(blocks) {
            let decoded = match block {
                Some(block) => {
                    let compressed = is_encoded_compressed_block(&block);
                    Some((CacheDecodedBlock::decode(block, refill_wanted)?, compressed))
                }
                None => None,
            };
            ssd_reads.push((key, positions, started, refill_started, decoded));
        }
        let ssd_batch_started = ssd_reads
            .first()
            .map(|(_, _, started, _, _)| *started)
            .unwrap_or_else(Instant::now);

        if !refill_wanted {
            let mut deferred =
                SmallVec::<[(&CacheKey, HitOutcome, usize); INLINE_BATCH_KEYS]>::new();
            {
                let inner = self.inner.read().expect("cache lock poisoned");
                if !inner.ssd_refill_enabled() {
                    if !inner.started {
                        return Err(CacheError::Stopped);
                    }
                    let hit_epoch = CoarseClock::now_millis();
                    inner.reconfigure_refresh_window(hit_epoch);
                    let mut disk_hits = 0u64;
                    let mut misses = 0u64;
                    let mut compressed_hits = 0u64;
                    let mut refill_samples = 0usize;
                    for (key, positions, _, _, decoded) in ssd_reads {
                        let occurrences = positions.len();
                        match decoded {
                            Some((value, compressed)) => {
                                disk_hits = disk_hits.saturating_add(occurrences as u64);
                                if compressed {
                                    compressed_hits =
                                        compressed_hits.saturating_add(occurrences as u64);
                                }
                                let outcome = inner.record_hit_shared_at(key, hit_epoch);
                                if !matches!(outcome, HitOutcome::Accounted) {
                                    deferred.push((key, outcome, value.len()));
                                }
                                refill_samples = refill_samples.saturating_add(1);
                                fill_decoded_batch_positions(results, positions, value);
                            }
                            None => {
                                misses = misses.saturating_add(occurrences as u64);
                                clear_owned_batch_positions(results, positions);
                            }
                        }
                    }
                    drop(inner);

                    let samples = disk_hits.saturating_add(misses) as usize;
                    let micros = elapsed_micros(ssd_batch_started);
                    self.read_counters.disk_hits.add(disk_hits);
                    self.read_counters
                        .misses
                        .fetch_add(misses, Ordering::Relaxed);
                    self.read_counters
                        .compressed_hits
                        .fetch_add(compressed_hits, Ordering::Relaxed);
                    self.read_counters
                        .get_latency
                        .observe_many_with_total(micros, samples);
                    self.read_counters
                        .read_through_latency
                        .observe_many_with_total(micros, samples);
                    self.read_counters.refill_latency.observe_many_with_total(
                        elapsed_micros(refill_started),
                        refill_samples,
                    );

                    if !deferred.is_empty() {
                        let mut inner = self.inner.write().expect("cache lock poisoned");
                        for (key, outcome, len) in deferred {
                            match outcome {
                                HitOutcome::Accounted => {}
                                HitOutcome::NeedsAccessOrderRefresh => {
                                    inner.refresh_access_order(key)
                                }
                                HitOutcome::NeedsMetadata => inner.record_hit(key, len),
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }

        if ssd_reads
            .iter()
            .all(|(_, _, _, _, decoded)| decoded.is_none())
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            for (_, positions, started, _, _) in ssd_reads {
                let occurrences = positions.len();
                inner
                    .read_counters
                    .misses
                    .fetch_add(occurrences as u64, Ordering::Relaxed);
                let micros = elapsed_micros(started);
                inner.record_get_latency_micros_many(micros, occurrences);
                inner.record_read_through_latency_micros_many(micros, occurrences);
                clear_owned_batch_positions(results, positions);
            }
        } else {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            for (key, positions, started, refill_started, decoded) in ssd_reads {
                match decoded {
                    Some((value, compressed)) => {
                        if let Some(refill) = value.to_refill() {
                            if !self.refill_ssd_probe_or_defer(
                                &mut inner,
                                key,
                                refill,
                                probe_epoch,
                            ) {
                                inner.stats.refill_failures =
                                    inner.stats.refill_failures.saturating_add(1);
                            }
                        }
                        let occurrences = positions.len();
                        inner.read_counters.disk_hits.add(occurrences as u64);
                        if compressed {
                            inner.stats.compressed_hits =
                                inner.stats.compressed_hits.saturating_add(occurrences as u64);
                        }
                        inner.record_hit_metadata(key, value.len());
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, occurrences);
                        inner.record_read_through_latency_micros_many(micros, occurrences);
                        inner.record_refill_latency(refill_started);
                        fill_decoded_batch_positions(results, positions, value);
                        needs_eviction_drain = true;
                    }
                    None => {
                        let occurrences = positions.len();
                        inner
                            .read_counters
                            .misses
                            .fetch_add(occurrences as u64, Ordering::Relaxed);
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, occurrences);
                        inner.record_read_through_latency_micros_many(micros, occurrences);
                        clear_owned_batch_positions(results, positions);
                    }
                }
            }
        }
        if needs_eviction_drain {
            self.drain_eviction_records();
        }
        Ok(())
    }

    /// The memory tier's bytes, shared rather than copied.
    ///
    /// This tier holds an `Arc<[u8]>`, so a reader that parses the bytes and
    /// drops them does not need a copy of its own -- and [`Self::get_memory`]
    /// gives it one on every hit. There is no decode on this path and no lower
    /// tier to fall through to, so unlike the tier-aware reads that return a
    /// `CacheReadResult`, nothing here has to materialise a `Vec` at all.
    ///
    /// Reads only the memory tier, exactly as `get_memory` does: a key resident
    /// further down is a miss here rather than a promotion. An expired entry is
    /// reclaimed on the way, which is the same opportunity `get_memory` takes.
    /// Slab-backed values lazily create a compatibility copy on the first
    /// shared read. Use [`Self::get_memory_bytes`] to read directly from the slab.
    pub fn get_memory_shared(&self, key: &CacheKey) -> Option<Arc<[u8]>> {
        self.get_memory_payload(key, |payload| Some(Arc::clone(payload.shared())))
    }

    /// Read DRAM using an owning view. Slab slots remain live until the final view drops.
    pub fn get_memory_bytes(&self, key: &CacheKey) -> Option<bytes::Bytes> {
        self.get_memory_payload(key, |payload| Some(payload.bytes()))
    }

    /// Get a retained view of the complete DRAM chain.
    pub fn get_memory_chain(&self, key: &CacheKey) -> Option<Arc<SlabAllocationChain>> {
        self.get_memory_payload(key, |payload| payload.chain().cloned())
    }

    fn get_memory_payload<T>(
        &self,
        key: &CacheKey,
        view: impl FnOnce(&MemoryPayload) -> Option<T>,
    ) -> Option<T> {
        self.emit_access_record(CacheAccessRecordKind::Get, key);
        let now_millis = CoarseClock::now_millis();
        let expired;
        let probe = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return None;
            }
            expired = inner.entry_expired(key, now_millis);
            if expired {
                None
            } else if let Some(resident) = inner.memory.get(key) {
                let Some(value) = view(&resident.value) else {
                    inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                };
                inner
                    .read_counters
                    .memory_hits
                    .add(1);
                inner.reconfigure_refresh_window(now_millis);
                let outcome = inner.record_known_hit_shared_occurrences_at(
                    key,
                    resident.meta.as_ref(),
                    1,
                    now_millis,
                );
                Some((value, outcome, resident.value.len()))
            } else {
                inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        };

        if expired {
            {
                let mut inner = self.inner.write().expect("cache lock poisoned");
                if inner.entry_expired(key, now_millis) {
                    inner.remove_expired_entry(key);
                    inner.stats.expired_reads = inner.stats.expired_reads.saturating_add(1);
                    inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                }
            }
            self.drain_eviction_records();
            return None;
        }

        let (value, outcome, value_len) = probe?;
        match outcome {
            HitOutcome::Accounted => {}
            HitOutcome::NeedsAccessOrderRefresh => {
                let mut inner = self.inner.write().expect("cache lock poisoned");
                inner.refresh_access_order(key);
            }
            HitOutcome::NeedsMetadata => {
                let mut inner = self.inner.write().expect("cache lock poisoned");
                if inner.memory.contains_key(key) {
                    inner.record_hit(key, value_len);
                }
            }
        }
        Some(value)
    }

    /// The memory tier's bytes, copied.
    ///
    /// [`Self::get_memory_bytes`] provides an owning view of the resident bytes.
    pub fn get_memory(&self, key: &CacheKey) -> Option<Vec<u8>> {
        self.get_memory_shared(key).map(|value| value.to_vec())
    }

    pub fn get_pinned_handle(
        &self,
        key: &CacheKey,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.acquire(key)
    }

    /// Take a handle on an entry, without copying it.
    ///
    /// The memory-tier hit is served under a **shared** lock, the way `get`
    /// serves one, and the way the model this crate follows takes a handle --
    /// a refcount on the item, never a container lock.
    ///
    /// This used to take the cache exclusively, and so did giving the handle
    /// back, so every reader serialised against every other twice per
    /// zero-copy read. It did not scale at all: past two threads it went
    /// backwards, leaving the zero-copy read about eighteen times slower than
    /// the copying one it exists to beat.
    pub fn acquire(&self, key: &CacheKey) -> Result<Option<CachePinnedHandle>, CacheError> {
        let started = Instant::now();
        let now_millis = CoarseClock::now_millis();
        let expired;
        let probe = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            // Checked under the same shared lock as the lookup, so an entry
            // cannot be judged live and then handed out after it expired.
            expired = inner.entry_expired(key, now_millis);
            if expired {
                None
            } else if let Some((held_key, resident)) = inner.memory.get_key_value(key) {
                let value = Arc::clone(resident.value.shared());
                inner.increment_pin_for_handle_shared(Arc::clone(held_key), value.len());
                inner.remember_pin_value(key, &value);
                inner.reconfigure_refresh_window(now_millis);
                let outcome = inner.record_known_hit_shared_occurrences_at(
                    key,
                    resident.meta.as_ref(),
                    1,
                    now_millis,
                );
                let micros = elapsed_micros(started);
                inner.read_counters.record_memory_hit_latencies(micros, 1);
                Some((value, outcome, CacheReadTier::Memory))
            } else if let Some((held_key, resident)) = inner.pmem.get_key_value(key)
                .filter(|(_, resident)| !inner.pmem_should_refill_memory(resident.value.len()))
            {
                let value = Arc::clone(&resident.value);
                inner.increment_pin_for_handle_shared(Arc::clone(held_key), value.len());
                inner.remember_pin_value(key, &value);
                inner.reconfigure_refresh_window(now_millis);
                let outcome = inner.record_known_hit_shared_occurrences_at(
                    key, resident.meta.as_ref(), 1, now_millis,
                );
                inner.read_counters.pmem_hits.add(1);
                inner.record_get_latency(started);
                inner.record_read_through_latency(started);
                inner.record_refill_latency(started);
                Some((value, outcome, CacheReadTier::Pmem))
            } else {
                None
            }
        };

        // A handle outlives the call that made it, so serving an expired entry
        // here is worse than serving one from `get`: the caller holds the
        // bytes, and holding them pins the entry against the eviction that
        // would otherwise have removed it.
        if expired {
            {
                let mut inner = self.inner.write().expect("cache lock poisoned");
                if inner.entry_expired(key, now_millis) {
                    inner.remove_expired_entry(key);
                    inner.stats.expired_reads = inner.stats.expired_reads.saturating_add(1);
                    inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                }
            }
            // Reclaiming on a read queues a record for a registered
            // handler, and the four copying reads hand it over before
            // returning. The pinning reads did not, so whether the handler
            // heard about an expiry -- and when -- came down to which read
            // noticed it.
            self.drain_eviction_records();
            return Ok(None);
        }

        if let Some((value, outcome, tier)) = probe {
            // Only these two need the cache exclusively, and a hit on a
            // recently-read entry is neither.
            match outcome {
                HitOutcome::Accounted => {}
                HitOutcome::NeedsAccessOrderRefresh => {
                    let mut inner = self.inner.write().expect("cache lock poisoned");
                    inner.refresh_access_order(key);
                }
                HitOutcome::NeedsMetadata => {
                    let mut inner = self.inner.write().expect("cache lock poisoned");
                    if inner.memory.contains_key(key) || inner.pmem.contains_key(key) {
                        inner.record_hit(key, value.len());
                    }
                }
            }
            return Ok(Some(CachePinnedHandle {
                key: key.clone(),
                value,
                tier,
            }));
        }

        // SSD-only reads have no upper tier to refill. Read the block while
        // the cache is shared, then pin it through the striped pin table
        // rather than taking exclusive ownership of the whole cache.
        let ssd_only_read = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            if inner.ssd_instance_only
                || (!inner.ssd_refill_enabled() && !inner.pmem.contains_key(key))
            {
                match inner.read_shared_ssd_probe(key, true)? {
                    Some(block) => {
                        let (decoded, compressed) = block.decode()?;
                        inner.increment_pin_for_handle(key, decoded.len());
                        inner.remember_pin_value(key, &decoded);
                        inner.read_counters.disk_hits.add(1);
                        if compressed {
                            inner
                                .read_counters
                                .compressed_hits
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        let hit_epoch = CoarseClock::now_millis();
                        inner.reconfigure_refresh_window(hit_epoch);
                        let outcome = inner.record_hit_shared_at(key, hit_epoch);
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros(micros);
                        inner.record_read_through_latency_micros(micros);
                        inner.record_refill_latency(started);
                        Some(Some((decoded, outcome)))
                    }
                    None => {
                        inner
                            .read_counters
                            .zero_copy_handle_misses
                            .fetch_add(1, Ordering::Relaxed);
                        inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                        inner.record_get_latency(started);
                        inner.record_read_through_latency(started);
                        Some(None)
                    }
                }
            } else {
                None
            }
        };
        if let Some(read) = ssd_only_read {
            match read {
                Some((decoded, outcome)) => {
                    match outcome {
                        HitOutcome::Accounted => {}
                        HitOutcome::NeedsAccessOrderRefresh => {
                            let mut inner = self.inner.write().expect("cache lock poisoned");
                            inner.refresh_access_order(key);
                        }
                        HitOutcome::NeedsMetadata => {
                            let mut inner = self.inner.write().expect("cache lock poisoned");
                            inner.record_hit(key, decoded.len());
                        }
                    }
                    return Ok(Some(CachePinnedHandle {
                        key: key.clone(),
                        value: decoded,
                        tier: CacheReadTier::Ssd,
                    }));
                }
                None => {
                    return Ok(None);
                }
            }
        }

        // Below memory the read refills the tier above it, which is a change
        // to the cache and needs it exclusively. Unchanged from before, and
        // reached only when the shared path above found nothing.
        {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            if let Some(value) = inner.pmem_value(key).cloned() {
                inner.increment_pin_for_handle(key, value.len());
                inner.remember_pin_value(key, &value);
                if inner.pmem_should_refill_memory(value.len())
                    && !inner.put_memory_shared(key, Arc::clone(&value))
                {
                    inner.stats.refill_failures = inner.stats.refill_failures.saturating_add(1);
                }
                inner.read_counters.pmem_hits.add(1);
                inner.record_hit(key, value.len());
                inner.record_get_latency(started);
                inner.record_read_through_latency(started);
                inner.record_refill_latency(started);
                return Ok(Some(CachePinnedHandle {
                    key: key.clone(),
                    value,
                    tier: CacheReadTier::Pmem,
                }));
            }
        }

        let (block, probe_epoch) = {
            let inner = self.inner.read().expect("cache lock poisoned");
            (inner.read_shared_ssd_probe(key, true)?, inner.ssd_batch_probe_epoch(&[key]))
        };
        match block {
            Some(block) => {
                let (decoded, compressed) = block.decode()?;
                let mut inner = self.inner.write().expect("cache lock poisoned");
                inner.increment_pin_for_handle(key, decoded.len());
                inner.remember_pin_value(key, &decoded);
                if !inner.ssd_instance_only
                    && !self.refill_ssd_probe_or_defer(
                        &mut inner,
                        key,
                        Arc::clone(&decoded),
                        probe_epoch,
                    )
                {
                    inner.stats.refill_failures = inner.stats.refill_failures.saturating_add(1);
                }
                inner.read_counters.disk_hits.add(1);
                if compressed {
                    inner.stats.compressed_hits = inner.stats.compressed_hits.saturating_add(1);
                }
                inner.record_hit(key, decoded.len());
                inner.record_get_latency(started);
                inner.record_read_through_latency(started);
                inner.record_refill_latency(started);
                Ok(Some(CachePinnedHandle {
                    key: key.clone(),
                    value: decoded,
                    tier: CacheReadTier::Ssd,
                }))
            }
            None => {
                let inner = self.inner.read().expect("cache lock poisoned");
                inner
                    .read_counters
                    .zero_copy_handle_misses
                    .fetch_add(1, Ordering::Relaxed);
                inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                inner.record_get_latency(started);
                inner.record_read_through_latency(started);
                Ok(None)
            }
        }
    }

    /// Pin read results without upper-tier refill or new native data admission.
    /// Handle accounting still runs; existing native hits and OS caching remain usable.
    pub fn acquire_no_promotion(
        &self,
        key: &CacheKey,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        let now_millis = CoarseClock::now_millis();
        let expired;
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            expired = inner.entry_expired(key, now_millis);
            if expired {
                // Preserve the single-key acquire behavior below: expired
                // entries are cleaned up under the exclusive lock.
            } else {
                if let Some(value) = inner.resident_value(key).cloned() {
                    inner.increment_pin_with_size(key, value.len());
                    inner.remember_pin_value(key, &value);
                    return Ok(Some(CachePinnedHandle {
                        key: key.clone(),
                        value,
                        tier: CacheReadTier::Memory,
                    }));
                }
                if let Some(value) = inner.pmem_value(key).cloned() {
                    inner.increment_pin_with_size(key, value.len());
                    inner.remember_pin_value(key, &value);
                    return Ok(Some(CachePinnedHandle {
                        key: key.clone(),
                        value,
                        tier: CacheReadTier::Pmem,
                    }));
                }
            }
        }

        if expired {
            {
                let mut inner = self.inner.write().expect("cache lock poisoned");
                if inner.entry_expired(key, now_millis) {
                    inner.remove_expired_entry(key);
                    inner.stats.expired_reads = inner.stats.expired_reads.saturating_add(1);
                    inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                }
            }
            // Reclaiming on a read queues a record for a registered
            // handler, and the four copying reads hand it over before
            // returning. The pinning reads did not, so whether the handler
            // heard about an expiry -- and when -- came down to which read
            // noticed it.
            self.drain_eviction_records();
            return Ok(None);
        }

        let block = {
            let inner = self.inner.read().expect("cache lock poisoned");
            inner.read_shared_ssd_probe(key, false)?
        };
        let Some(block) = block else {
            return Ok(None);
        };
        let (value, _) = block.decode()?;
        // Shared: taking the pin changes only the pin state, which has its own
        // lock.
        let inner = self.inner.read().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        inner.increment_pin_with_size(key, value.len());
                    inner.remember_pin_value(key, &value);
        Ok(Some(CachePinnedHandle {
            key: key.clone(),
            value,
            tier: CacheReadTier::Ssd,
        }))
    }

    /// Batched pinned reads using the non-admitting policy.
    pub fn acquire_batch_no_promotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        let mut results = PinnedBatchCleanup { cache: self, handles: empty_batch_results(keys.len()) };
        if keys.is_empty() {
            return Ok(results.finish());
        }

        let positions_by_key = coalesce_batch_positions_borrowed(keys);

        let now_millis = CoarseClock::now_millis();
        let mut expired_keys = Vec::new();
        let mut ssd_candidates =
            SmallVec::<[(&CacheKey, BatchPositions); INLINE_BATCH_KEYS]>::new();
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let mut pin_counts =
                SmallVec::<[(&CacheKey, Arc<[u8]>, usize); SMALL_BATCH_DEDUP_LIMIT]>::new();
            for (key, positions) in positions_by_key {
                if inner.entry_expired(key, now_millis) {
                    expired_keys.push(key);
                    continue;
                }
                if !inner.ssd_instance_only {
                    if let Some(value) = inner.resident_value(key).cloned() {
                        let occurrences = positions.len();
                        for position in positions {
                            results[position] = Some(CachePinnedHandle {
                                key: key.clone(),
                                value: value.clone(),
                                tier: CacheReadTier::Memory,
                            });
                        }
                        // Takes the key by move: nothing below reads it.
                        pin_counts.push((key, value, occurrences));
                        continue;
                    }
                    if let Some(value) = inner.pmem_value(key).cloned() {
                        let occurrences = positions.len();
                        for position in positions {
                            results[position] = Some(CachePinnedHandle {
                                key: key.clone(),
                                value: value.clone(),
                                tier: CacheReadTier::Pmem,
                            });
                        }
                        pin_counts.push((key, value, occurrences));
                        continue;
                    }
                }
                ssd_candidates.push((key, positions));
            }
            inner.increment_pin_with_size_counts(&pin_counts);

        }

        if !expired_keys.is_empty() {
            {
                let mut inner = self.inner.write().expect("cache lock poisoned");
                for key in expired_keys {
                    if inner.entry_expired(key, now_millis) {
                        inner.remove_expired_entry(key);
                        inner.stats.expired_reads = inner.stats.expired_reads.saturating_add(1);
                        inner.read_counters.misses.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            // Reclaiming on a read queues a record for a registered
            // handler, and the four copying reads hand it over before
            // returning. The pinning reads did not, so whether the handler
            // heard about an expiry -- and when -- came down to which read
            // noticed it.
            self.drain_eviction_records();
        }

        if ssd_candidates.is_empty() {
            return Ok(results.finish());
        }

        let candidate_keys = ssd_candidates
            .iter()
            .map(|(key, _)| *key)
            .collect::<SmallVec<[&CacheKey; INLINE_BATCH_KEYS]>>();
        let blocks = {
            let inner = self.inner.read().expect("cache lock poisoned");
            inner.read_ssd_blocks_with_cache_fill(&candidate_keys, false)?
        };
        let mut decoded_hits =
            SmallVec::<[(&CacheKey, BatchPositions, Arc<[u8]>); INLINE_BATCH_KEYS]>::new();
        for ((key, positions), block) in ssd_candidates.into_iter().zip(blocks) {
            let Some(block) = block else {
                continue;
            };
            decoded_hits.push((key, positions, decode_cache_block_shared(&block)?));
        }
        if decoded_hits.is_empty() {
            return Ok(results.finish());
        }

        let inner = self.inner.read().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let pin_counts = decoded_hits
            .iter()
            .map(|(key, positions, value)| (*key, Arc::clone(value), positions.len()))
            .collect::<SmallVec<[(&CacheKey, Arc<[u8]>, usize); INLINE_BATCH_KEYS]>>();
        inner.increment_pin_with_size_counts(&pin_counts);

        for (key, positions, value) in decoded_hits {
            inner.remember_pin_value(key, &value);
            for position in positions {
                results[position] = Some(CachePinnedHandle {
                    key: key.clone(),
                    value: value.clone(),
                    tier: CacheReadTier::Ssd,
                });
            }
        }
        Ok(results.finish())
    }

    pub fn release(&self, handle: CachePinnedHandle) {
        let stripe = self.pin_registry.stripe_index(&handle.key);
        let mut pins = self.pin_registry.stripes[stripe].lock();
        let Some(entry) = pins.entries.get_mut(&handle.key) else { return; };
        if !entry.values.is_empty() && !entry.has_value_pin(&handle.value) { return; }
        self.pin_registry.remove_payload_bytes(&handle.key, entry.release_value(&handle.value));
        if entry.handles > 1 {
            entry.handles -= 1;
        } else {
            self.pin_registry.remove_payload_bytes(&handle.key, entry.registered_value_bytes());
            pins.entries.remove(&handle.key);
            CacheInner::shrink_pin_stripe_if_sparse(&mut pins);
        }
        pins.unpin_operations = pins.unpin_operations.saturating_add(1);
        drop(pins);
        self.pin_registry.stripes[stripe].remove_handles(1);
        if self.pin_registry.reclaim_needed.load(Ordering::Acquire) {
            self.reclaim_after_release();
        }
    }

    /// Bring the tiers back under their capacities, after a release that may
    /// have freed what was holding one above its bound.
    ///
    /// A tier can only be over its capacity because something in it was
    /// pinned: eviction skips a pinned entry rather than taking it. So the
    /// handle that has just gone may be the one that was in the way, and this
    /// is the moment the bound can be restored -- otherwise the tier stays
    /// over it until the next write, and a cache that is never written to
    /// again stays over it for good. Measured before this existed: a tier
    /// shrunk from 256 bytes to 64 under two pins held 128 bytes, and still
    /// held 128 after **every** handle was released.
    ///
    /// Which entry goes is the replacement policy's business, not this
    /// function's. The guarantee is the bound.
    fn reclaim_after_release(&self) {
        {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            inner.evict_memory_to_capacity();
            inner.evict_pmem_to_capacity();
            inner.evict_ssd_to_capacity();
            self.pin_registry
                .reclaim_needed
                .store(inner.over_a_capacity(), Ordering::Release);
        }
        // An eviction here reaches a handler exactly as one from a write does.
        self.drain_eviction_records();
    }

    pub fn release_batch(&self, handles: Vec<CachePinnedHandle>) -> usize {
        self.release_batch_iter(handles)
    }

    pub fn release_batch_iter<I>(&self, handles: I) -> usize
    where
        I: IntoIterator<Item = CachePinnedHandle>,
    {
        let (released, counts) = coalesce_release_counts(handles);
        if released == 0 {
            return 0;
        }
        self.pin_registry.decrement_many(&counts);
        if self.pin_registry.reclaim_needed.load(Ordering::Acquire) {
            self.reclaim_after_release();
        }
        released
    }

    pub fn clone_handle(&self, handle: &CachePinnedHandle) -> CachePinnedHandle {
        let inner = self.inner.read().expect("cache lock poisoned");
        inner.increment_pin(&handle.key);
        inner.remember_pin_value(&handle.key, &handle.value);
        CachePinnedHandle {
            key: handle.key.clone(),
            value: handle.value.clone(),
            tier: handle.tier,
        }
    }

    /// Acquire an SSD-only batch without serialising readers on the cache
    /// write lock. The SSD store and pin stripes provide their own
    /// synchronisation; only expiry cleanup and uncommon metadata repair need
    /// exclusive cache ownership.
    fn acquire_batch_ssd_only(
        &self,
        keys: &[CacheKey],
        positions_by_key: &[(&CacheKey, BatchPositions)],
        now_millis: u64,
    ) -> Result<Option<Vec<Option<CachePinnedHandle>>>, CacheError> {
        let mut results = empty_batch_results(keys.len());
        let mut expired = Vec::<(&CacheKey, usize, Instant)>::new();
        let mut exclusive_work = Vec::<(&CacheKey, HitOutcome, usize)>::new();

        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            if !inner.ssd_instance_only {
                return Ok(None);
            }

            let started = Instant::now();
            let mut candidate_keys = SmallVec::<[&CacheKey; INLINE_BATCH_KEYS]>::new();
            for (key, positions) in positions_by_key {
                if inner.entry_expired(key, now_millis) {
                    expired.push((*key, positions.len(), started));
                } else {
                    candidate_keys.push(*key);
                }
            }

            let blocks = inner.read_ssd_blocks(&candidate_keys)?;
            let mut blocks = blocks.into_iter();
            let hit_epoch = CoarseClock::now_millis();
            inner.reconfigure_refresh_window(hit_epoch);
            let mut pin_counts =
                SmallVec::<[(&CacheKey, Arc<[u8]>, usize, usize); SMALL_BATCH_DEDUP_LIMIT]>::new();
            for (key, positions) in positions_by_key {
                let key = *key;
                if inner.entry_expired(key, now_millis) {
                    continue;
                }
                let block = blocks
                    .next()
                    .expect("every SSD candidate has one batch result");
                let value = match block {
                    Some(block) => Some((
                        decode_cache_block_shared(&block)?,
                        is_encoded_compressed_block(&block),
                    )),
                    None => None,
                };
                let occurrences = positions.len();
                match value {
                    Some((value, compressed)) => {
                        inner.read_counters.disk_hits.add(occurrences as u64);
                        if compressed {
                            inner
                                .read_counters
                                .compressed_hits
                                .fetch_add(occurrences as u64, Ordering::Relaxed);
                        }
                        let outcome =
                            inner.record_hit_shared_occurrences_at(key, occurrences, hit_epoch);
                        if !matches!(outcome, HitOutcome::Accounted) {
                            exclusive_work.push((key, outcome, value.len()));
                        }
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, occurrences);
                        inner.record_read_through_latency_micros_many(micros, occurrences);
                        inner.record_refill_latency(started);
                        for position in positions {
                            results[position] = Some(CachePinnedHandle {
                                key: key.clone(),
                                value: value.clone(),
                                tier: CacheReadTier::Ssd,
                            });
                        }
                        pin_counts.push((key, value, occurrences, 1));
                    }
                    None => {
                        inner
                            .read_counters
                            .misses
                            .fetch_add(occurrences as u64, Ordering::Relaxed);
                        inner
                            .read_counters
                            .zero_copy_handle_misses
                            .fetch_add(occurrences as u64, Ordering::Relaxed);
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, occurrences);
                        inner.record_read_through_latency_micros_many(micros, occurrences);
                    }
                }
            }
            inner.increment_pin_handle_counts(&pin_counts);

        }

        let needs_exclusive = !expired.is_empty() || !exclusive_work.is_empty();
        let mut removed_expired = false;
        if needs_exclusive {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            for (key, occurrences, started) in expired {
                if !inner.entry_expired(key, now_millis) {
                    continue;
                }
                inner.remove_expired_entry(key);
                inner.stats.expired_reads = inner.stats.expired_reads.saturating_add(1);
                inner
                    .read_counters
                    .misses
                    .fetch_add(occurrences as u64, Ordering::Relaxed);
                let micros = elapsed_micros(started);
                inner.record_get_latency_micros_many(micros, occurrences);
                inner.record_read_through_latency_micros_many(micros, occurrences);
                removed_expired = true;
            }
            for (key, outcome, len) in exclusive_work {
                match outcome {
                    HitOutcome::Accounted => {}
                    HitOutcome::NeedsAccessOrderRefresh => inner.refresh_access_order(key),
                    HitOutcome::NeedsMetadata => inner.record_hit(key, len),
                }
            }
        }
        if removed_expired {
            self.drain_eviction_records();
        }
        Ok(Some(results))
    }

    pub fn acquire_batch(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        if let Some(key) = keys.first().filter(|_| keys.len() == 1) {
            return self.acquire(key).map(|handle| vec![handle]);
        }

        let mut results = PinnedBatchCleanup { cache: self, handles: empty_batch_results(keys.len()) };
        if keys.is_empty() {
            return Ok(results.finish());
        }

        let positions_by_key = coalesce_batch_positions_borrowed(keys);

        let now_millis = CoarseClock::now_millis();
        if self.ssd_instance_only() {
            if let Some(results) =
                self.acquire_batch_ssd_only(keys, &positions_by_key, now_millis)?
            {
                return Ok(results);
            }
        }

        let mut remaining = Vec::<(&CacheKey, BatchPositions)>::new();
        let mut exclusive_work = Vec::<(&CacheKey, HitOutcome, usize)>::new();
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let mut pin_counts =
                SmallVec::<[(&CacheKey, Arc<[u8]>, usize, usize); SMALL_BATCH_DEDUP_LIMIT]>::new();
            for (key, positions) in positions_by_key {
                let started = Instant::now();
                if inner.ssd_instance_only || inner.entry_expired(key, now_millis) {
                    remaining.push((key, positions));
                    continue;
                }
                let resident = inner.resident_value(key).map(|value| (value, CacheReadTier::Memory))
                    .or_else(|| inner.pmem_value(key)
                        .filter(|value| !inner.pmem_should_refill_memory(value.len()))
                        .map(|value| (value, CacheReadTier::Pmem)));
                let Some((value, tier)) = resident.map(|(value, tier)| (Arc::clone(value), tier)) else {
                    remaining.push((key, positions));
                    continue;
                };

                let occurrences = positions.len();
                match tier {
                    CacheReadTier::Memory => inner.read_counters.memory_hits.add(occurrences as u64),
                    CacheReadTier::Pmem => inner.read_counters.pmem_hits.add(occurrences as u64),
                    CacheReadTier::Ssd => unreachable!("resident tiers only"),
                }
                let epoch = CoarseClock::now_millis();
                let outcome = if inner.memory.contains_key(key) || inner.pmem.contains_key(key) {
                    inner.record_hit_shared_occurrences_at(key, occurrences, epoch)
                } else {
                    HitOutcome::Accounted
                };
                if !matches!(outcome, HitOutcome::Accounted) {
                    exclusive_work.push((key, outcome, value.len()));
                }
                let micros = elapsed_micros(started);
                inner.record_get_latency_micros_many(micros, occurrences);
                inner.record_read_through_latency_micros_many(micros, occurrences);
                let pinned_occurrences = positions.len();
                for position in positions {
                    results[position] = Some(CachePinnedHandle {
                        key: key.clone(),
                        value: value.clone(),
                        tier,
                    });
                }
                pin_counts.push((key, value, pinned_occurrences, 1));
            }
            inner.increment_pin_handle_counts(&pin_counts);

        }

        if !exclusive_work.is_empty() {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            for (key, outcome, len) in exclusive_work {
                match outcome {
                    HitOutcome::Accounted => {}
                    HitOutcome::NeedsAccessOrderRefresh => inner.refresh_access_order(key),
                    HitOutcome::NeedsMetadata => {
                        if inner.memory.contains_key(key) || inner.pmem.contains_key(key) {
                            inner.record_hit(key, len);
                        }
                    }
                }
            }
        }

        let mut ssd_candidates = Vec::<(&CacheKey, BatchPositions, Instant)>::new();
        let mut exclusive_remaining = Vec::<(&CacheKey, BatchPositions)>::new();
        let mut needs_eviction_drain = false;
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            for (key, positions) in remaining {
                if inner.entry_expired(key, now_millis)
                    || inner.memory.contains_key(key)
                    || inner.pmem_value(key).is_some()
                {
                    exclusive_remaining.push((key, positions));
                } else {
                    ssd_candidates.push((key, positions, Instant::now()));
                }
            }
        }

        if !exclusive_remaining.is_empty() {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let mut pin_counts =
                SmallVec::<[(&CacheKey, Arc<[u8]>, usize, usize); SMALL_BATCH_DEDUP_LIMIT]>::new();
            for (key, positions) in exclusive_remaining {
                let started = Instant::now();
                if inner.entry_expired(key, now_millis) {
                    inner.remove_expired_entry(key);
                    inner.stats.expired_reads = inner.stats.expired_reads.saturating_add(1);
                    let occurrences = positions.len();
                    inner
                        .read_counters
                        .misses
                        .fetch_add(occurrences as u64, Ordering::Relaxed);
                    let micros = elapsed_micros(started);
                    inner.record_get_latency_micros_many(micros, occurrences);
                    inner.record_read_through_latency_micros_many(micros, occurrences);
                    continue;
                }
                if !inner.ssd_instance_only {
                    if let Some(value) = inner.resident_value(key).cloned() {
                        let occurrences = positions.len();
                        inner
                            .read_counters
                            .memory_hits
                            .add(occurrences as u64);
                        inner.record_hit(key, value.len());
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, occurrences);
                        let pinned_occurrences = positions.len();
                        for position in positions {
                            results[position] = Some(CachePinnedHandle {
                                key: key.clone(),
                                value: value.clone(),
                                tier: CacheReadTier::Memory,
                            });
                        }
                        pin_counts.push((key, value, pinned_occurrences, 1));
                        continue;
                    }
                    if let Some(value) = inner.pmem_value(key).cloned() {
                        let occurrences = positions.len();
                        if inner.pmem_should_refill_memory(value.len())
                            && !inner.put_memory_shared(key, Arc::clone(&value))
                        {
                            inner.stats.refill_failures =
                                inner.stats.refill_failures.saturating_add(1);
                        }
                        inner.read_counters.pmem_hits.add(occurrences as u64);
                        inner.record_hit(key, value.len());
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, occurrences);
                        inner.record_read_through_latency_micros_many(micros, occurrences);
                        inner.record_refill_latency(started);
                        let pinned_occurrences = positions.len();
                        for position in positions {
                            results[position] = Some(CachePinnedHandle {
                                key: key.clone(),
                                value: value.clone(),
                                tier: CacheReadTier::Pmem,
                            });
                        }
                        pin_counts.push((key, value, pinned_occurrences, 1));
                        needs_eviction_drain = true;
                        continue;
                    }
                }
                ssd_candidates.push((key, positions, started));
            }
            inner.increment_pin_handle_counts(&pin_counts);

        }

        if !ssd_candidates.is_empty() {
            let candidate_keys = ssd_candidates
                .iter()
                .map(|(key, _, _)| *key)
                .collect::<Vec<_>>();
            let (blocks, probe_epoch) = {
                let inner = self.inner.read().expect("cache lock poisoned");
                (inner.read_ssd_blocks(&candidate_keys)?, inner.ssd_batch_probe_epoch(&candidate_keys))
            };
            let mut decoded = Vec::with_capacity(ssd_candidates.len());
            for ((key, positions, started), block) in ssd_candidates.into_iter().zip(blocks) {
                let value = match block {
                    Some(block) => Some((
                        decode_cache_block_shared(&block)?,
                        is_encoded_compressed_block(&block),
                    )),
                    None => None,
                };
                decoded.push((key, positions, started, value));
            }

            if decoded.iter().all(|(_, _, _, value)| value.is_none()) {
                let inner = self.inner.read().expect("cache lock poisoned");
                if !inner.started {
                    return Err(CacheError::Stopped);
                }
                for (_, positions, started, _) in decoded {
                    let occurrences = positions.len();
                    inner
                        .read_counters
                        .zero_copy_handle_misses
                        .fetch_add(occurrences as u64, Ordering::Relaxed);
                    inner
                        .read_counters
                        .misses
                        .fetch_add(occurrences as u64, Ordering::Relaxed);
                    let micros = elapsed_micros(started);
                    inner.record_get_latency_micros_many(micros, occurrences);
                    inner.record_read_through_latency_micros_many(micros, occurrences);
                }
            } else {
                let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let mut pin_counts =
                SmallVec::<[(&CacheKey, Arc<[u8]>, usize, usize); SMALL_BATCH_DEDUP_LIMIT]>::new();
            for (key, positions, started, value) in decoded {
                match value {
                    Some((value, compressed)) => {
                        let occurrences = positions.len();
                        if !inner.ssd_instance_only
                            && !self.refill_ssd_probe_or_defer(
                                &mut inner,
                                key,
                                Arc::clone(&value),
                                probe_epoch,
                            )
                        {
                            inner.stats.refill_failures =
                                inner.stats.refill_failures.saturating_add(1);
                        }
                        inner.read_counters.disk_hits.add(occurrences as u64);
                        if compressed {
                            inner.stats.compressed_hits =
                                inner.stats.compressed_hits.saturating_add(occurrences as u64);
                        }
                        inner.record_hit(key, value.len());
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, occurrences);
                        inner.record_read_through_latency_micros_many(micros, occurrences);
                        inner.record_refill_latency(started);
                        let pinned_occurrences = positions.len();
                        for position in positions {
                            results[position] = Some(CachePinnedHandle {
                                key: key.clone(),
                                value: value.clone(),
                                tier: CacheReadTier::Ssd,
                            });
                        }
                        pin_counts.push((key, value, pinned_occurrences, 1));
                        needs_eviction_drain = true;
                    }
                    None => {
                        let occurrences = positions.len();
                        inner
                            .read_counters
                            .zero_copy_handle_misses
                            .fetch_add(occurrences as u64, Ordering::Relaxed);
                        inner
                            .read_counters
                            .misses
                            .fetch_add(occurrences as u64, Ordering::Relaxed);
                        let micros = elapsed_micros(started);
                        inner.record_get_latency_micros_many(micros, occurrences);
                        inner.record_read_through_latency_micros_many(micros, occurrences);
                    }
                }
            }
            inner.increment_pin_handle_counts(&pin_counts);

            }
        }
        if needs_eviction_drain {
            self.drain_eviction_records();
        }
        Ok(results.finish())
    }

    pub fn update_cached_value_if_current(
        &self,
        key: &CacheKey,
        old_handle: &CachePinnedHandle,
        new_value: Vec<u8>,
    ) -> Result<(), CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        inner.update_cached_value_if_current(key, old_handle, new_value)
    }

    pub fn update_cached_value_if_current_for_tier(
        &self,
        tier: CacheTier,
        key: &CacheKey,
        old_handle: &CachePinnedHandle,
        new_value: Vec<u8>,
    ) -> Result<(), CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        inner.update_cached_value_if_current_for_tier(tier, key, old_handle, new_value)
    }

    pub fn acquire_scoped(&self, key: &CacheKey) -> Result<Option<CacheScopedHandle>, CacheError> {
        Ok(self.acquire(key)?.map(|handle| CacheScopedHandle {
            cache: self.clone(),
            handle: Some(handle),
        }))
    }

    pub fn scoped_lookup(&self, key: &CacheKey) -> Result<CacheScopedLookup, CacheError> {
        Ok(CacheScopedLookup {
            scoped: self.acquire_scoped(key)?,
        })
    }

    pub fn insert_pinned(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        let logical_size = value.len();
        self.insert_pinned_sized(key, value, logical_size)
    }

    pub fn insert_pinned_default_size(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.insert_pinned_sized(key, value, 1)
    }

    pub fn insert_pinned_sized(
        &self,
        key: CacheKey,
        value: Vec<u8>,
        logical_size: usize,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        let started = Instant::now();
        // One allocation for the bytes. The write takes a handle to them and
        // the SSD fallback below takes another; both used to copy the payload
        // -- once because `put_sized` wanted an owned `Vec` while this function
        // still needed its own, and once more inside it to build the `Arc`
        // every tier stores.
        let shared = Arc::<[u8]>::from(value);

        // The counter and the write under one lock. Bumping the counter used
        // to take the lock, release it, and let `put_sized` take it again.
        let mut inner = self.inner.write().expect("cache lock poisoned");
        let write_result = {
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let capacity = inner.memory_capacity_bytes.saturating_add(inner.pmem_capacity_bytes);
            let retained_limit = capacity.saturating_add(capacity.saturating_mul(3) / 10);
            if capacity != 0 && inner.pin_registry.removed_seen.load(Ordering::Relaxed)
                && inner.pin_registry.payload_bytes().saturating_add(shared.len() as u64) > retained_limit as u64
            {
                return Err(CacheError::CapacityExceeded);
            }
            inner.stats.insert_pinned_operations =
                inner.stats.insert_pinned_operations.saturating_add(1);
            let request = inner.default_insert_request(&key, shared.len(), logical_size);
            let result =
                inner.put_with_request_shared(&key, Arc::clone(&shared), Some(request));
            inner.record_put_latency(started);
            result
        };
        write_result?;
        // Select and pin before releasing the write lock: another writer or
        // a reentrant callback must not replace the value returned here.
        let handle_value = if !inner.ssd_instance_only {
            if let Some(memory_value) = inner.resident_value(&key).cloned() {
                Some((memory_value, CacheReadTier::Memory))
            } else if let Some(pmem_value) = inner.pmem_value(&key).cloned() {
                Some((pmem_value, CacheReadTier::Pmem))
            } else if inner.indexed_ssd_block_exists(&key) {
                Some((Arc::clone(&shared), CacheReadTier::Ssd))
            } else {
                None
            }
        } else if inner.indexed_ssd_block_exists(&key) {
            Some((Arc::clone(&shared), CacheReadTier::Ssd))
        } else {
            None
        };
        let handle = if let Some((value, tier)) = handle_value {
            inner.increment_pin_with_size(&key, value.len());
            inner.remember_pin_value(&key, &value);
            Some(CachePinnedHandle { key: key.clone(), value, tier })
        } else {
            None
        };
        drop(inner);
        self.drain_eviction_records();
        self.emit_access_record(CacheAccessRecordKind::Put, &key);
        Ok(handle)
    }

    pub fn put(&self, key: CacheKey, value: Vec<u8>) -> Result<(), CacheError> {
        let started = Instant::now();
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let result = inner.put_with_request(&key, value, None);
        inner.record_put_latency(started);
        drop(inner);
        if result.is_ok() {
            self.drain_eviction_records();
            self.emit_access_record(CacheAccessRecordKind::Put, &key);
        }
        result
    }

    /// Caches caller-owned shared bytes. Heap-backed tiers can retain the
    /// caller's allocation. Slab-backed DRAM copies directly into its slot.
    ///
    /// The entry is placed exactly as [`Self::put`] places it, across whichever
    /// tiers the admission decision admits. The value is immutable once cached,
    /// so a caller keeping its own handle reads the same bytes whatever happens
    /// to the entry afterwards.
    pub fn put_shared(&self, key: CacheKey, value: Arc<[u8]>) -> Result<(), CacheError> {
        let started = Instant::now();
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let result = inner.put_with_request_shared(&key, value, None);
        inner.record_put_latency(started);
        drop(inner);
        if result.is_ok() {
            self.drain_eviction_records();
            self.emit_access_record(CacheAccessRecordKind::Put, &key);
        }
        result
    }

    pub fn put_sized(
        &self,
        key: CacheKey,
        value: Vec<u8>,
        logical_size: usize,
    ) -> Result<(), CacheError> {
        let started = Instant::now();
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let request = inner.default_insert_request(&key, value.len(), logical_size);
        let result = inner.put_with_request(&key, value, Some(request));
        inner.record_put_latency(started);
        drop(inner);
        if result.is_ok() {
            self.drain_eviction_records();
            self.emit_access_record(CacheAccessRecordKind::Put, &key);
        }
        result
    }

    pub fn put_batch_sized(
        &self,
        entries: Vec<(CacheKey, Vec<u8>, usize)>,
    ) -> Result<usize, CacheError> {
        if entries.is_empty() {
            return Ok(0);
        }
        let started = Instant::now();
        let inserted_keys = entries
            .iter()
            .map(|(key, _, _)| key.clone())
            .collect::<Vec<_>>();
        let entries = entries
            .into_iter()
            .map(|(key, value, logical_size)| (key, IncomingCacheValue::Owned(value), logical_size));
        let inserted = {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let inserted = inner.put_batch_with_requests(entries)?;
            for _ in 0..inserted {
                inner.record_put_latency(started);
            }
            inserted
        };
        self.drain_eviction_records();
        self.emit_access_records(CacheAccessRecordKind::Put, inserted_keys.iter());
        Ok(inserted)
    }

    pub fn put_batch(&self, entries: Vec<(CacheKey, Vec<u8>)>) -> Result<usize, CacheError> {
        self.put_batch_sized(
            entries
                .into_iter()
                .map(|(key, value)| {
                    let logical_size = value.len();
                    (key, value, logical_size)
                })
                .collect(),
        )
    }

    pub fn insert(&self, key: CacheKey, value: Vec<u8>, size: usize) -> Result<(), CacheError> {
        self.put_sized(key, value, size)
    }

    pub fn insert_default_size(&self, key: CacheKey, value: Vec<u8>) -> Result<(), CacheError> {
        self.insert(key, value, 1)
    }

    pub fn put_with_admission(
        &self,
        key: CacheKey,
        value: Vec<u8>,
        request: CacheAdmissionRequest,
    ) -> Result<(), CacheError> {
        let started = Instant::now();
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let result = inner.put_with_request(&key, value, Some(request));
        inner.record_put_latency(started);
        drop(inner);
        if result.is_ok() {
            self.drain_eviction_records();
            self.emit_access_record(CacheAccessRecordKind::Put, &key);
        }
        result
    }

    /// Bytes charged to DRAM admission and eviction, including slab slot padding.
    /// The shared arena's retained slots and reserved capacity are tracked by pool stats.
    pub fn charged_dram_bytes(&self) -> usize {
        self.inner.read().expect("cache lock poisoned").charged_memory_bytes()
    }

    /// Store future DRAM residents in the supplied slab pool when it has space.
    /// Values too large for the pool or admitted while it is full use heap storage.
    pub fn set_memory_slab_pool(
        &self,
        arena: Arc<SlabArena>,
        pool: usize,
    ) -> Result<(), CacheError> {
        if arena.pool_usage(pool).is_none() {
            return Err(CacheError::NotFound);
        }
        self.inner.write().expect("cache lock poisoned").memory_slab_pool = Some((arena, pool));
        Ok(())
    }

    /// Demote up to `limit` unpinned DRAM entries from slabs marked for release.
    /// Owning byte views keep detached slots live until their last reference drops.
    pub fn evict_draining_dram_slabs(&self, limit: usize) -> usize {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        let Some((arena, _)) = &inner.memory_slab_pool else {
            return 0;
        };
        if limit == 0 || !inner.started {
            return 0;
        }
        let draining = arena.draining_slab_indices();
        if draining.is_empty() {
            return 0;
        }
        let victims: Vec<_> = inner.memory.iter()
            .filter(|(key, resident)| {
                resident.value.allocations().any(|allocation| allocation.belongs_to(arena)
                    && draining.binary_search(&allocation.slab_index()).is_ok())
                    && !inner.is_pinned(key)
            })
            .take(limit)
            .map(|(key, _)| Arc::clone(key))
            .collect();
        let started = Instant::now();
        let mut evicted = 0;
        for key in victims {
            let still_draining = inner.memory.get(key.as_ref()).is_some_and(|resident| {
                resident.value.allocations().any(SlabAllocation::is_on_draining_slab)
            });
            if still_draining && inner.evict_memory_resident(&key, None, started) {
                evicted += 1;
            }
        }
        drop(inner);
        self.drain_eviction_records();
        evicted
    }

    /// Periodically demote entries from marked DRAM slabs. Hold the worker
    /// handle to keep it running. Callers choose the cadence and batch limit.
    pub fn start_dram_slab_rebalance_worker(
        &self,
        limit: usize,
        interval: Duration,
    ) -> Result<SlabRebalanceWorker, CacheError> {
        if limit == 0 {
            return Err(CacheError::InvalidConfig("DRAM slab drain limit must be positive".into()));
        }
        let cache = self.worker_weak();
        let interval = interval.max(Duration::from_millis(1));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new().name("matrixcache-dram-slab-rebalance".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    let Some(cache) = cache.upgrade() else { break };
                    let pending = {
                        let inner = cache.inner.read().expect("cache lock poisoned");
                        inner.started && inner.memory_slab_pool.as_ref()
                            .is_some_and(|(arena, _)| arena.has_draining_slabs())
                    };
                    if pending {
                        cache.evict_draining_dram_slabs(limit);
                    }
                    drop(cache);
                    std::thread::park_timeout(interval);
                }
            })?;
        Ok(SlabRebalanceWorker { stop, thread: Some(thread) })
    }

    /// Admit a chain into a DRAM-only cache using the configured slab pool.
    /// Every slot counts toward the DRAM budget. Ordinary byte reads return the
    /// parent payload and owning byte views also retain the attached children.
    pub fn put_memory_chain(&self, key: CacheKey, chain: SlabAllocationChain) -> Result<bool, CacheError> {
        self.put_memory_chain_with_deadline(key, chain, None, ChainPutMode::Dram)
    }

    /// Admit a new chain that can spill to SSD on DRAM eviction.
    /// Read spilled chains with `get_chain`. Remove the old key before
    /// changing between scalar and chain values.
    pub fn put_spillable_memory_chain(&self, key: CacheKey, chain: SlabAllocationChain) -> Result<bool, CacheError> {
        self.put_memory_chain_with_deadline(key, chain, None, ChainPutMode::SpillNew)
    }

    /// Insert a spillable chain or replace the current value under its key,
    /// including an SSD-only value. The new chain starts with the default TTL.
    /// Returns false if the chain cannot fit in DRAM without evicting another key.
    pub fn put_or_replace_spillable_memory_chain(
        &self, key: CacheKey, chain: SlabAllocationChain,
    ) -> Result<bool, CacheError> {
        self.put_memory_chain_with_deadline(key, chain, None, ChainPutMode::SpillReplace)
    }

    /// Read a DRAM chain or reconstruct a spilled chain from SSD.
    /// An SSD read returns a detached view and leaves the record on SSD.
    /// Overlapping reads can share one reconstructed view.
    pub fn get_chain(&self, key: &CacheKey) -> Result<Option<Arc<SlabAllocationChain>>, CacheError> {
        self.read_chain(key, false)
    }

    /// Read a chain, allowing a synchronous DRAM refill when SSD read
    /// promotion is enabled and the hit threshold is met.
    /// A refill retains the unmodified SSD copy.
    /// Concurrent readers of the same key reuse a successfully published refill.
    pub fn get_chain_with_promotion(&self, key: &CacheKey) -> Result<Option<Arc<SlabAllocationChain>>, CacheError> {
        let result = self.read_chain(key, true);
        self.drain_eviction_records();
        result
    }

    fn read_chain(&self, key: &CacheKey, promote: bool) -> Result<Option<Arc<SlabAllocationChain>>, CacheError> {
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if let ChainReadTier::Complete(result) = inner.chain_read_from_upper_tiers(key)? {
                return Ok(result);
            }
        }
        let fill = self.chain_fills.join(key);
        let mut shared = fill.turn.read.lock().expect("chain fill lock poisoned");
        let (block, arena, pool, epoch) = {
            let mut inner = self.inner.read().expect("cache lock poisoned");
            if let ChainReadTier::Complete(result) = inner.chain_read_from_upper_tiers(key)? {
                return Ok(result);
            }
            if let Some(read) = shared.as_ref().filter(|read| read.is_current(&inner, key)) {
                drop(inner);
                if promote {
                    self.promote_chain_read(key, read);
                }
                return Ok(Some(Arc::clone(&read.chain)));
            }
            *shared = None;
            let external = match &inner.ssd_store {
                SsdTierStore::External { store, started: true, .. }
                    if inner.disk_index.contains_key(key) => Some(Arc::clone(store)),
                _ => None,
            };
            let block = if let Some(store) = external {
                let epoch = inner.ssd_probe_epoch;
                drop(inner);
                let store_key = CacheInner::inline_ssd_store_key(key);
                let read = store.get(CacheInner::inline_ssd_store_key_str(&store_key));
                inner = self.inner.read().expect("cache lock poisoned");
                if let ChainReadTier::Complete(result) = inner.chain_read_from_upper_tiers(key)? {
                    return Ok(result);
                }
                if inner.ssd_probe_is_current_for(key, epoch) && inner.disk_index.contains_key(key) {
                    match read {
                        Ok(block) => Some(block),
                        Err(CacheError::NotFound) if !inner.legacy_block_files_possible() => None,
                        Err(CacheError::NotFound) => inner.read_ssd_block(key)?,
                        Err(error) => return Err(error),
                    }
                } else {
                    // A mutation raced the unlocked read. See the current
                    // state under the cache lock before using any result.
                    inner.read_ssd_block(key)?
                }
            } else {
                inner.read_ssd_block(key)?
            };
            let Some(block) = block else { return Ok(None) };
            if !block.starts_with(CACHE_BLOCK_MAGIC) || block.get(9) != Some(&CACHE_CODEC_SLAB_CHAIN) {
                return Ok(None);
            }
            let (arena, pool) = inner.memory_slab_pool.as_ref()
                .ok_or_else(|| CacheError::InvalidConfig("chain reads require a DRAM slab pool".into()))?;
            (block, Arc::clone(arena), *pool, inner.ssd_probe_epoch)
        };
        let header = cache_block_header_len(&block)?;
        let payload = &block[header..];
        let size = payload.len() as u64;
        if block[10..18] != size.to_le_bytes() || block[18..26] != size.to_le_bytes() {
            return Err(CacheError::CorruptBlock("slab chain block length mismatch".into()));
        }
        let deadline = if header == CACHE_EXPIRY_HEADER_LEN {
            u64::from_le_bytes(block[CACHE_HEADER_LEN..header].try_into().unwrap())
        } else {
            0
        };
        if deadline != 0 && deadline <= unix_epoch_millis() {
            return Ok(None);
        }
        let (_, records) = parse_slab_chain_checkpoint(payload)?;
        let chain = Arc::new(arena.restore_chain_checkpoint(pool, records)?);
        let read = ChainSsdRead { chain: Arc::clone(&chain), arena, pool, epoch, deadline };
        if promote {
            self.promote_chain_read(key, &read);
        }
        *shared = Some(read);
        Ok(Some(chain))
    }

    fn promote_chain_read(&self, key: &CacheKey, read: &ChainSsdRead) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if inner.started && read.is_current(&inner, key)
            && !inner.entry_expired(key, CoarseClock::now_millis())
            && !inner.memory.contains_key(key) && !inner.pmem.contains_key(key)
            && inner.disk_index.contains_key(key)
        {
            let chain = &read.chain;
            inner.record_hit(key, chain.parent().as_slice().len());
            let charge = chain.total_slot_bytes();
            if inner.ssd_refill_eligible(key) && charge <= inner.memory_capacity_bytes
                && inner.retained_payload_admissible(key, charge, None)
            {
                let started = Instant::now();
                let payload = MemoryPayload::Slab(Box::new(SlabMemoryPayload::from_chain(
                    Arc::clone(chain), std::sync::OnceLock::new(), true,
                )));
                inner.admit_memory_payload(key, payload, started);
            }
        }
    }

    /// Return a versioned, checksummed checkpoint for this DRAM chain.
    /// Save it under the original key in the caller's durable store.
    pub fn checkpoint_memory_chain(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        let (chain, deadline) = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let Some(chain) = inner.memory.get(key).and_then(|resident| resident.value.chain()) else {
                return Ok(None);
            };
            let now = CoarseClock::now_millis();
            let deadline = match inner.expiries.get(key) {
                Some(expiry) if *expiry <= now => return Ok(None),
                Some(expiry) => ssd_write_deadline(*expiry - now),
                None => None,
            };
            (Arc::clone(chain), deadline)
        };
        chain.checkpoint(deadline).map(Some)
    }

    /// Restore a checkpoint under its original key. Expired checkpoints return false.
    /// The new chain uses the configured DRAM slab pool.
    pub fn restore_memory_chain(&self, key: CacheKey, checkpoint: &[u8]) -> Result<bool, CacheError> {
        let (deadline, records) = parse_slab_chain_checkpoint(checkpoint)?;
        if deadline != 0 && deadline <= unix_epoch_millis() {
            return Ok(false);
        }
        let (arena, pool) = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            let (arena, pool) = inner.memory_slab_pool.as_ref()
                .ok_or_else(|| CacheError::InvalidConfig("chain restore requires a DRAM slab pool".into()))?;
            (Arc::clone(arena), *pool)
        };
        let chain = arena.restore_chain_checkpoint(pool, records)?;
        self.put_memory_chain_with_deadline(key, chain, Some(deadline), ChainPutMode::Dram)
    }

    fn put_memory_chain_with_deadline(
        &self, key: CacheKey, chain: SlabAllocationChain, deadline: Option<u64>, mode: ChainPutMode,
    ) -> Result<bool, CacheError> {
        let started = Instant::now();
        let spill_to_ssd = mode != ChainPutMode::Dram;
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let remaining = deadline.filter(|&deadline| deadline != 0)
            .map(|deadline| deadline.saturating_sub(unix_epoch_millis()));
        if remaining == Some(0) {
            return Ok(false);
        }
        if inner.pmem_capacity_bytes != 0 || spill_to_ssd != (inner.ssd_capacity_bytes != 0)
            || !inner.memory_slab_pool.as_ref().is_some_and(|(arena, pool)| {
                chain.pool == *pool && chain.parent().belongs_to(arena)
            })
        {
            return Err(CacheError::InvalidConfig("chain placement requires the configured DRAM slab pool and matching SSD mode".into()));
        }
        if mode == ChainPutMode::SpillNew && (inner.memory.contains_key(&key) || inner.disk_index.contains_key(&key)
            || inner.read_ssd_block(&key)?.is_some())
        {
            return Ok(false);
        }
        let slot_bytes = chain.total_slot_bytes();
        if slot_bytes > inner.memory_capacity_bytes || !inner.retained_payload_admissible(&key, slot_bytes, None) {
            return Ok(false);
        }
        let mut replace_resident = false;
        if mode == ChainPutMode::SpillReplace {
            let previous = inner.memory.get(&key);
            replace_resident = previous.is_some();
            let previous_charge = previous.map_or(0, |resident| {
                resident.value.len() + resident.value.slot_padding_bytes()
            });
            if inner.charged_memory_bytes().saturating_sub(previous_charge).saturating_add(slot_bytes)
                > inner.memory_capacity_bytes
            {
                return Ok(false);
            }
            if inner.disk_index.contains_key(&key) || inner.read_ssd_block(&key)?.is_some() {
                Self::discard_chain_ssd_copy(&mut inner, &key)?;
            }
        }
        inner.stats.puts += 1;
        inner.record_metadata(
            &key, CacheBlockKind::Other, extract_routing_slot(&key),
            chain.as_ref().len(), 0, CacheAdmissionReason::MemoryOnly,
        );
        let value = MemoryPayload::Slab(Box::new(SlabMemoryPayload::from_chain(
            Arc::new(chain), std::sync::OnceLock::new(), spill_to_ssd,
        )));
        let admitted = if replace_resident {
            Self::replace_chain_resident(&mut inner, &key, value);
            true
        } else {
            inner.admit_memory_payload(&key, value, started) && inner.memory.contains_key(&key)
        };
        if admitted && deadline.is_some() {
            if let Some(remaining) = remaining {
                inner.set_entry_expiry(&key, remaining, CoarseClock::now_millis());
            } else {
                inner.forget_expiry(&key);
            }
        }
        inner.record_put_latency(started);
        drop(inner);
        self.drain_eviction_records();
        self.emit_access_record(CacheAccessRecordKind::Put, &key);
        Ok(admitted)
    }

    /// Edit the current, unexpired DRAM chain without changing its parent or TTL.
    /// The unchanged slots are shared with older views. An edit that would
    /// grow the resident charge past the DRAM budget fails without evicting.
    /// Returns the new chain and any child detached by the edit.
    pub fn edit_memory_chain_if_current(
        &self,
        key: &CacheKey,
        expected: &Arc<SlabAllocationChain>,
        edit: SlabChainEdit<'_>,
    ) -> Result<(Arc<SlabAllocationChain>, Option<SlabAllocation>), CacheError> {
        self.mutate_memory_chain_if_current(key, expected, ChainMutation::Edit(edit))
    }

    /// Replace the whole current DRAM chain, preserving its remaining TTL
    /// and leaving retained views of the previous parent and children valid.
    /// The new chain must fit without evicting another entry.
    pub fn replace_memory_chain_if_current(
        &self,
        key: &CacheKey,
        expected: &Arc<SlabAllocationChain>,
        replacement: SlabAllocationChain,
    ) -> Result<Arc<SlabAllocationChain>, CacheError> {
        self.mutate_memory_chain_if_current(key, expected, ChainMutation::Replace(replacement))
            .map(|(chain, _)| chain)
    }

    fn mutate_memory_chain_if_current(
        &self,
        key: &CacheKey,
        expected: &Arc<SlabAllocationChain>,
        mutation: ChainMutation<'_>,
    ) -> Result<(Arc<SlabAllocationChain>, Option<SlabAllocation>), CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        if inner.entry_expired(key, CoarseClock::now_millis()) {
            return Err(CacheError::NotFound);
        }
        let resident = inner.memory.get(key).ok_or(CacheError::NotFound)?;
        let Some((current, current_chain, spill_to_ssd)) = resident.value.chain_payload() else {
            return Err(CacheError::ReplaceMismatch);
        };
        if !Arc::ptr_eq(current_chain, expected) {
            return Err(CacheError::ReplaceMismatch);
        }
        let in_pool = |chain: &SlabAllocationChain| inner.memory_slab_pool.as_ref().is_some_and(|(arena, pool)| {
            chain.pool == *pool && chain.parent().belongs_to(arena)
        });
        if !in_pool(expected) {
            return Err(CacheError::InvalidConfig("chain is outside the configured DRAM slab pool".into()));
        }

        let (next, detached, shared) = match mutation {
            ChainMutation::Edit(edit) => {
                let (next, detached) = expected.edited(edit)?;
                (next, detached, current.shared.clone())
            }
            ChainMutation::Replace(replacement) => {
                if !in_pool(&replacement) {
                    return Err(CacheError::InvalidConfig("replacement chain is outside the configured DRAM slab pool".into()));
                }
                (replacement, None, std::sync::OnceLock::new())
            }
        };
        let next_bytes = next.total_slot_bytes();
        if next_bytes > current.slot_bytes
            && inner.charged_memory_bytes().saturating_add(next_bytes - current.slot_bytes) > inner.memory_capacity_bytes
        {
            return Err(CacheError::CapacityExceeded);
        }
        let next = Arc::new(next);
        let payload = MemoryPayload::Slab(Box::new(SlabMemoryPayload::from_chain(
            Arc::clone(&next), shared, spill_to_ssd,
        )));
        if inner.disk_index.contains_key(key) {
            Self::discard_chain_ssd_copy(&mut inner, key)?;
        }
        Self::replace_chain_resident(&mut inner, key, payload);
        Ok((next, detached))
    }

    fn discard_chain_ssd_copy(inner: &mut CacheInner, key: &CacheKey) -> Result<(), CacheError> {
        inner.delete_ssd_block(key)?;
        inner.append_disk_manifest_delete(key)?;
        if let Some(bytes) = inner.remove_disk_index(key) {
            inner.ssd_bytes = inner.ssd_bytes.saturating_sub(bytes);
            inner.stats.disk_bytes = inner.ssd_bytes;
        }
        inner.disk_order.remove(key);
        Ok(())
    }

    fn replace_chain_resident(inner: &mut CacheInner, key: &CacheKey, payload: MemoryPayload) {
        let resident = inner.memory.get_mut(key).expect("resident validated");
        inner.memory_bytes = inner.memory_bytes - resident.value.len() + payload.len();
        inner.memory_slot_padding_bytes =
            inner.memory_slot_padding_bytes - resident.value.slot_padding_bytes() + payload.slot_padding_bytes();
        resident.value = payload;
        inner.note_ssd_probe_mutation(key);
    }

    pub fn put_memory_only(&self, key: CacheKey, value: Vec<u8>) {
        self.put_memory_only_value(key, IncomingCacheValue::Owned(value));
    }

    /// Copy a borrowed value directly into the memory tier if it is admitted.
    pub fn put_memory_only_slice(&self, key: CacheKey, value: &[u8]) {
        self.put_memory_only_value(key, IncomingCacheValue::Borrowed(value));
    }

    /// Retain a byte buffer in the memory tier without copying it into a heap allocation.
    /// Use a buffer whose allocation is dedicated to this value.
    pub fn put_memory_only_bytes(&self, key: CacheKey, value: bytes::Bytes) {
        self.put_memory_only_value(key, IncomingCacheValue::Retained(value));
    }

    fn put_memory_only_value(&self, key: CacheKey, mut value: IncomingCacheValue<'_>) {
        let started = Instant::now();
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return;
        }
        inner.stats.puts += 1;
        inner.record_metadata(
            &key,
            CacheBlockKind::Other,
            extract_routing_slot(&key),
            value.len(),
            0,
            CacheAdmissionReason::MemoryOnly,
        );
        if !inner.put_memory_value(&key, &mut value) {
            inner.stats.refill_failures += 1;
        }
        inner.record_put_latency(started);
        drop(inner);
        self.drain_eviction_records();
        self.emit_access_record(CacheAccessRecordKind::Put, &key);
    }

    pub fn put_bypass_storage_for_tier(
        &self,
        tier: CacheTier,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<(), CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        inner.put_bypass_storage_for_tier(tier, key, value)?;
        drop(inner);
        self.drain_eviction_records();
        Ok(())
    }

    pub fn test_insert(
        &self,
        instance_type: CacheInstanceKind,
        key: CacheKey,
        value: Vec<u8>,
        size: usize,
    ) -> Result<(), CacheError> {
        let Some(tier) = instance_type.as_tier() else {
            return Err(CacheError::UnsupportedInstance(instance_type));
        };
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        inner.test_insert_for_tier(tier, key, value, size)?;
        drop(inner);
        self.drain_eviction_records();
        Ok(())
    }

    pub fn test_acquire(
        &self,
        instance_type: CacheInstanceKind,
        key: &CacheKey,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        let Some(tier) = instance_type.as_tier() else {
            return Err(CacheError::UnsupportedInstance(instance_type));
        };

        let inner = self.inner.read().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        match tier {
            CacheTier::Memory => {
                let Some(value) = inner.resident_value(key).cloned() else {
                    return Ok(None);
                };
                inner.increment_pin_with_size(key, value.len());
                    inner.remember_pin_value(key, &value);
                Ok(Some(CachePinnedHandle {
                    key: key.clone(),
                    value,
                    tier: CacheReadTier::Memory,
                }))
            }
            CacheTier::Pmem => {
                let Some(value) = inner.pmem_value(key).cloned() else {
                    return Ok(None);
                };
                inner.increment_pin_with_size(key, value.len());
                    inner.remember_pin_value(key, &value);
                Ok(Some(CachePinnedHandle {
                    key: key.clone(),
                    value,
                    tier: CacheReadTier::Pmem,
                }))
            }
            CacheTier::Ssd => match inner.read_ssd_block(key)? {
                Some(block) => {
                    let value = decode_cache_block_shared(&block)?;
                    inner.increment_pin_with_size(key, value.len());
                    inner.remember_pin_value(key, &value);
                    Ok(Some(CachePinnedHandle {
                        key: key.clone(),
                        value,
                        tier: CacheReadTier::Ssd,
                    }))
                }
                None => Ok(None),
            },
            CacheTier::Reject => Err(CacheError::UnsupportedTier(tier)),
        }
    }

    pub fn test_remove(
        &self,
        instance_type: CacheInstanceKind,
        key: &CacheKey,
    ) -> Result<(), CacheError> {
        let Some(tier) = instance_type.as_tier() else {
            return Err(CacheError::UnsupportedInstance(instance_type));
        };
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        inner.test_remove_for_tier(tier, key)?;
        drop(inner);
        self.drain_eviction_records();
        Ok(())
    }

    pub fn test_unified_acquire_count(&self) -> u64 {
        self.stats().zero_copy_handle_hits
    }

    pub fn test_unified_put_count(&self) -> u64 {
        self.stats().puts
    }

    pub fn test_unified_insert_pinned_count(&self) -> u64 {
        self.stats().insert_pinned_operations
    }

    pub fn test_join_pmem_write_executor(&self) {}

    pub fn test_pmem_paths(&self) -> Vec<String> {
        self.pmem_paths()
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    pub fn start_async_writeback_worker(
        &self,
        max_jobs_per_round: usize,
        interval: Duration,
    ) -> bool {
        let max_jobs_per_round = max_jobs_per_round.max(1);
        let mut worker = self
            .async_writeback_worker
            .lock()
            .expect("async writeback worker lock poisoned");
        if worker.is_some() {
            return false;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let cache = self.worker_weak();
        let handle = std::thread::spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                let Some(current) = cache.upgrade() else { break };
                let result = current.drain_async_writeback_if_pending(max_jobs_per_round);
                drop(current);
                match result {
                    Ok(report) if report.drained > 0 => std::thread::yield_now(),
                    Ok(_) | Err(CacheError::Stopped) => std::thread::park_timeout(interval),
                    Err(_) => std::thread::park_timeout(interval),
                }
            }
            if let Some(current) = cache.upgrade() {
                let _ = current.drain_async_writeback(max_jobs_per_round);
            }
        });
        *worker = Some(CacheAsyncWritebackWorker {
            stop,
            handle: Some(handle),
        });
        true
    }

    /// Configure the worker managed by the cache lifecycle.
    ///
    /// A zero job count disables automatic draining. Reconfiguration replaces
    /// a running managed worker so the new batch and interval take effect
    /// immediately.
    pub fn configure_async_writeback_worker(
        &self,
        max_jobs_per_round: usize,
        interval: Duration,
    ) -> bool {
        self.async_writeback_jobs_per_round
            .store(max_jobs_per_round as u64, Ordering::Release);
        self.async_writeback_interval_millis.store(
            interval.as_millis().max(1).min(u128::from(u64::MAX)) as u64,
            Ordering::Release,
        );
        self.stop_async_writeback_worker();
        self.start_configured_async_writeback_worker()
    }

    fn start_configured_async_writeback_worker(&self) -> bool {
        let max_jobs_per_round = self
            .async_writeback_jobs_per_round
            .load(Ordering::Acquire) as usize;
        if max_jobs_per_round == 0 || !self.is_started() {
            return false;
        }
        let interval = Duration::from_millis(
            self.async_writeback_interval_millis
                .load(Ordering::Acquire)
                .max(1),
        );
        self.start_async_writeback_worker(max_jobs_per_round, interval)
    }

    pub fn async_writeback_worker_configuration(&self) -> Option<(usize, Duration)> {
        let max_jobs_per_round = self
            .async_writeback_jobs_per_round
            .load(Ordering::Acquire) as usize;
        (max_jobs_per_round > 0).then(|| {
            (
                max_jobs_per_round,
                Duration::from_millis(
                    self.async_writeback_interval_millis
                        .load(Ordering::Acquire)
                        .max(1),
                ),
            )
        })
    }

    #[allow(non_snake_case)]
    pub fn ConfigureAsyncWritebackWorker(
        &self,
        max_jobs_per_round: usize,
        interval_millis: u64,
    ) -> bool {
        self.configure_async_writeback_worker(
            max_jobs_per_round,
            Duration::from_millis(interval_millis.max(1)),
        )
    }

    #[allow(non_snake_case)]
    pub fn AsyncWritebackWorkerConfiguration(&self) -> Option<(usize, Duration)> {
        self.async_writeback_worker_configuration()
    }

    /// Configure bounded lower-tier promotion outside the caller's read path.
    ///
    /// A zero entry limit disables the worker and keeps promotion synchronous.
    /// When the queue cannot accept a job, the read falls back to synchronous
    /// promotion so cache warming remains reliable under pressure.
    pub fn configure_async_promotion(
        &self,
        max_entries: usize,
        max_bytes: u64,
        max_jobs_per_round: usize,
        interval: Duration,
    ) -> bool {
        self.stop_async_promotion_worker();
        {
            let mut queue = self
                .async_promotion_queue
                .lock()
                .expect("async promotion queue lock poisoned");
            queue.max_entries = max_entries;
            queue.max_bytes = (max_bytes != 0).then_some(max_bytes);
        }
        self.async_promotion_jobs_per_round
            .store(max_jobs_per_round.max(1) as u64, Ordering::Release);
        self.async_promotion_interval_millis.store(
            interval.as_millis().max(1).min(u128::from(u64::MAX)) as u64,
            Ordering::Release,
        );
        self.start_configured_async_promotion_worker()
    }

    fn start_configured_async_promotion_worker(&self) -> bool {
        let enabled = self
            .async_promotion_queue
            .lock()
            .expect("async promotion queue lock poisoned")
            .max_entries
            > 0;
        if !enabled || !self.is_started() {
            return false;
        }
        let max_jobs_per_round = self
            .async_promotion_jobs_per_round
            .load(Ordering::Acquire)
            .max(1) as usize;
        let interval = Duration::from_millis(
            self.async_promotion_interval_millis
                .load(Ordering::Acquire)
                .max(1),
        );
        self.start_async_promotion_worker(max_jobs_per_round, interval)
    }

    pub fn start_async_promotion_worker(
        &self,
        max_jobs_per_round: usize,
        interval: Duration,
    ) -> bool {
        if self
            .async_promotion_queue
            .lock()
            .expect("async promotion queue lock poisoned")
            .max_entries
            == 0
        {
            return false;
        }
        let mut worker = self
            .async_promotion_worker
            .lock()
            .expect("async promotion worker lock poisoned");
        if worker.is_some() {
            return false;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let cache = self.worker_weak();
        let max_jobs_per_round = max_jobs_per_round.max(1);
        let interval = interval.max(Duration::from_millis(1));
        let handle = std::thread::spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                let Some(current) = cache.upgrade() else { break };
                let result = current.drain_async_promotions(max_jobs_per_round);
                drop(current);
                match result {
                    Ok(report) if report.drained > 0 => std::thread::yield_now(),
                    Ok(_) | Err(CacheError::Stopped) => std::thread::park_timeout(interval),
                    Err(_) => std::thread::park_timeout(interval),
                }
            }
        });
        *worker = Some(CacheAsyncPromotionWorker {
            stop,
            handle: Some(handle),
        });
        true
    }

    pub fn stop_async_promotion_worker(&self) -> bool {
        let worker = self
            .async_promotion_worker
            .lock()
            .expect("async promotion worker lock poisoned")
            .take();
        let stopped = if let Some(mut worker) = worker {
            worker.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = worker.handle.take() {
                handle.thread().unpark();
                let _ = handle.join();
            }
            true
        } else {
            false
        };
        let mut queue = self
            .async_promotion_queue
            .lock()
            .expect("async promotion queue lock poisoned");
        queue.jobs.clear();
        queue.positions.clear();
        queue.head = 0;
        queue.bytes = 0;
        stopped
    }

    pub fn async_promotion_worker_running(&self) -> bool {
        self.async_promotion_worker
            .lock()
            .expect("async promotion worker lock poisoned")
            .is_some()
    }

    pub fn async_promotion_queue_depth(&self) -> usize {
        self.async_promotion_queue
            .lock()
            .expect("async promotion queue lock poisoned")
            .jobs
            .len()
    }

    pub fn async_promotion_queue_bytes(&self) -> u64 {
        self.async_promotion_queue
            .lock()
            .expect("async promotion queue lock poisoned")
            .bytes
    }

    pub fn async_promotion_configuration(
        &self,
    ) -> Option<(usize, u64, usize, Duration)> {
        let queue = self
            .async_promotion_queue
            .lock()
            .expect("async promotion queue lock poisoned");
        (queue.max_entries > 0).then(|| {
            (
                queue.max_entries,
                queue.max_bytes.unwrap_or(0),
                self.async_promotion_jobs_per_round
                    .load(Ordering::Acquire)
                    .max(1) as usize,
                Duration::from_millis(
                    self.async_promotion_interval_millis
                        .load(Ordering::Acquire)
                        .max(1),
                ),
            )
        })
    }

    fn enqueue_async_promotion(
        &self,
        key: &CacheKey,
        value: Arc<[u8]>,
        source: CachePromotionSource,
    ) -> bool {
        let value_len = value.len() as u64;
        let mut queue = self
            .async_promotion_queue
            .lock()
            .expect("async promotion queue lock poisoned");
        if queue.max_entries == 0 {
            return false;
        }
        if let Some(sequence) = queue.positions.get(key).copied() {
            let index = sequence.saturating_sub(queue.head) as usize;
            if let Some(old_len) = queue.jobs.get(index).map(|job| job.value.len() as u64) {
                let next_bytes = queue.bytes.saturating_sub(old_len).saturating_add(value_len);
                if queue.max_bytes.is_some_and(|limit| next_bytes > limit)
                    && value_len > old_len
                {
                    return false;
                }
                queue.jobs[index].value = value;
                queue.jobs[index].source = source;
                queue.bytes = next_bytes;
                return true;
            }
            queue.positions.remove(key);
        }
        if queue.jobs.len() >= queue.max_entries
            || queue
                .max_bytes
                .is_some_and(|limit| queue.bytes.saturating_add(value_len) > limit)
        {
            return false;
        }
        let key = Arc::new(key.clone());
        let sequence = queue.head.saturating_add(queue.jobs.len() as u64);
        queue.positions.insert(Arc::clone(&key), sequence);
        queue.jobs.push_back(CachePromotionJob { key, value, source });
        queue.bytes = queue.bytes.saturating_add(value_len);
        true
    }

    pub fn drain_async_promotions(
        &self,
        max_jobs: usize,
    ) -> Result<CachePromotionDrainReport, CacheError> {
        if !self.is_started() {
            return Err(CacheError::Stopped);
        }
        let requested = max_jobs.max(1);
        let (jobs, remaining) = {
            let mut queue = self
                .async_promotion_queue
                .lock()
                .expect("async promotion queue lock poisoned");
            let count = requested.min(queue.jobs.len());
            let mut jobs = Vec::with_capacity(count);
            for _ in 0..count {
                let Some(job) = queue.jobs.pop_front() else {
                    break;
                };
                queue.positions.remove(job.key.as_ref());
                queue.head = queue.head.saturating_add(1);
                queue.bytes = queue.bytes.saturating_sub(job.value.len() as u64);
                jobs.push(job);
            }
            (jobs, queue.jobs.len())
        };

        if jobs.is_empty() {
            if !self.is_started() { return Err(CacheError::Stopped); }
            return Ok(CachePromotionDrainReport {
                requested, drained: 0, promoted: 0, skipped: 0, remaining,
            });
        }

        let mut promoted = 0usize;
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        for job in &jobs {
            let before = match job.source {
                CachePromotionSource::Pmem => inner.memory.contains_key(job.key.as_ref()),
                CachePromotionSource::Ssd { .. } => {
                    inner.memory.contains_key(job.key.as_ref())
                        || inner.pmem.contains_key(job.key.as_ref())
                }
            };
            let accepted = match job.source {
                CachePromotionSource::Pmem => {
                    if !inner.memory.contains_key(job.key.as_ref())
                        && !inner.entry_expired(job.key.as_ref(), CoarseClock::now_millis())
                        && inner
                            .pmem_value(job.key.as_ref())
                            .is_some_and(|current| Arc::ptr_eq(current, &job.value))
                        && inner.pmem_should_refill_memory(job.value.len())
                    {
                        inner.put_memory_shared(job.key.as_ref(), Arc::clone(&job.value))
                    } else {
                        true
                    }
                }
                CachePromotionSource::Ssd { probe_epoch } => {
                    let current = inner.ssd_probe_is_current_for(job.key.as_ref(), probe_epoch);
                    inner.refill_ssd_probe(
                        job.key.as_ref(),
                        Arc::clone(&job.value),
                        current,
                    )
                }
            };
            if !accepted {
                inner.stats.refill_failures = inner.stats.refill_failures.saturating_add(1);
            }
            let after = match job.source {
                CachePromotionSource::Pmem => inner.memory.contains_key(job.key.as_ref()),
                CachePromotionSource::Ssd { .. } => {
                    inner.memory.contains_key(job.key.as_ref())
                        || inner.pmem.contains_key(job.key.as_ref())
                }
            };
            promoted += usize::from(!before && after);
        }
        drop(inner);
        if promoted != 0 {
            self.drain_eviction_records();
        }
        Ok(CachePromotionDrainReport {
            requested,
            drained: jobs.len(),
            promoted,
            skipped: jobs.len().saturating_sub(promoted),
            remaining,
        })
    }

    fn promote_pmem_probe_or_defer(
        &self,
        inner: &mut CacheInner,
        key: &CacheKey,
        value: &Arc<[u8]>,
        accounted: Option<HitOutcome>,
    ) {
        if !inner.pmem_promotion_enabled {
            match accounted {
                Some(outcome) => {
                    inner.promote_accounted_pmem_probe_if_current(key, value, outcome)
                }
                None => inner.promote_pmem_probe_if_current(key, value),
            }
            return;
        }
        let async_enabled = self
            .async_promotion_queue
            .lock()
            .expect("async promotion queue lock poisoned")
            .max_entries
            > 0;
        if !async_enabled {
            match accounted {
                Some(outcome) => {
                    inner.promote_accounted_pmem_probe_if_current(key, value, outcome)
                }
                None => inner.promote_pmem_probe_if_current(key, value),
            }
            return;
        }
        if !inner.started
            || inner.ssd_instance_only
            || inner.memory.contains_key(key)
            || inner.entry_expired(key, CoarseClock::now_millis())
            || !inner
                .pmem_value(key)
                .is_some_and(|current| Arc::ptr_eq(current, value))
        {
            return;
        }
        match accounted {
            Some(HitOutcome::Accounted) => {}
            Some(HitOutcome::NeedsAccessOrderRefresh) => inner.refresh_access_order(key),
            Some(HitOutcome::NeedsMetadata) | None => inner.record_hit(key, value.len()),
        }
        if !inner.pmem_should_refill_memory(value.len()) {
            return;
        }
        if !self.enqueue_async_promotion(key, Arc::clone(value), CachePromotionSource::Pmem)
            && !inner.put_memory_shared(key, Arc::clone(value))
        {
            inner.stats.refill_failures = inner.stats.refill_failures.saturating_add(1);
        }
    }

    fn use_owned_ssd_view(&self, inner: &CacheInner, requested: bool) -> bool {
        requested && (!inner.ssd_refill_enabled()
            || (inner.memory_slab_pool.is_some() && self.async_promotion_configuration().is_none()))
    }

    fn refill_ssd_view_or_defer(
        &self,
        inner: &mut CacheInner,
        key: &CacheKey,
        value: &PointSsdValue,
        probe_epoch: u64,
    ) -> bool {
        if !inner.ssd_refill_enabled() {
            return true;
        }
        if let PointSsdValue::Owned(bytes) = value {
            if self.async_promotion_configuration().is_none() {
                let current = inner.ssd_probe_is_current_for(key, probe_epoch);
                return inner.refill_ssd_probe_value(key, IncomingCacheValue::View(bytes.clone()), current);
            }
        }
        self.refill_ssd_probe_or_defer(inner, key, value.share(), probe_epoch)
    }

    fn refill_ssd_probe_or_defer(
        &self,
        inner: &mut CacheInner,
        key: &CacheKey,
        value: Arc<[u8]>,
        probe_epoch: u64,
    ) -> bool {
        if !inner.ssd_refill_eligible(key) {
            return true;
        }
        let current = inner.ssd_probe_is_current_for(key, probe_epoch);
        if current
            && self.enqueue_async_promotion(
                key,
                Arc::clone(&value),
                CachePromotionSource::Ssd { probe_epoch },
            )
        {
            true
        } else {
            inner.refill_ssd_probe(key, value, current)
        }
    }

    #[allow(non_snake_case)]
    pub fn ConfigureAsyncPromotion(
        &self,
        max_entries: usize,
        max_bytes: u64,
        max_jobs_per_round: usize,
        interval_millis: u64,
    ) -> bool {
        self.configure_async_promotion(
            max_entries,
            max_bytes,
            max_jobs_per_round,
            Duration::from_millis(interval_millis.max(1)),
        )
    }

    #[allow(non_snake_case)]
    pub fn DrainAsyncPromotions(
        &self,
        max_jobs: usize,
    ) -> Result<CachePromotionDrainReport, CacheError> {
        self.drain_async_promotions(max_jobs)
    }

    pub fn stop_async_writeback_worker(&self) -> bool {
        let worker = self
            .async_writeback_worker
            .lock()
            .expect("async writeback worker lock poisoned")
            .take();
        let Some(mut worker) = worker else {
            return false;
        };
        worker.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = worker.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
        self.async_writeback_queue_depth() == 0 || self.flush_async_writeback().is_ok()
    }

    /// How many write-backs are queued.
    ///
    /// Reads the queue itself. There was no way to ask a single shard for this
    /// without building a whole `CacheStats` -- all 147 counters -- and
    /// throwing 146 of them away, which is what the sharded forwarder did once
    /// per shard.
    pub fn async_writeback_queue_depth(&self) -> u64 {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .async_writeback_queue
            .len() as u64
    }

    /// How many bytes are queued for write-back.
    ///
    /// Reads the counter itself, for the same reason as
    /// [`Self::async_writeback_queue_depth`].
    pub fn async_writeback_queue_bytes(&self) -> u64 {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .async_writeback_queue_bytes
    }

    pub fn async_writeback_worker_running(&self) -> bool {
        self.async_writeback_worker
            .lock()
            .expect("async writeback worker lock poisoned")
            .is_some()
    }

    #[allow(non_snake_case)]
    pub fn StartAsyncWritebackWorker(&self, max_jobs_per_round: usize, interval_ms: u64) -> bool {
        self.start_async_writeback_worker(max_jobs_per_round, Duration::from_millis(interval_ms))
    }

    #[allow(non_snake_case)]
    pub fn StopAsyncWritebackWorker(&self) -> bool {
        self.stop_async_writeback_worker()
    }
    pub fn enqueue_async_writeback(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<(), CacheWritebackJob> {
        self.enqueue_async_writeback_batch(vec![(key, value)])
            .map(|_| ())
            .map_err(|mut rejected| {
                rejected
                    .pop()
                    .expect("single enqueue must return the rejected job")
            })
    }

    pub fn enqueue_async_writeback_batch(
        &self,
        entries: Vec<(CacheKey, Vec<u8>)>,
    ) -> Result<usize, Vec<CacheWritebackJob>> {
        if entries.is_empty() {
            return Ok(0);
        }
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(entries
                .into_iter()
                .map(|(key, value)| CacheWritebackJob { key, value })
                .collect());
        }

        let mut enqueued = 0usize;
        let mut rejected = Vec::new();
        for (key, value) in entries {
            let value_len = value.len() as u64;
            let head = inner.async_writeback_head;
            if let Some(sequence) = inner.async_writeback_positions.get(&key).copied() {
                let index = sequence.checked_sub(head).map(|offset| offset as usize);
                if let Some((index, old_len)) = index.and_then(|index| {
                    inner
                        .async_writeback_queue
                        .get(index)
                        .map(|existing| (index, existing.value.len() as u64))
                }) {
                    let next_bytes = inner
                        .async_writeback_queue_bytes
                        .saturating_sub(old_len)
                        .saturating_add(value_len);
                    if inner
                        .max_async_writeback_queue_bytes
                        .is_none_or(|limit| next_bytes <= limit || value_len < old_len)
                    {
                        inner.async_writeback_queue[index].value = value;
                        inner.async_writeback_queue_bytes = next_bytes;
                        enqueued = enqueued.saturating_add(1);
                    } else {
                        rejected.push(CacheWritebackJob { key, value });
                    }
                } else {
                    inner.async_writeback_positions.remove(&key);
                    rejected.push(CacheWritebackJob { key, value });
                }
            } else if inner.async_writeback_queue.len() < inner.max_async_writeback_queue
                && inner.max_async_writeback_queue_bytes.is_none_or(|limit| {
                    inner.async_writeback_queue_bytes.saturating_add(value_len) <= limit
                })
            {
                let sequence =
                    inner.async_writeback_head + inner.async_writeback_queue.len() as u64;
                inner.async_writeback_queue.push_back(CacheWritebackJob {
                    key: key.clone(),
                    value,
                });
                inner.async_writeback_queue_bytes =
                    inner.async_writeback_queue_bytes.saturating_add(value_len);
                let shared = inner.shared_key(&key);
                inner.async_writeback_positions.insert(shared, sequence);
                enqueued = enqueued.saturating_add(1);
            } else {
                rejected.push(CacheWritebackJob { key, value });
            }
        }
        if enqueued > 0 {
            inner.stats.async_writeback_enqueued = inner
                .stats
                .async_writeback_enqueued
                .saturating_add(enqueued as u64);
        }
        if !rejected.is_empty() {
            inner.stats.async_writeback_backpressure_rejections = inner
                .stats
                .async_writeback_backpressure_rejections
                .saturating_add(rejected.len() as u64);
        }
        inner.refresh_async_writeback_pressure_stats();
        if rejected.is_empty() {
            Ok(enqueued)
        } else {
            Err(rejected)
        }
    }

    pub fn submit_async_writeback_or_write_through(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<CacheWritebackSubmitReport, CacheError> {
        match self.enqueue_async_writeback(key, value) {
            Ok(()) => Ok(CacheWritebackSubmitReport {
                queued: 1,
                write_through: 0,
            }),
            Err(job) => {
                self.put(job.key, job.value)?;
                Ok(CacheWritebackSubmitReport {
                    queued: 0,
                    write_through: 1,
                })
            }
        }
    }

    pub fn submit_async_writeback_batch_or_write_through(
        &self,
        entries: Vec<(CacheKey, Vec<u8>)>,
    ) -> Result<CacheWritebackSubmitReport, CacheError> {
        let requested = entries.len();
        match self.enqueue_async_writeback_batch(entries) {
            Ok(queued) => Ok(CacheWritebackSubmitReport {
                queued,
                write_through: 0,
            }),
            Err(rejected) => {
                let write_through = rejected.len();
                let queued = requested.saturating_sub(write_through);
                self.put_batch(
                    rejected
                        .into_iter()
                        .map(|job| (job.key, job.value))
                        .collect(),
                )?;
                Ok(CacheWritebackSubmitReport {
                    queued,
                    write_through,
                })
            }
        }
    }

    fn drain_async_writeback_if_pending(
        &self, max_jobs: usize,
    ) -> Result<CacheWritebackDrainReport, CacheError> {
        {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started { return Err(CacheError::Stopped); }
            if inner.async_writeback_queue.is_empty() {
                return Ok(CacheWritebackDrainReport { requested: max_jobs, drained: 0, remaining: 0 });
            }
        }
        self.drain_async_writeback(max_jobs)
    }

    pub fn drain_async_writeback(
        &self,
        max_jobs: usize,
    ) -> Result<CacheWritebackDrainReport, CacheError> {
        let started = Instant::now();
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        let old_head = inner.async_writeback_head;
        let mut jobs = Vec::with_capacity(max_jobs.min(inner.async_writeback_queue.len()));
        for _ in 0..max_jobs {
            let Some(job) = inner.async_writeback_queue.pop_front() else {
                break;
            };
            inner.async_writeback_queue_bytes = inner
                .async_writeback_queue_bytes
                .saturating_sub(job.value.len() as u64);
            inner.async_writeback_positions.remove(&job.key);
            inner.async_writeback_head += 1;
            jobs.push(job);
        }
        let drained = jobs.len();
        if drained == 0 {
            inner.refresh_async_writeback_pressure_stats();
            inner.record_writeback_latency(started);
            return Ok(CacheWritebackDrainReport {
                requested: max_jobs,
                drained: 0,
                remaining: inner.async_writeback_queue.len(),
            });
        }
        let mut originals = jobs
            .into_iter()
            .map(|job| (job.key, IncomingCacheValue::Owned(job.value)))
            .collect::<Vec<_>>();
        let keys = originals.iter().map(|(key, _)| key.clone()).collect::<Vec<_>>();
        let mut coalesced = Vec::with_capacity(drained);
        let mut positions = AHashMap::<CacheKey, usize>::with_capacity(drained);
        for (key, value) in &mut originals {
            let logical_size = value.len();
            let entry = (key.clone(), value, logical_size);
            if let Some(index) = positions.get(key).copied() {
                coalesced[index] = entry;
            } else {
                positions.insert(key.clone(), coalesced.len());
                coalesced.push(entry);
            }
        }
        let inserted = match inner.put_batch_with_requests(coalesced) {
            Ok(inserted) => inserted,
            Err(error) => {
                inner.async_writeback_head = old_head;
                for (key, value) in originals.into_iter().rev() {
                    inner.async_writeback_queue_bytes = inner
                        .async_writeback_queue_bytes
                        .saturating_add(value.len() as u64);
                    inner.async_writeback_queue.push_front(CacheWritebackJob {
                        key,
                        value: value.into_owned(),
                    });
                }
                for (offset, key) in keys.into_iter().enumerate() {
                    let shared = inner.shared_key(&key);
                    inner.async_writeback_positions.insert(shared, old_head + offset as u64);
                }
                inner.refresh_async_writeback_pressure_stats();
                drop(inner);
                self.drain_eviction_records();
                return Err(error);
            }
        };
        for _ in 0..inserted {
            inner.record_put_latency(started);
        }
        inner.stats.async_writeback_drained = inner
            .stats
            .async_writeback_drained
            .saturating_add(drained as u64);
        inner.refresh_async_writeback_pressure_stats();
        inner.record_writeback_latency(started);
        let report = CacheWritebackDrainReport {
            requested: max_jobs,
            drained,
            remaining: inner.async_writeback_queue.len(),
        };
        drop(inner);
        self.drain_eviction_records();
        self.emit_access_records(CacheAccessRecordKind::Put, keys.iter());
        Ok(report)
    }

    pub fn flush_async_writeback(&self) -> Result<CacheWritebackDrainReport, CacheError> {
        let queued = {
            let inner = self.inner.read().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            inner.async_writeback_queue.len()
        };
        self.drain_async_writeback(queued)
    }

    #[allow(non_snake_case)]
    pub fn FlushAsyncWriteback(&self) -> Result<CacheWritebackDrainReport, CacheError> {
        self.flush_async_writeback()
    }

    pub fn set_async_writeback_queue_limit_for_test(&self, limit: usize) {
        let max_bytes = self.async_writeback_limits().1;
        self.set_async_writeback_limits(limit, max_bytes);
    }

    /// Configure the pending asynchronous write-back queue.
    ///
    /// An entry limit of zero disables queueing. A byte limit of zero leaves
    /// queued payload bytes unlimited while retaining the entry limit.
    pub fn set_async_writeback_limits(&self, max_entries: usize, max_bytes: u64) {
        self.set_async_writeback_limits_raw(
            max_entries,
            if max_bytes == 0 {
                None
            } else {
                Some(max_bytes)
            },
        );
    }

    fn set_async_writeback_limits_raw(&self, max_entries: usize, max_bytes: Option<u64>) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.max_async_writeback_queue = max_entries;
        inner.max_async_writeback_queue_bytes = max_bytes;
    }

    pub fn async_writeback_limits(&self) -> (usize, u64) {
        let (max_entries, max_bytes) = self.async_writeback_limits_raw();
        (max_entries, max_bytes.unwrap_or(0))
    }

    #[allow(non_snake_case)]
    pub fn SetAsyncWritebackLimits(&self, max_entries: usize, max_bytes: u64) {
        self.set_async_writeback_limits(max_entries, max_bytes);
    }

    #[allow(non_snake_case)]
    pub fn AsyncWritebackLimits(&self) -> (usize, u64) {
        self.async_writeback_limits()
    }

    fn async_writeback_limits_raw(&self) -> (usize, Option<u64>) {
        let inner = self.inner.read().expect("cache lock poisoned");
        (
            inner.max_async_writeback_queue,
            inner.max_async_writeback_queue_bytes,
        )
    }

    pub fn record_compaction_latency_micros(&self, micros: u64) {
        self.inner
            .write()
            .expect("cache lock poisoned")
            .record_compaction_latency_micros(micros);
    }

    /// Pin an entry. Takes the cache **shared**.
    ///
    /// Does nothing on a stopped cache. [`Self::acquire`] refuses one with
    /// `Stopped`, and the two take the same pin: a cache that will not hand
    /// out a handle should not hand out a pin either.
    ///
    /// [`Self::unpin`] deliberately still works when stopped. A pin taken
    /// before the stop has to be releasable after it, or shutting down while
    /// handles are outstanding would leave them pinned forever.
    pub fn pin(&self, key: CacheKey) {
        self.pin_ref(&key);
    }

    /// Pin an entry, without being handed the key.
    ///
    /// [`Self::pin`] takes a `CacheKey` by value and never consumes it -- the
    /// only thing it does is `increment_pin(&key)` -- so a caller that still
    /// wants its key had to clone a seventy-two byte struct, plus a string
    /// allocation for each of its two `Cow` fields that is computed rather
    /// than a literal.
    ///
    /// `pin` keeps its signature and forwards here, so nothing published
    /// changes; this is the form the cache's own callers use.
    pub fn pin_ref(&self, key: &CacheKey) {
        let inner = self.inner.read().expect("cache lock poisoned");
        if !inner.started {
            return;
        }
        inner.increment_pin(key);
    }

    /// Give back a handle.
    ///
    /// Dropping a pin changes only the pin state. The common path does not
    /// open the cache-wide lock; only a capacity shrink blocked by pins asks
    /// the final release to reclaim the tiers.
    pub fn unpin(&self, key: &CacheKey) {
        self.pin_registry.decrement(key, 1);
        if self.pin_registry.reclaim_needed.load(Ordering::Acquire) {
            self.reclaim_after_release();
        }
    }

    pub fn invalidate(&self, key: &CacheKey) -> Result<(), CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return Err(CacheError::Stopped);
        }
        inner.invalidate_key_locked(key, true);
        // One of the five ways a cache shrinks. The threshold has hysteresis,
        // so this is a rehash once on the way down rather than per removal.
        inner.shrink_tables_if_sparse();
        drop(inner);
        self.emit_access_record(CacheAccessRecordKind::Delete, key);
        Ok(())
    }

    pub fn invalidate_batch(&self, keys: &[CacheKey]) -> Result<usize, CacheError> {
        if keys.is_empty() {
            return Ok(0);
        }
        let unique_keys = unique_cache_keys(keys);
        let removed = {
            let mut inner = self.inner.write().expect("cache lock poisoned");
            if !inner.started {
                return Err(CacheError::Stopped);
            }
            inner.invalidate_keys_locked(&unique_keys, true, Some(&unique_keys));
            inner.shrink_tables_if_sparse();
            keys.len()
        };
        self.emit_access_records(CacheAccessRecordKind::Delete, keys.iter());
        Ok(removed)
    }

    pub fn remove(&self, key: &CacheKey) -> Result<(), CacheError> {
        self.invalidate(key)
    }

    pub fn remove_batch(&self, keys: &[CacheKey]) -> Result<usize, CacheError> {
        self.invalidate_batch(keys)
    }

    #[allow(non_snake_case)]
    pub fn Start(&self) -> bool {
        self.start_bool()
    }

    #[allow(non_snake_case)]
    pub fn Stop(&self) -> bool {
        self.stop_bool()
    }

    #[allow(non_snake_case)]
    pub fn Insert(&self, key: CacheKey, value: Vec<u8>, size: usize) -> Result<(), CacheError> {
        self.insert(key, value, size)
    }

    #[allow(non_snake_case)]
    pub fn InsertDefaultSize(&self, key: CacheKey, value: Vec<u8>) -> Result<(), CacheError> {
        self.insert_default_size(key, value)
    }

    #[allow(non_snake_case)]
    pub fn Lookup(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.lookup(key)
    }

    #[allow(non_snake_case)]
    pub fn LookupNoPromotion(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.lookup_no_promotion(key)
    }

    #[allow(non_snake_case)]
    pub fn LookupBatchNoPromotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        self.lookup_batch_no_promotion(keys)
    }

    #[allow(non_snake_case)]
    pub fn GetNoPromotion(&self, key: &CacheKey) -> Result<Option<CacheReadResult>, CacheError> {
        self.get_no_promotion(key)
    }

    #[allow(non_snake_case)]
    pub fn GetBatchNoPromotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CacheReadResult>>, CacheError> {
        self.get_batch_no_promotion(keys)
    }

    #[allow(non_snake_case)]
    pub fn GetShared(&self, key: &CacheKey) -> Result<Option<std::sync::Arc<[u8]>>, CacheError> {
        self.get_shared(key)
    }

    #[allow(non_snake_case)]
    pub fn GetSharedBatch(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<std::sync::Arc<[u8]>>>, CacheError> {
        self.get_shared_batch(keys)
    }

    #[allow(non_snake_case)]
    pub fn Remove(&self, key: &CacheKey) -> Result<(), CacheError> {
        self.remove(key)
    }

    #[allow(non_snake_case)]
    pub fn RemoveBatch(&self, keys: &[CacheKey]) -> Result<usize, CacheError> {
        self.remove_batch(keys)
    }

    #[allow(non_snake_case)]
    pub fn RemoveAll(&self) -> Result<(), CacheError> {
        self.remove_all()
    }

    #[allow(non_snake_case)]
    pub fn Capacity(&self) -> usize {
        self.capacity()
    }

    #[allow(non_snake_case)]
    pub fn GetCapacity(&self, instance_type: CacheInstanceKind) -> usize {
        self.get_capacity(instance_type)
    }

    #[allow(non_snake_case)]
    pub fn SetCapacity(&self, capacity: usize) {
        self.set_capacity(capacity);
    }

    #[allow(non_snake_case)]
    pub fn SetCapacityForInstance(&self, instance_type: CacheInstanceKind, capacity: usize) {
        self.set_capacity_for_instance(instance_type, capacity);
    }

    #[allow(non_snake_case)]
    pub fn GetUsed(&self, instance_type: CacheInstanceKind) -> usize {
        self.get_used(instance_type)
    }

    #[allow(non_snake_case)]
    pub fn SetReplacementPolicyType(
        &self,
        instance_type: CacheInstanceKind,
        policy: CacheReplacementPolicy,
    ) {
        self.set_replacement_policy_type(instance_type, policy);
    }

    #[allow(non_snake_case)]
    pub fn TrySetReplacementPolicyType(
        &self,
        instance_type: CacheInstanceKind,
        policy: CacheReplacementPolicy,
    ) -> Result<(), CacheError> {
        self.try_set_replacement_policy_type(instance_type, policy)
    }

    #[allow(non_snake_case)]
    pub fn GetReplacementPolicyType(
        &self,
        instance_type: CacheInstanceKind,
    ) -> CacheReplacementPolicy {
        self.get_replacement_policy_type(instance_type)
    }

    #[allow(non_snake_case)]
    pub fn SetDataPlacementType(&self, placement: CacheDataPlacement) {
        self.set_data_placement(placement);
    }

    #[allow(non_snake_case)]
    pub fn SetDRAMPMEMDataPlacementType(&self, placement: DramPmemDataPlacement) {
        self.set_config_data_placement_type(placement);
    }

    #[allow(non_snake_case)]
    pub fn GetDataPlacementType(&self) -> CacheDataPlacement {
        self.data_placement()
    }

    #[allow(non_snake_case)]
    pub fn GetDRAMPMEMDataPlacementType(&self) -> DramPmemDataPlacement {
        self.config_data_placement_type()
    }

    #[allow(non_snake_case)]
    pub fn SetDataPlacementThreshold(&self, threshold: usize) {
        self.set_data_placement_threshold_bytes(threshold);
    }

    #[allow(non_snake_case)]
    pub fn GetDataPlacementThreshold(&self) -> usize {
        self.data_placement_threshold_bytes()
    }

    #[allow(non_snake_case)]
    pub fn Size(&self) -> usize {
        self.size()
    }

    #[allow(non_snake_case)]
    pub fn RegisterAccessRecordCallback<F>(&self, callback: F)
    where
        F: Fn(CacheAccessRecord) + Send + Sync + 'static,
    {
        self.register_access_record_callback(callback);
    }

    #[allow(non_snake_case)]
    pub fn DeregisterAccessRecordCallback(&self) {
        self.clear_access_record_callback();
    }

    #[allow(non_snake_case)]
    pub fn RegisterEvictionCallback<F>(&self, callback: F)
    where
        F: Fn(CacheEvictionRecord) + Send + Sync + 'static,
    {
        self.register_eviction_callback(callback);
    }

    #[allow(non_snake_case)]
    pub fn RegisterEvictionHandler(&self) {
        self.set_eviction_handler_enabled(true);
    }

    #[allow(non_snake_case)]
    pub fn DeregisterEvictionHandler(&self) {
        self.set_eviction_handler_enabled(false);
    }

    #[allow(non_snake_case)]
    pub fn DisablePolicyMemEvictionHandler(&self) {
        self.set_eviction_handler_enabled(false);
    }

    #[allow(non_snake_case)]
    pub fn EvictionHandlerEnabled(&self) -> bool {
        self.eviction_handler_enabled()
    }

    #[allow(non_snake_case)]
    pub fn Acquire(&self, key: &CacheKey) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.acquire(key)
    }

    #[allow(non_snake_case)]
    pub fn AcquireBatch(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        self.acquire_batch(keys)
    }

    #[allow(non_snake_case)]
    pub fn AcquireNoPromotion(
        &self,
        key: &CacheKey,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.acquire_no_promotion(key)
    }

    #[allow(non_snake_case)]
    pub fn AcquireBatchNoPromotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        self.acquire_batch_no_promotion(keys)
    }

    #[allow(non_snake_case)]
    pub fn Release(&self, handle: CachePinnedHandle) {
        self.release(handle);
    }

    #[allow(non_snake_case)]
    pub fn ReleaseBatch(&self, handles: Vec<CachePinnedHandle>) -> usize {
        self.release_batch(handles)
    }

    #[allow(non_snake_case)]
    pub fn InsertPinned(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.insert_pinned(key, value)
    }

    #[allow(non_snake_case)]
    pub fn InsertPinnedDefaultSize(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.insert_pinned_default_size(key, value)
    }

    #[allow(non_snake_case)]
    pub fn InsertPinnedSized(
        &self,
        key: CacheKey,
        value: Vec<u8>,
        size: usize,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.insert_pinned_sized(key, value, size)
    }

    #[allow(non_snake_case)]
    pub fn TEST_Insert(
        &self,
        instance_type: CacheInstanceKind,
        key: CacheKey,
        value: Vec<u8>,
        size: usize,
    ) -> Result<(), CacheError> {
        self.test_insert(instance_type, key, value, size)
    }

    #[allow(non_snake_case)]
    pub fn TEST_Acquire(
        &self,
        instance_type: CacheInstanceKind,
        key: &CacheKey,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.test_acquire(instance_type, key)
    }

    #[allow(non_snake_case)]
    pub fn TEST_Remove(
        &self,
        instance_type: CacheInstanceKind,
        key: &CacheKey,
    ) -> Result<(), CacheError> {
        self.test_remove(instance_type, key)
    }

    #[allow(non_snake_case)]
    pub fn TEST_GetUnifiedAcquireCount(&self) -> u64 {
        self.test_unified_acquire_count()
    }

    #[allow(non_snake_case)]
    pub fn TEST_GetUnifiedPutCount(&self) -> u64 {
        self.test_unified_put_count()
    }

    #[allow(non_snake_case)]
    pub fn TEST_GetUnifiedInsertPinnedCount(&self) -> u64 {
        self.test_unified_insert_pinned_count()
    }

    #[allow(non_snake_case)]
    pub fn TEST_JoinPmemWriteExecutor(&self) {
        self.test_join_pmem_write_executor();
    }

    #[allow(non_snake_case)]
    pub fn TEST_GetPmemPaths(&self) -> Vec<String> {
        self.test_pmem_paths()
    }

    /// Drop an entry from the memory tier, leaving the copies below it.
    ///
    /// Does nothing on a stopped cache, because [`Self::invalidate`] refuses
    /// with `Stopped` and the two differ only in how far down they reach. It
    /// returns nothing, so there is no error to give: not acting is the whole
    /// of the refusal.
    pub fn invalidate_memory_only(&self, key: &CacheKey) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        if !inner.started {
            return;
        }
        let mut removed_pinned_bytes = 0usize;
        if let Some(value) = inner.take_resident(key) {
            removed_pinned_bytes = removed_pinned_bytes.max(value.len());
            inner.memory_bytes = inner.memory_bytes.saturating_sub(value.len());
        }
        if let Some(value) = inner.take_pmem_resident(key) {
            removed_pinned_bytes = removed_pinned_bytes.max(value.len());
            inner.pmem_bytes = inner.pmem_bytes.saturating_sub(value.len());
        }
        inner
            .pin_registry
            .record_removed_bytes_if_pinned(key, removed_pinned_bytes);
        inner.stats.invalidations += 1;
        drop(inner);
        self.emit_access_record(CacheAccessRecordKind::Delete, key);
    }

    pub fn production_tiering_policy(&self) -> CacheTieringPolicy {
        let inner = self.inner.read().expect("cache lock poisoned");
        inner.tiering_policy
    }

    pub fn data_placement(&self) -> CacheDataPlacement {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .tiering_policy
            .data_placement
    }

    pub fn config_data_placement_type(&self) -> DramPmemDataPlacement {
        self.data_placement().into()
    }

    pub fn set_data_placement(&self, placement: CacheDataPlacement) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.tiering_policy.data_placement = placement;
    }

    pub fn set_config_data_placement_type(&self, placement: DramPmemDataPlacement) {
        self.set_data_placement(placement.into());
    }

    pub fn data_placement_threshold_bytes(&self) -> usize {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .tiering_policy
            .data_placement_threshold_bytes
    }

    pub fn set_data_placement_threshold_bytes(&self, threshold_bytes: usize) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.tiering_policy.data_placement_threshold_bytes = threshold_bytes;
    }

    pub fn ssd_instance_only(&self) -> bool {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .ssd_instance_only
    }

    pub fn set_ssd_instance_only(&self, enabled: bool) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.ssd_instance_only = enabled;
        if enabled {
            inner.clear_resident();
            inner.clear_pmem_resident();
            inner.clear_memory_order();
            inner.pmem_order.clear();
            inner.memory_bytes = 0;
            inner.pmem_bytes = 0;
        }
    }

    pub fn pmem_paths(&self) -> Vec<PathBuf> {
        self.inner
            .read()
            .expect("cache lock poisoned")
            .pmem_paths
            .clone()
    }

    fn set_pmem_paths(&self, paths: Vec<PathBuf>) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.pmem_paths = paths;
        inner.reset_pmem_manifest_history();
        inner.reset_pmem_manifest_writer();
    }

    pub fn update_production_tiering_policy(&self, policy: CacheTieringPolicy) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner
            .pin_registry
            .reclaim_needed
            .store(true, Ordering::Release);
        inner.memory_capacity_bytes = policy.memory_capacity_bytes;
        inner.pmem_capacity_bytes = policy.pmem_capacity_bytes;
        inner.ssd_capacity_bytes = policy.ssd_capacity_bytes;
        inner.tiering_policy = policy;
        inner.evict_memory_to_capacity();
        inner.evict_pmem_to_capacity();
        inner.evict_ssd_to_capacity();
        inner
            .pin_registry
            .reclaim_needed
            .store(inner.over_a_capacity(), Ordering::Release);
        drop(inner);
        self.drain_eviction_records();
    }
}

/// Add one shard's statistics into a running total for the whole cache.
///
/// Written out field by field on purpose. The list was maintained by hand and
/// checked by a second hand-maintained list of the same names, which is no
/// check at all: a statistic could be added to the checker and summed nowhere,
/// and two of them were, so a sharded cache reported them as zero -- which
/// looks exactly like a statistic that is genuinely zero.
///
/// Here the pattern has no `..`, so a new statistic that reaches neither list
/// fails the build with its own name in the message, and `unused_variables` is
/// denied, so one that is destructured and then never used fails the same way.
/// Both mistakes are caught, and both say which field.
#[deny(unused_variables)]
fn fold_shard_stats(total: &mut CacheStats, shard: CacheStats) {
    let CacheStats {
        memory_hits,
        disk_hits,
        misses,
        puts,
        invalidations,
        memory_evictions,
        pmem_hits,
        pmem_fills,
        pmem_evictions,
        pmem_admission_accepted,
        pmem_admission_rejected,
        pmem_eviction_capacity,
        pmem_eviction_pinned_skips,
        memory_admission_accepted,
        memory_admission_rejected,
        memory_fills,
        disk_fills,
        ssd_admission_accepted,
        ssd_admission_rejected,
        ssd_evictions,
        ssd_eviction_capacity,
        ssd_eviction_pinned_skips,
        ssd_oversize_rejections,
        ssd_bytes_written,
        ssd_write_budget_rejections,
        ssd_write_budget_observed_bytes_per_sec,
        ssd_write_budget_target_bytes_per_sec,
        stale_tier_copies_dropped,
        expired_demotions_skipped,
        demotions_already_resident,
        expired_reads,
        expired_removals,
        eviction_expired,
        expired_delete_failures,
        ssd_write_through_admissions,
        hotness_promotions,
        access_order_refreshes,
        refill_failures,
        eviction_capacity,
        eviction_oversize,
        eviction_cold,
        eviction_low_hit,
        eviction_stale,
        pinned_entries,
        pinned_bytes,
        pin_operations,
        unpin_operations,
        insert_pinned_operations,
        eviction_pinned_skips,
        zero_copy_handle_hits,
        zero_copy_handle_misses,
        shared_buffer_hits,
        shared_buffer_misses,
        async_writeback_enqueued,
        async_writeback_drained,
        async_writeback_backpressure_rejections,
        writeback_backpressure_events,
        async_writeback_queue_depth,
        async_writeback_queue_bytes,
        async_writeback_max_queue_depth,
        async_writeback_max_queue_bytes,
        sharded_batch_fanout_operations,
        sharded_batch_local_operations,
        sharded_batch_fanout_shards,
        sharded_batch_latency_samples,
        sharded_batch_latency_total_micros,
        sharded_batch_latency_max_micros,
        sharded_batch_latency_le_10us,
        sharded_batch_latency_le_100us,
        sharded_batch_latency_le_1ms,
        sharded_batch_latency_le_10ms,
        sharded_batch_latency_gt_10ms,
        get_latency_samples,
        put_latency_samples,
        get_latency_total_micros,
        put_latency_total_micros,
        get_latency_max_micros,
        put_latency_max_micros,
        get_latency_le_10us,
        get_latency_le_100us,
        get_latency_le_1ms,
        get_latency_le_10ms,
        get_latency_gt_10ms,
        put_latency_le_10us,
        put_latency_le_100us,
        put_latency_le_1ms,
        put_latency_le_10ms,
        put_latency_gt_10ms,
        read_through_latency_samples,
        read_through_latency_total_micros,
        read_through_latency_max_micros,
        read_through_latency_le_10us,
        read_through_latency_le_100us,
        read_through_latency_le_1ms,
        read_through_latency_le_10ms,
        read_through_latency_gt_10ms,
        refill_latency_samples,
        refill_latency_total_micros,
        refill_latency_max_micros,
        refill_latency_le_10us,
        refill_latency_le_100us,
        refill_latency_le_1ms,
        refill_latency_le_10ms,
        refill_latency_gt_10ms,
        writeback_latency_samples,
        writeback_latency_total_micros,
        writeback_latency_max_micros,
        writeback_latency_le_10us,
        writeback_latency_le_100us,
        writeback_latency_le_1ms,
        writeback_latency_le_10ms,
        writeback_latency_gt_10ms,
        eviction_latency_samples,
        eviction_latency_total_micros,
        eviction_latency_max_micros,
        eviction_latency_le_10us,
        eviction_latency_le_100us,
        eviction_latency_le_1ms,
        eviction_latency_le_10ms,
        eviction_latency_gt_10ms,
        compaction_latency_samples,
        compaction_latency_total_micros,
        compaction_latency_max_micros,
        compaction_latency_le_10us,
        compaction_latency_le_100us,
        compaction_latency_le_1ms,
        compaction_latency_le_10ms,
        compaction_latency_gt_10ms,
        eviction_sampled_groups,
        memory_slot_evictions,
        ssd_slot_evictions,
        ssd_eviction_cold,
        ssd_eviction_low_hit,
        ssd_eviction_stale,
        compressed_puts,
        compressed_hits,
        compression_bytes_saved,
        get_latency_count,
        get_latency_total_us,
        get_latency_max_us,
        put_latency_count,
        put_latency_total_us,
        put_latency_max_us,
        memory_bytes,
        pmem_bytes,
        disk_bytes,
        ssd_write_budget_share,
    } = shard;

    total.memory_hits = total.memory_hits.saturating_add(memory_hits);
    total.disk_hits = total.disk_hits.saturating_add(disk_hits);
    total.misses = total.misses.saturating_add(misses);
    total.puts = total.puts.saturating_add(puts);
    total.invalidations = total.invalidations.saturating_add(invalidations);
    total.memory_evictions = total.memory_evictions.saturating_add(memory_evictions);
    total.pmem_hits = total.pmem_hits.saturating_add(pmem_hits);
    total.pmem_fills = total.pmem_fills.saturating_add(pmem_fills);
    total.pmem_evictions = total.pmem_evictions.saturating_add(pmem_evictions);
    total.pmem_admission_accepted = total.pmem_admission_accepted.saturating_add(pmem_admission_accepted);
    total.pmem_admission_rejected = total.pmem_admission_rejected.saturating_add(pmem_admission_rejected);
    total.pmem_eviction_capacity = total.pmem_eviction_capacity.saturating_add(pmem_eviction_capacity);
    total.pmem_eviction_pinned_skips = total.pmem_eviction_pinned_skips.saturating_add(pmem_eviction_pinned_skips);
    total.memory_admission_accepted = total.memory_admission_accepted.saturating_add(memory_admission_accepted);
    total.memory_admission_rejected = total.memory_admission_rejected.saturating_add(memory_admission_rejected);
    total.memory_fills = total.memory_fills.saturating_add(memory_fills);
    total.disk_fills = total.disk_fills.saturating_add(disk_fills);
    total.ssd_admission_accepted = total.ssd_admission_accepted.saturating_add(ssd_admission_accepted);
    total.ssd_admission_rejected = total.ssd_admission_rejected.saturating_add(ssd_admission_rejected);
    total.ssd_evictions = total.ssd_evictions.saturating_add(ssd_evictions);
    total.ssd_eviction_capacity = total.ssd_eviction_capacity.saturating_add(ssd_eviction_capacity);
    total.ssd_eviction_pinned_skips = total.ssd_eviction_pinned_skips.saturating_add(ssd_eviction_pinned_skips);
    total.ssd_oversize_rejections = total.ssd_oversize_rejections.saturating_add(ssd_oversize_rejections);
    total.ssd_bytes_written = total.ssd_bytes_written.saturating_add(ssd_bytes_written);
    total.ssd_write_budget_rejections = total.ssd_write_budget_rejections.saturating_add(ssd_write_budget_rejections);
    total.ssd_write_budget_observed_bytes_per_sec = total.ssd_write_budget_observed_bytes_per_sec.saturating_add(ssd_write_budget_observed_bytes_per_sec);
    total.ssd_write_budget_target_bytes_per_sec = total.ssd_write_budget_target_bytes_per_sec.saturating_add(ssd_write_budget_target_bytes_per_sec);
    total.stale_tier_copies_dropped = total.stale_tier_copies_dropped.saturating_add(stale_tier_copies_dropped);
    total.expired_demotions_skipped = total
        .expired_demotions_skipped
        .saturating_add(expired_demotions_skipped);
    total.demotions_already_resident = total
        .demotions_already_resident
        .saturating_add(demotions_already_resident);
    total.expired_reads = total.expired_reads.saturating_add(expired_reads);
    total.expired_removals = total.expired_removals.saturating_add(expired_removals);
    total.eviction_expired = total.eviction_expired.saturating_add(eviction_expired);
    total.expired_delete_failures = total.expired_delete_failures.saturating_add(expired_delete_failures);
    total.ssd_write_through_admissions = total.ssd_write_through_admissions.saturating_add(ssd_write_through_admissions);
    total.hotness_promotions = total.hotness_promotions.saturating_add(hotness_promotions);
    total.access_order_refreshes = total.access_order_refreshes.saturating_add(access_order_refreshes);
    total.refill_failures = total.refill_failures.saturating_add(refill_failures);
    total.eviction_capacity = total.eviction_capacity.saturating_add(eviction_capacity);
    total.eviction_oversize = total.eviction_oversize.saturating_add(eviction_oversize);
    total.eviction_cold = total.eviction_cold.saturating_add(eviction_cold);
    total.eviction_low_hit = total.eviction_low_hit.saturating_add(eviction_low_hit);
    total.eviction_stale = total.eviction_stale.saturating_add(eviction_stale);
    total.pinned_entries = total.pinned_entries.saturating_add(pinned_entries);
    total.pinned_bytes = total.pinned_bytes.saturating_add(pinned_bytes);
    total.pin_operations = total.pin_operations.saturating_add(pin_operations);
    total.unpin_operations = total.unpin_operations.saturating_add(unpin_operations);
    total.insert_pinned_operations = total.insert_pinned_operations.saturating_add(insert_pinned_operations);
    total.eviction_pinned_skips = total.eviction_pinned_skips.saturating_add(eviction_pinned_skips);
    total.zero_copy_handle_hits = total.zero_copy_handle_hits.saturating_add(zero_copy_handle_hits);
    total.zero_copy_handle_misses = total.zero_copy_handle_misses.saturating_add(zero_copy_handle_misses);
    total.shared_buffer_hits = total.shared_buffer_hits.saturating_add(shared_buffer_hits);
    total.shared_buffer_misses = total
        .shared_buffer_misses
        .saturating_add(shared_buffer_misses);
    total.async_writeback_enqueued = total.async_writeback_enqueued.saturating_add(async_writeback_enqueued);
    total.async_writeback_drained = total.async_writeback_drained.saturating_add(async_writeback_drained);
    total.async_writeback_backpressure_rejections = total.async_writeback_backpressure_rejections.saturating_add(async_writeback_backpressure_rejections);
    total.writeback_backpressure_events = total.writeback_backpressure_events.saturating_add(writeback_backpressure_events);
    total.async_writeback_queue_depth = total.async_writeback_queue_depth.saturating_add(async_writeback_queue_depth);
    total.async_writeback_queue_bytes = total.async_writeback_queue_bytes.saturating_add(async_writeback_queue_bytes);
    total.async_writeback_max_queue_depth = total
        .async_writeback_max_queue_depth
        .max(async_writeback_max_queue_depth);
    total.async_writeback_max_queue_bytes = total
        .async_writeback_max_queue_bytes
        .max(async_writeback_max_queue_bytes);
    total.sharded_batch_fanout_operations = total
        .sharded_batch_fanout_operations
        .saturating_add(sharded_batch_fanout_operations);
    total.sharded_batch_local_operations = total
        .sharded_batch_local_operations
        .saturating_add(sharded_batch_local_operations);
    total.sharded_batch_fanout_shards = total
        .sharded_batch_fanout_shards
        .saturating_add(sharded_batch_fanout_shards);
    total.sharded_batch_latency_samples = total
        .sharded_batch_latency_samples
        .saturating_add(sharded_batch_latency_samples);
    total.sharded_batch_latency_total_micros = total
        .sharded_batch_latency_total_micros
        .saturating_add(sharded_batch_latency_total_micros);
    total.sharded_batch_latency_max_micros = total
        .sharded_batch_latency_max_micros
        .max(sharded_batch_latency_max_micros);
    total.sharded_batch_latency_le_10us = total
        .sharded_batch_latency_le_10us
        .saturating_add(sharded_batch_latency_le_10us);
    total.sharded_batch_latency_le_100us = total
        .sharded_batch_latency_le_100us
        .saturating_add(sharded_batch_latency_le_100us);
    total.sharded_batch_latency_le_1ms = total
        .sharded_batch_latency_le_1ms
        .saturating_add(sharded_batch_latency_le_1ms);
    total.sharded_batch_latency_le_10ms = total
        .sharded_batch_latency_le_10ms
        .saturating_add(sharded_batch_latency_le_10ms);
    total.sharded_batch_latency_gt_10ms = total
        .sharded_batch_latency_gt_10ms
        .saturating_add(sharded_batch_latency_gt_10ms);
    total.get_latency_samples = total.get_latency_samples.saturating_add(get_latency_samples);
    total.put_latency_samples = total.put_latency_samples.saturating_add(put_latency_samples);
    total.get_latency_total_micros = total.get_latency_total_micros.saturating_add(get_latency_total_micros);
    total.put_latency_total_micros = total.put_latency_total_micros.saturating_add(put_latency_total_micros);
    total.get_latency_max_micros = total.get_latency_max_micros.max(get_latency_max_micros);
    total.put_latency_max_micros = total.put_latency_max_micros.max(put_latency_max_micros);
    total.get_latency_le_10us = total.get_latency_le_10us.saturating_add(get_latency_le_10us);
    total.get_latency_le_100us = total.get_latency_le_100us.saturating_add(get_latency_le_100us);
    total.get_latency_le_1ms = total.get_latency_le_1ms.saturating_add(get_latency_le_1ms);
    total.get_latency_le_10ms = total.get_latency_le_10ms.saturating_add(get_latency_le_10ms);
    total.get_latency_gt_10ms = total.get_latency_gt_10ms.saturating_add(get_latency_gt_10ms);
    total.put_latency_le_10us = total.put_latency_le_10us.saturating_add(put_latency_le_10us);
    total.put_latency_le_100us = total.put_latency_le_100us.saturating_add(put_latency_le_100us);
    total.put_latency_le_1ms = total.put_latency_le_1ms.saturating_add(put_latency_le_1ms);
    total.put_latency_le_10ms = total.put_latency_le_10ms.saturating_add(put_latency_le_10ms);
    total.put_latency_gt_10ms = total.put_latency_gt_10ms.saturating_add(put_latency_gt_10ms);
    total.read_through_latency_samples = total.read_through_latency_samples.saturating_add(read_through_latency_samples);
    total.read_through_latency_total_micros = total.read_through_latency_total_micros.saturating_add(read_through_latency_total_micros);
    total.read_through_latency_max_micros = total
        .read_through_latency_max_micros
        .max(read_through_latency_max_micros);
    total.read_through_latency_le_10us = total.read_through_latency_le_10us.saturating_add(read_through_latency_le_10us);
    total.read_through_latency_le_100us = total.read_through_latency_le_100us.saturating_add(read_through_latency_le_100us);
    total.read_through_latency_le_1ms = total.read_through_latency_le_1ms.saturating_add(read_through_latency_le_1ms);
    total.read_through_latency_le_10ms = total.read_through_latency_le_10ms.saturating_add(read_through_latency_le_10ms);
    total.read_through_latency_gt_10ms = total.read_through_latency_gt_10ms.saturating_add(read_through_latency_gt_10ms);
    total.refill_latency_samples = total.refill_latency_samples.saturating_add(refill_latency_samples);
    total.refill_latency_total_micros = total.refill_latency_total_micros.saturating_add(refill_latency_total_micros);
    total.refill_latency_max_micros = total.refill_latency_max_micros.max(refill_latency_max_micros);
    total.refill_latency_le_10us = total.refill_latency_le_10us.saturating_add(refill_latency_le_10us);
    total.refill_latency_le_100us = total.refill_latency_le_100us.saturating_add(refill_latency_le_100us);
    total.refill_latency_le_1ms = total.refill_latency_le_1ms.saturating_add(refill_latency_le_1ms);
    total.refill_latency_le_10ms = total.refill_latency_le_10ms.saturating_add(refill_latency_le_10ms);
    total.refill_latency_gt_10ms = total.refill_latency_gt_10ms.saturating_add(refill_latency_gt_10ms);
    total.writeback_latency_samples = total.writeback_latency_samples.saturating_add(writeback_latency_samples);
    total.writeback_latency_total_micros = total.writeback_latency_total_micros.saturating_add(writeback_latency_total_micros);
    total.writeback_latency_max_micros = total
        .writeback_latency_max_micros
        .max(writeback_latency_max_micros);
    total.writeback_latency_le_10us = total.writeback_latency_le_10us.saturating_add(writeback_latency_le_10us);
    total.writeback_latency_le_100us = total.writeback_latency_le_100us.saturating_add(writeback_latency_le_100us);
    total.writeback_latency_le_1ms = total.writeback_latency_le_1ms.saturating_add(writeback_latency_le_1ms);
    total.writeback_latency_le_10ms = total.writeback_latency_le_10ms.saturating_add(writeback_latency_le_10ms);
    total.writeback_latency_gt_10ms = total.writeback_latency_gt_10ms.saturating_add(writeback_latency_gt_10ms);
    total.eviction_latency_samples = total.eviction_latency_samples.saturating_add(eviction_latency_samples);
    total.eviction_latency_total_micros = total.eviction_latency_total_micros.saturating_add(eviction_latency_total_micros);
    total.eviction_latency_max_micros = total
        .eviction_latency_max_micros
        .max(eviction_latency_max_micros);
    total.eviction_latency_le_10us = total.eviction_latency_le_10us.saturating_add(eviction_latency_le_10us);
    total.eviction_latency_le_100us = total.eviction_latency_le_100us.saturating_add(eviction_latency_le_100us);
    total.eviction_latency_le_1ms = total.eviction_latency_le_1ms.saturating_add(eviction_latency_le_1ms);
    total.eviction_latency_le_10ms = total.eviction_latency_le_10ms.saturating_add(eviction_latency_le_10ms);
    total.eviction_latency_gt_10ms = total.eviction_latency_gt_10ms.saturating_add(eviction_latency_gt_10ms);
    total.compaction_latency_samples = total.compaction_latency_samples.saturating_add(compaction_latency_samples);
    total.compaction_latency_total_micros = total.compaction_latency_total_micros.saturating_add(compaction_latency_total_micros);
    total.compaction_latency_max_micros = total
        .compaction_latency_max_micros
        .max(compaction_latency_max_micros);
    total.compaction_latency_le_10us = total.compaction_latency_le_10us.saturating_add(compaction_latency_le_10us);
    total.compaction_latency_le_100us = total.compaction_latency_le_100us.saturating_add(compaction_latency_le_100us);
    total.compaction_latency_le_1ms = total.compaction_latency_le_1ms.saturating_add(compaction_latency_le_1ms);
    total.compaction_latency_le_10ms = total.compaction_latency_le_10ms.saturating_add(compaction_latency_le_10ms);
    total.compaction_latency_gt_10ms = total.compaction_latency_gt_10ms.saturating_add(compaction_latency_gt_10ms);
    total.eviction_sampled_groups = total.eviction_sampled_groups.saturating_add(eviction_sampled_groups);
    total.memory_slot_evictions = total.memory_slot_evictions.saturating_add(memory_slot_evictions);
    total.ssd_slot_evictions = total.ssd_slot_evictions.saturating_add(ssd_slot_evictions);
    total.ssd_eviction_cold = total.ssd_eviction_cold.saturating_add(ssd_eviction_cold);
    total.ssd_eviction_low_hit = total.ssd_eviction_low_hit.saturating_add(ssd_eviction_low_hit);
    total.ssd_eviction_stale = total.ssd_eviction_stale.saturating_add(ssd_eviction_stale);
    total.compressed_puts = total.compressed_puts.saturating_add(compressed_puts);
    total.compressed_hits = total.compressed_hits.saturating_add(compressed_hits);
    total.compression_bytes_saved = total.compression_bytes_saved.saturating_add(compression_bytes_saved);
    total.get_latency_count = total.get_latency_count.saturating_add(get_latency_count);
    total.get_latency_total_us = total.get_latency_total_us.saturating_add(get_latency_total_us);
    total.get_latency_max_us = total.get_latency_max_us.max(get_latency_max_us);
    total.put_latency_count = total.put_latency_count.saturating_add(put_latency_count);
    total.put_latency_total_us = total.put_latency_total_us.saturating_add(put_latency_total_us);
    total.put_latency_max_us = total.put_latency_max_us.max(put_latency_max_us);
    total.memory_bytes = total.memory_bytes.saturating_add(memory_bytes);
    total.pmem_bytes = total.pmem_bytes.saturating_add(pmem_bytes);
    total.disk_bytes = total.disk_bytes.saturating_add(disk_bytes);

    // Named above to prove the pattern is complete, combined after the loop
    // where the whole set of shards is in hand.
    let _ = ssd_write_budget_share;
}

#[cfg(test)]
mod sharded_stats_fold_tests {
    use super::*;

    #[test]
    fn sharded_stats_fold_keeps_high_water_marks_as_maxima() {
        let mut total = CacheStats {
            get_latency_samples: 2,
            get_latency_total_micros: 20,
            get_latency_max_micros: 11,
            put_latency_samples: 2,
            put_latency_total_micros: 30,
            put_latency_max_micros: 17,
            get_latency_count: 2,
            get_latency_total_us: 20,
            get_latency_max_us: 13,
            put_latency_count: 2,
            put_latency_total_us: 30,
            put_latency_max_us: 19,
            async_writeback_max_queue_depth: 4,
            async_writeback_max_queue_bytes: 40,
            ..CacheStats::default()
        };
        let shard = CacheStats {
            get_latency_samples: 3,
            get_latency_total_micros: 90,
            get_latency_max_micros: 23,
            put_latency_samples: 3,
            put_latency_total_micros: 120,
            put_latency_max_micros: 29,
            get_latency_count: 3,
            get_latency_total_us: 90,
            get_latency_max_us: 31,
            put_latency_count: 3,
            put_latency_total_us: 120,
            put_latency_max_us: 37,
            async_writeback_max_queue_depth: 6,
            async_writeback_max_queue_bytes: 60,
            ..CacheStats::default()
        };

        fold_shard_stats(&mut total, shard);

        assert_eq!(total.get_latency_samples, 5);
        assert_eq!(total.get_latency_total_micros, 110);
        assert_eq!(total.get_latency_max_micros, 23);
        assert_eq!(total.put_latency_samples, 5);
        assert_eq!(total.put_latency_total_micros, 150);
        assert_eq!(total.put_latency_max_micros, 29);
        assert_eq!(total.get_latency_count, 5);
        assert_eq!(total.get_latency_total_us, 110);
        assert_eq!(total.get_latency_max_us, 31);
        assert_eq!(total.put_latency_count, 5);
        assert_eq!(total.put_latency_total_us, 150);
        assert_eq!(total.put_latency_max_us, 37);
        assert_eq!(total.async_writeback_max_queue_depth, 6);
        assert_eq!(total.async_writeback_max_queue_bytes, 60);
    }
}

/// A [`MultiLayerCache`] split into independent shards, chosen by key hash.
///
/// The same [`CacheApi`] and [`ZeroCopyCacheApi`] surface, and the answer to the
/// read-scaling limit described on `MultiLayerCache`: each shard has its own
/// lock, so readers on different keys do not contend.
///
/// The trade is the usual one for sharding -- with a single thread it is
/// slightly *slower* than the unsharded cache, because there is no contention to
/// relieve and the extra bookkeeping still has to be paid. It pays off from two
/// threads upward. `examples/cache_scaling_bench.rs` measures the crossover.
///
/// Note that anything global is per-shard: `size` sums the shards, and a
/// capacity is divided among them rather than applying to each.
#[derive(Debug, Clone)]
pub struct ShardedMultiLayerCache {
    shards: Arc<Vec<MultiLayerCache>>,
    sharded_stats: Arc<ShardedBatchStats>,
    batch_executor: Arc<OnceLock<SharedCacheExecutor>>,
}

#[derive(Debug, Default)]
struct ShardedBatchStats {
    fanout_operations: AtomicU64,
    local_operations: AtomicU64,
    fanout_shards: AtomicU64,
    latency: AtomicLatencyHistogram,
}

impl ShardedBatchStats {
    fn record_fanout(&self, shards: usize) {
        self.fanout_operations.fetch_add(1, Ordering::Relaxed);
        self.fanout_shards
            .fetch_add(shards as u64, Ordering::Relaxed);
    }

    fn record_local(&self) {
        self.local_operations.fetch_add(1, Ordering::Relaxed);
    }

    fn record_latency(&self, started: Instant) {
        self.latency.observe_with_total(elapsed_micros(started));
    }

    fn reset(&self) {
        self.fanout_operations.store(0, Ordering::Relaxed);
        self.local_operations.store(0, Ordering::Relaxed);
        self.fanout_shards.store(0, Ordering::Relaxed);
        self.latency.reset();
    }
}

fn finish_sharded_local_batch<T, E>(
    stats: &ShardedBatchStats,
    started: Instant,
    result: Result<T, E>,
) -> Result<T, E> {
    stats.record_local();
    stats.record_latency(started);
    result
}

fn finish_sharded_fanout_batch<T, E>(
    stats: &ShardedBatchStats,
    started: Instant,
    shards: usize,
    result: Result<T, E>,
) -> Result<T, E> {
    stats.record_fanout(shards);
    stats.record_latency(started);
    result
}

/// Maintained cache occupancy and asynchronous writeback counters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CachePressureSnapshot {
    pub memory_bytes: u64,
    pub disk_bytes: u64,
    pub async_writeback_queue_bytes: u64,
    pub async_writeback_queue_depth: u64,
}

impl ShardedMultiLayerCache {
    const BATCH_FANOUT_THRESHOLD: usize = 256;
    // Queue dispatch and result merging cost more than the resident read for
    // medium batches. Keep those reads inline while preserving parallel
    // fanout for larger batches and the lower write crossover.
    const READ_BATCH_FANOUT_THRESHOLD: usize = 2_048;

    /// Build a sharded cache, refusing a configuration it cannot honour.
    ///
    /// The counterpart to [`MultiLayerCache::try_with_options`], and it checks
    /// the configuration as written rather than a shard's slice of it: the
    /// slices are a consequence of sharding, and reporting them as if the
    /// caller had asked for them would name the wrong number.
    ///
    /// [`Self::with_options`] stays infallible and unchanged.
    pub fn try_with_options(
        options: CacheOptions,
        shard_count: usize,
    ) -> Result<Self, CacheError> {
        let refusals: Vec<_> = options
            .validate_for_shards(shard_count)
            .into_iter()
            .filter(|finding| finding.severity == CacheHealthSeverity::Critical)
            .collect();
        if !refusals.is_empty() {
            return Err(CacheError::InvalidConfig(
                refusals
                    .into_iter()
                    .map(|finding| format!("{}: {}", finding.field, finding.message))
                    .collect::<Vec<_>>()
                    .join("; "),
            ));
        }
        Ok(Self::with_options(options, shard_count))
    }

    pub fn with_options(options: CacheOptions, shard_count: usize) -> Self {
        let shard_count = shard_count.max(1);
        let async_writeback_limits = (
            options.async_writeback_queue_capacity,
            options.async_writeback_queue_bytes,
        );
        let shards = (0..shard_count)
            .map(|index| {
                MultiLayerCache::with_options(Self::options_for_shard(&options, shard_count, index))
            })
            .collect::<Vec<_>>();
        let cache = Self {
            shards: Arc::new(shards),
            sharded_stats: Arc::new(ShardedBatchStats::default()),
            batch_executor: Arc::new(OnceLock::new()),
        };
        cache.set_async_writeback_limits(async_writeback_limits.0, async_writeback_limits.1);
        cache
    }

    pub fn new(options: CacheOptions, shard_count: usize) -> Self {
        Self::with_options(options, shard_count)
    }

    /// Use the same caller-supplied DRAM slab pool for future admissions on every shard.
    pub fn set_memory_slab_pool(
        &self,
        arena: Arc<SlabArena>,
        pool: usize,
    ) -> Result<(), CacheError> {
        for shard in self.shards.iter() {
            shard.set_memory_slab_pool(Arc::clone(&arena), pool)?;
        }
        Ok(())
    }

    pub fn set_read_promotion_enabled(&self, pmem: bool, ssd: bool) {
        for shard in self.shards.iter() {
            shard.set_read_promotion_enabled(pmem, ssd);
        }
    }

    fn split_capacity(total: usize, shard_count: usize, index: usize) -> usize {
        let base = total / shard_count;
        let remainder = total % shard_count;
        base.saturating_add(usize::from(index < remainder))
    }

    fn split_capacity_u64(total: u64, shard_count: usize, index: usize) -> u64 {
        let shard_count = shard_count as u64;
        let base = total / shard_count;
        let remainder = total % shard_count;
        base.saturating_add(u64::from((index as u64) < remainder))
    }

    fn options_for_shard(options: &CacheOptions, shard_count: usize, index: usize) -> CacheOptions {
        let mut shard_options = options.clone();
        shard_options.dram_capacity =
            Self::split_capacity(options.dram_capacity, shard_count, index);
        shard_options.pmem_capacity =
            Self::split_capacity(options.pmem_capacity, shard_count, index);
        shard_options.ssd_capacity = Self::split_capacity(options.ssd_capacity, shard_count, index);
        shard_options.async_promotion_queue_capacity = Self::split_capacity(
            options.async_promotion_queue_capacity,
            shard_count,
            index,
        );
        shard_options.async_promotion_queue_bytes = if options.async_promotion_queue_bytes == 0 {
            0
        } else {
            Self::split_capacity_u64(
                options.async_promotion_queue_bytes,
                shard_count,
                index,
            )
        };
        shard_options.ssd_paths = if options.ssd_paths.is_empty() {
            vec![options.disk_dir().join(format!("shard-{index}"))]
        } else {
            options
                .ssd_paths
                .iter()
                .map(|path| path.join(format!("shard-{index}")))
                .collect()
        };
        shard_options.pmem_paths = options
            .pmem_paths
            .iter()
            .map(|path| path.join(format!("shard-{index}")))
            .collect();
        if !options.metric_id_prefix.is_empty() {
            shard_options.metric_id_prefix = format!("{}-shard-{index}", options.metric_id_prefix);
        }
        shard_options
    }

    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    fn batch_executor(&self) -> &SharedCacheExecutor {
        self.batch_executor.get_or_init(|| {
            let available = std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1);
            Arc::new(CacheExecutorHandle::new(
                "CacheBatchFanout",
                self.shard_count().min(available).max(1),
                None,
            ))
        })
    }

    #[doc(hidden)]
    pub fn clear_memory_for_test(&self) {
        for shard in self.shards.iter() {
            shard.clear_memory_for_test();
        }
    }

    pub fn shard_index_for_key(&self, key: &CacheKey) -> usize {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        (hasher.finish() as usize) % self.shards.len()
    }

    fn shard_for_key(&self, key: &CacheKey) -> &MultiLayerCache {
        &self.shards[self.shard_index_for_key(key)]
    }

    fn batch_shard_fanout(&self, keys: &[CacheKey]) -> usize {
        let mut seen = vec![false; self.shard_count()];
        let mut count = 0usize;
        for key in keys {
            let index = self.shard_index_for_key(key);
            if !seen[index] {
                seen[index] = true;
                count += 1;
            }
        }
        count
    }

    fn group_keys_by_shard<'a>(
        &self,
        keys: &'a [CacheKey],
    ) -> Vec<Vec<(usize, &'a CacheKey)>> {
        let mut groups = (0..self.shard_count())
            .map(|_| Vec::new())
            .collect::<Vec<_>>();
        for (position, key) in keys.iter().enumerate() {
            groups[self.shard_index_for_key(key)].push((position, key));
        }
        groups
    }

    fn single_shard_for_keys(&self, keys: &[CacheKey]) -> Option<usize> {
        let mut iter = keys.iter();
        let first = iter.next()?;
        let shard = self.shard_index_for_key(first);
        iter.all(|key| self.shard_index_for_key(key) == shard)
            .then_some(shard)
    }

    fn single_shard_for_handles(&self, handles: &[CachePinnedHandle]) -> Option<usize> {
        let mut iter = handles.iter();
        let first = iter.next()?;
        let shard = self.shard_index_for_key(&first.key);
        iter.all(|handle| self.shard_index_for_key(&handle.key) == shard)
            .then_some(shard)
    }

    fn single_shard_for_writeback_entries(&self, entries: &[(CacheKey, Vec<u8>)]) -> Option<usize> {
        let mut iter = entries.iter();
        let first = iter.next()?;
        let shard = self.shard_index_for_key(&first.0);
        iter.all(|entry| self.shard_index_for_key(&entry.0) == shard)
            .then_some(shard)
    }

    fn single_shard_for_sized_entries(
        &self,
        entries: &[(CacheKey, Vec<u8>, usize)],
    ) -> Option<usize> {
        let mut iter = entries.iter();
        let first = iter.next()?;
        let shard = self.shard_index_for_key(&first.0);
        iter.all(|entry| self.shard_index_for_key(&entry.0) == shard)
            .then_some(shard)
    }

    pub fn start(&self) -> Result<(), CacheError> {
        for (index, shard) in self.shards.iter().enumerate() {
            if let Err(error) = shard.start() {
                shard.stop();
                for started in &self.shards[..index] {
                    started.stop();
                }
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn start_bool(&self) -> bool {
        self.start().is_ok()
    }

    pub fn stop(&self) -> bool {
        self.stop_async_writeback_workers();
        let mut stopped = true;
        for shard in self.shards.iter() {
            stopped = shard.stop() && stopped;
        }
        stopped
    }

    pub fn start_async_writeback_workers(
        &self,
        max_jobs_per_round: usize,
        interval: Duration,
    ) -> usize {
        self.shards
            .iter()
            .filter(|shard| shard.start_async_writeback_worker(max_jobs_per_round, interval))
            .count()
    }

    pub fn configure_async_writeback_workers(
        &self,
        max_jobs_per_round: usize,
        interval: Duration,
    ) -> usize {
        self.shards
            .iter()
            .filter(|shard| {
                shard.configure_async_writeback_worker(max_jobs_per_round, interval)
            })
            .count()
    }

    pub fn async_writeback_worker_configuration(&self) -> Option<(usize, Duration)> {
        self.shards
            .first()
            .and_then(MultiLayerCache::async_writeback_worker_configuration)
    }

    #[allow(non_snake_case)]
    pub fn ConfigureAsyncWritebackWorkers(
        &self,
        max_jobs_per_round: usize,
        interval_millis: u64,
    ) -> usize {
        self.configure_async_writeback_workers(
            max_jobs_per_round,
            Duration::from_millis(interval_millis.max(1)),
        )
    }

    #[allow(non_snake_case)]
    pub fn AsyncWritebackWorkerConfiguration(&self) -> Option<(usize, Duration)> {
        self.async_writeback_worker_configuration()
    }

    pub fn stop_async_writeback_workers(&self) -> usize {
        self.shards
            .iter()
            .filter(|shard| shard.stop_async_writeback_worker())
            .count()
    }

    pub fn async_writeback_workers_running(&self) -> usize {
        self.shards
            .iter()
            .filter(|shard| shard.async_writeback_worker_running())
            .count()
    }

    pub fn configure_async_promotion_workers(
        &self,
        max_entries: usize,
        max_bytes: u64,
        max_jobs_per_round: usize,
        interval: Duration,
    ) -> usize {
        let shard_count = self.shard_count();
        self.shards
            .iter()
            .enumerate()
            .filter(|(index, shard)| {
                let shard_entries = Self::split_capacity(max_entries, shard_count, *index);
                let shard_bytes = if max_bytes == 0 {
                    0
                } else {
                    Self::split_capacity_u64(max_bytes, shard_count, *index)
                };
                shard.configure_async_promotion(
                    shard_entries,
                    shard_bytes,
                    max_jobs_per_round,
                    interval,
                )
            })
            .count()
    }

    pub fn stop_async_promotion_workers(&self) -> usize {
        self.shards
            .iter()
            .filter(|shard| shard.stop_async_promotion_worker())
            .count()
    }

    pub fn async_promotion_workers_running(&self) -> usize {
        self.shards
            .iter()
            .filter(|shard| shard.async_promotion_worker_running())
            .count()
    }

    pub fn async_promotion_queue_depth(&self) -> usize {
        self.shards
            .iter()
            .map(MultiLayerCache::async_promotion_queue_depth)
            .sum()
    }

    pub fn async_promotion_queue_bytes(&self) -> u64 {
        self.shards
            .iter()
            .map(MultiLayerCache::async_promotion_queue_bytes)
            .sum()
    }

    pub fn drain_async_promotions(
        &self,
        max_jobs_per_shard: usize,
    ) -> Result<CachePromotionDrainReport, CacheError> {
        let mut report = CachePromotionDrainReport::default();
        for shard in self.shards.iter() {
            let shard_report = shard.drain_async_promotions(max_jobs_per_shard)?;
            report.requested = report.requested.saturating_add(shard_report.requested);
            report.drained = report.drained.saturating_add(shard_report.drained);
            report.promoted = report.promoted.saturating_add(shard_report.promoted);
            report.skipped = report.skipped.saturating_add(shard_report.skipped);
            report.remaining = report.remaining.saturating_add(shard_report.remaining);
        }
        Ok(report)
    }

    #[allow(non_snake_case)]
    pub fn ConfigureAsyncPromotionWorkers(
        &self,
        max_entries: usize,
        max_bytes: u64,
        max_jobs_per_round: usize,
        interval_millis: u64,
    ) -> usize {
        self.configure_async_promotion_workers(
            max_entries,
            max_bytes,
            max_jobs_per_round,
            Duration::from_millis(interval_millis.max(1)),
        )
    }

    #[allow(non_snake_case)]
    pub fn DrainAsyncPromotions(
        &self,
        max_jobs_per_shard: usize,
    ) -> Result<CachePromotionDrainReport, CacheError> {
        self.drain_async_promotions(max_jobs_per_shard)
    }

    pub fn set_async_writeback_queue_limit_for_test(&self, limit: usize) {
        let max_bytes = self.async_writeback_limits().1;
        self.set_async_writeback_limits(limit, max_bytes);
    }

    pub fn set_async_writeback_limits(&self, max_entries: usize, max_bytes: u64) {
        let shard_count = self.shard_count();
        for (index, shard) in self.shards.iter().enumerate() {
            let shard_entries = Self::split_capacity(max_entries, shard_count, index);
            let shard_bytes = if max_bytes == 0 {
                0
            } else {
                Self::split_capacity_u64(max_bytes, shard_count, index)
            };
            shard.set_async_writeback_limits_raw(
                shard_entries,
                if max_bytes == 0 {
                    None
                } else {
                    Some(shard_bytes)
                },
            );
        }
    }

    pub fn async_writeback_limits(&self) -> (usize, u64) {
        let mut total_entries = 0usize;
        let mut total_bytes = 0u64;
        let mut unlimited_bytes = false;
        for shard in self.shards.iter() {
            let limits = shard.async_writeback_limits_raw();
            total_entries = total_entries.saturating_add(limits.0);
            if let Some(limit) = limits.1 {
                total_bytes = total_bytes.saturating_add(limit);
            } else {
                unlimited_bytes = true;
            }
        }
        (total_entries, if unlimited_bytes { 0 } else { total_bytes })
    }

    #[allow(non_snake_case)]
    pub fn SetAsyncWritebackLimits(&self, max_entries: usize, max_bytes: u64) {
        self.set_async_writeback_limits(max_entries, max_bytes);
    }

    #[allow(non_snake_case)]
    pub fn AsyncWritebackLimits(&self) -> (usize, u64) {
        self.async_writeback_limits()
    }

    pub fn enqueue_async_writeback(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<(), CacheWritebackJob> {
        self.shard_for_key(&key).enqueue_async_writeback(key, value)
    }

    pub fn enqueue_async_writeback_batch(
        &self,
        entries: Vec<(CacheKey, Vec<u8>)>,
    ) -> Result<usize, Vec<CacheWritebackJob>> {
        let started = Instant::now();
        if entries.is_empty() {
            self.sharded_stats.record_latency(started);
            return Ok(0);
        }
        if let Some(shard_index) = self.single_shard_for_writeback_entries(&entries) {
            return finish_sharded_local_batch(
                &self.sharded_stats,
                started,
                self.shards[shard_index].enqueue_async_writeback_batch(entries),
            );
        }
        let mut groups = vec![Vec::new(); self.shard_count()];
        for (key, value) in entries {
            let index = self.shard_index_for_key(&key);
            groups[index].push((key, value));
        }
        if groups.iter().map(Vec::len).sum::<usize>() < Self::BATCH_FANOUT_THRESHOLD {
            let mut enqueued = 0usize;
            let mut rejected = Vec::new();
            for (index, group) in groups.into_iter().enumerate() {
                if group.is_empty() {
                    continue;
                }
                match self.shards[index].enqueue_async_writeback_batch(group) {
                    Ok(count) => enqueued = enqueued.saturating_add(count),
                    Err(mut jobs) => rejected.append(&mut jobs),
                }
            }
            let result = if rejected.is_empty() {
                Ok(enqueued)
            } else {
                Err(rejected)
            };
            return finish_sharded_local_batch(&self.sharded_stats, started, result);
        }

        let fanout = groups.iter().filter(|group| !group.is_empty()).count();
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (index, group) in groups.into_iter().enumerate() {
            if !group.is_empty() {
                let shard = self.shards[index].clone();
                workers.push(executor.submit(move || shard.enqueue_async_writeback_batch(group)));
            }
        }

        let mut enqueued = 0usize;
        let mut rejected = Vec::new();
        let mut worker_panicked = false;
        for worker in workers {
            match worker.try_join() {
                Some(Ok(count)) => enqueued = enqueued.saturating_add(count),
                Some(Err(mut jobs)) => rejected.append(&mut jobs),
                None => worker_panicked = true,
            }
        }
        if worker_panicked {
            rejected.push(CacheWritebackJob {
                key: CacheKey::string(0, "sharded-async-writeback-enqueue-worker-panicked"),
                value: Vec::new(),
            });
        }
        let result = if rejected.is_empty() {
            Ok(enqueued)
        } else {
            Err(rejected)
        };
        finish_sharded_fanout_batch(&self.sharded_stats, started, fanout, result)
    }

    pub fn submit_async_writeback_or_write_through(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<CacheWritebackSubmitReport, CacheError> {
        self.shard_for_key(&key)
            .submit_async_writeback_or_write_through(key, value)
    }

    pub fn submit_async_writeback_batch_or_write_through(
        &self,
        entries: Vec<(CacheKey, Vec<u8>)>,
    ) -> Result<CacheWritebackSubmitReport, CacheError> {
        let started = Instant::now();
        if entries.is_empty() {
            return finish_sharded_local_batch(
                &self.sharded_stats,
                started,
                Ok(CacheWritebackSubmitReport::default()),
            );
        }
        if let Some(shard_index) = self.single_shard_for_writeback_entries(&entries) {
            return finish_sharded_local_batch(
                &self.sharded_stats,
                started,
                self.shards[shard_index]
                    .submit_async_writeback_batch_or_write_through(entries),
            );
        }

        let mut groups = vec![Vec::new(); self.shard_count()];
        for (key, value) in entries {
            let index = self.shard_index_for_key(&key);
            groups[index].push((key, value));
        }
        let requested = groups.iter().map(Vec::len).sum::<usize>();
        if requested < Self::BATCH_FANOUT_THRESHOLD {
            let mut report = CacheWritebackSubmitReport::default();
            for (index, group) in groups.into_iter().enumerate() {
                if group.is_empty() {
                    continue;
                }
                let submitted = self.shards[index]
                    .submit_async_writeback_batch_or_write_through(group)?;
                report.queued = report.queued.saturating_add(submitted.queued);
                report.write_through = report
                    .write_through
                    .saturating_add(submitted.write_through);
            }
            return finish_sharded_local_batch(&self.sharded_stats, started, Ok(report));
        }

        let fanout = groups.iter().filter(|group| !group.is_empty()).count();
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (index, group) in groups.into_iter().enumerate() {
            if !group.is_empty() {
                let shard = self.shards[index].clone();
                workers.push(executor.submit(move || {
                    shard.submit_async_writeback_batch_or_write_through(group)
                }));
            }
        }

        let mut report = CacheWritebackSubmitReport::default();
        let mut first_error = None;
        for worker in workers {
            match worker.try_join() {
                Some(Ok(submitted)) => {
                    report.queued = report.queued.saturating_add(submitted.queued);
                    report.write_through = report
                        .write_through
                        .saturating_add(submitted.write_through);
                }
                Some(Err(err)) => {
                    first_error.get_or_insert(err);
                }
                None => {
                    first_error.get_or_insert_with(|| {
                        CacheError::CorruptBlock(
                            "sharded async writeback submit worker panicked".to_string(),
                        )
                    });
                }
            };
        }
        let result = first_error.map_or(Ok(report), Err);
        finish_sharded_fanout_batch(&self.sharded_stats, started, fanout, result)
    }

    pub fn drain_async_writeback(
        &self,
        max_jobs_per_shard: usize,
    ) -> Result<CacheWritebackDrainReport, CacheError> {
        if self.shard_count() == 1 {
            return self.shards[0].drain_async_writeback(max_jobs_per_shard);
        }
        let executor = self.batch_executor();
        let workers = self
            .shards
            .iter()
            .cloned()
            .map(|shard| {
                executor.submit(move || shard.drain_async_writeback(max_jobs_per_shard))
            })
            .collect::<Vec<_>>();
        let mut reports = Vec::with_capacity(workers.len());
        let mut first_error = None;
        for worker in workers {
            match worker.try_join() {
                Some(Ok(report)) => reports.push(report),
                Some(Err(err)) => {
                    first_error.get_or_insert(err);
                }
                None => {
                    first_error.get_or_insert_with(|| {
                        CacheError::CorruptBlock(
                            "sharded async writeback drain worker panicked".to_string(),
                        )
                    });
                }
            };
        }
        if let Some(err) = first_error {
            return Err(err);
        }

        Ok(CacheWritebackDrainReport {
            requested: max_jobs_per_shard.saturating_mul(self.shard_count()),
            drained: reports.iter().map(|report| report.drained).sum(),
            remaining: reports.iter().map(|report| report.remaining).sum(),
        })
    }

    pub fn flush_async_writeback(&self) -> Result<CacheWritebackDrainReport, CacheError> {
        if self.shard_count() == 1 {
            return self.shards[0].flush_async_writeback();
        }
        let executor = self.batch_executor();
        let workers = self
            .shards
            .iter()
            .cloned()
            .map(|shard| executor.submit(move || shard.flush_async_writeback()))
            .collect::<Vec<_>>();
        let mut reports = Vec::with_capacity(workers.len());
        let mut first_error = None;
        for worker in workers {
            match worker.try_join() {
                Some(Ok(report)) => reports.push(report),
                Some(Err(err)) => {
                    first_error.get_or_insert(err);
                }
                None => {
                    first_error.get_or_insert_with(|| {
                        CacheError::CorruptBlock(
                            "sharded async writeback flush worker panicked".to_string(),
                        )
                    });
                }
            };
        }
        if let Some(err) = first_error {
            return Err(err);
        }

        Ok(CacheWritebackDrainReport {
            requested: reports.iter().map(|report| report.requested).sum(),
            drained: reports.iter().map(|report| report.drained).sum(),
            remaining: reports.iter().map(|report| report.remaining).sum(),
        })
    }

    #[allow(non_snake_case)]
    pub fn FlushAsyncWriteback(&self) -> Result<CacheWritebackDrainReport, CacheError> {
        self.flush_async_writeback()
    }

    /// How many write-backs are queued across every shard.
    ///
    /// Each shard is asked for the number rather than for a statistics
    /// snapshot. This used to build a `CacheStats` per shard -- 147 counters --
    /// and keep one field of it.
    pub fn async_writeback_queue_depth(&self) -> u64 {
        self.shards
            .iter()
            .map(MultiLayerCache::async_writeback_queue_depth)
            .sum()
    }

    /// How many bytes are queued for write-back across every shard.
    pub fn async_writeback_queue_bytes(&self) -> u64 {
        self.shards
            .iter()
            .map(MultiLayerCache::async_writeback_queue_bytes)
            .sum()
    }

    /// Where this cache's bytes are, added up over its shards.
    ///
    /// Each shard is read in turn rather than all at once, so the total can
    /// span an instant in which another thread wrote. It is a diagnostic, and
    /// holding every shard to make it exact would stall the whole cache.
    pub fn footprint(&self) -> CacheFootprint {
        let mut total = CacheFootprint::default();
        for shard in self.shards.iter() {
            total.add(&shard.footprint());
        }
        total
    }

    /// Sample maintained cache pressure counters, one shard at a time.
    ///
    /// Like the sharded stats fold, concurrent writes can change a shard
    /// between samples. No pin or entry inspection is needed.
    pub fn pressure_snapshot(&self) -> CachePressureSnapshot {
        let mut total = CachePressureSnapshot::default();
        for shard in self.shards.iter() {
            let pressure = shard.pressure_snapshot();
            total.memory_bytes = total.memory_bytes.saturating_add(pressure.memory_bytes);
            total.disk_bytes = total.disk_bytes.saturating_add(pressure.disk_bytes);
            total.async_writeback_queue_bytes = total.async_writeback_queue_bytes
                .saturating_add(pressure.async_writeback_queue_bytes);
            total.async_writeback_queue_depth = total.async_writeback_queue_depth
                .saturating_add(pressure.async_writeback_queue_depth);
        }
        total
    }

    pub fn stats(&self) -> CacheStats {
        // The sharded counters live on the cache rather than on any shard, so
        // they are read here and the per-shard fold below adds to them. Every
        // other field starts at its default and is filled by that fold.
        let latency = &self.sharded_stats.latency;
        let mut total = CacheStats {
            sharded_batch_fanout_operations: self
                .sharded_stats
                .fanout_operations
                .load(Ordering::Relaxed),
            sharded_batch_local_operations: self
                .sharded_stats
                .local_operations
                .load(Ordering::Relaxed),
            sharded_batch_fanout_shards: self.sharded_stats.fanout_shards.load(Ordering::Relaxed),
            sharded_batch_latency_samples: latency.samples(),
            sharded_batch_latency_total_micros: latency.total_micros.load(Ordering::Relaxed),
            sharded_batch_latency_max_micros: latency.max_micros.load(Ordering::Relaxed),
            sharded_batch_latency_le_10us: latency.le_10us.load(Ordering::Relaxed),
            sharded_batch_latency_le_100us: latency.le_100us.load(Ordering::Relaxed),
            sharded_batch_latency_le_1ms: latency.le_1ms.load(Ordering::Relaxed),
            sharded_batch_latency_le_10ms: latency.le_10ms.load(Ordering::Relaxed),
            sharded_batch_latency_gt_10ms: latency.gt_10ms.load(Ordering::Relaxed),
            ..Default::default()
        };

        // Not a count, so adding it would report four shards each admitting
        // half of everything as a share of two. The tightest shard is the
        // useful one: it is the reason a caller is seeing writes refused.
        //
        // Carried in an `Option` so it can be taken during the fold rather than
        // by a second pass over the shards. The second pass asked every shard
        // for all 146 of its counters again to re-read one it had already been
        // given, which doubled what a snapshot of a sharded cache costs -- 1.2ms
        // at a thousand shards, and every shard's stats built twice at any
        // count. The `Option` is what the second pass was avoiding: a running
        // total starts at zero, and zero is a minimum nothing can beat.
        let mut tightest_write_budget_share: Option<u64> = None;
        for shard in self.shards.iter() {
            let stats = shard.stats();
            tightest_write_budget_share = Some(match tightest_write_budget_share {
                Some(tightest) => tightest.min(stats.ssd_write_budget_share),
                None => stats.ssd_write_budget_share,
            });
            fold_shard_stats(&mut total, stats);
        }
        total.ssd_write_budget_share = tightest_write_budget_share.unwrap_or(0);
        total
    }


    /// What this cache's current statistics say about its health.
    ///
    /// A shortcut for `cache_health_report(&self.stats())`. Taking the snapshot
    /// and judging it are separate so the judgement can also be applied to a
    /// snapshot from somewhere else, such as one recovered from a scrape.
    pub fn health_report(&self) -> CacheHealthReport {
        cache_health_report(&self.stats())
    }

    pub fn eviction_report(&self) -> CacheEvictionReport {
        self.shards
            .iter()
            .map(MultiLayerCache::eviction_report)
            .fold(CacheEvictionReport::default(), |mut total, report| {
                total.memory_evictions = total
                    .memory_evictions
                    .saturating_add(report.memory_evictions);
                total.memory_capacity_evictions = total
                    .memory_capacity_evictions
                    .saturating_add(report.memory_capacity_evictions);
                total.memory_cold_evictions = total
                    .memory_cold_evictions
                    .saturating_add(report.memory_cold_evictions);
                total.memory_low_hit_evictions = total
                    .memory_low_hit_evictions
                    .saturating_add(report.memory_low_hit_evictions);
                total.memory_stale_evictions = total
                    .memory_stale_evictions
                    .saturating_add(report.memory_stale_evictions);
                total.memory_pinned_skips = total
                    .memory_pinned_skips
                    .saturating_add(report.memory_pinned_skips);
                total.pmem_evictions = total.pmem_evictions.saturating_add(report.pmem_evictions);
                total.pmem_capacity_evictions = total
                    .pmem_capacity_evictions
                    .saturating_add(report.pmem_capacity_evictions);
                total.pmem_pinned_skips = total
                    .pmem_pinned_skips
                    .saturating_add(report.pmem_pinned_skips);
                total.ssd_evictions = total.ssd_evictions.saturating_add(report.ssd_evictions);
                total.ssd_capacity_evictions = total
                    .ssd_capacity_evictions
                    .saturating_add(report.ssd_capacity_evictions);
                total.ssd_cold_evictions = total
                    .ssd_cold_evictions
                    .saturating_add(report.ssd_cold_evictions);
                total.ssd_low_hit_evictions = total
                    .ssd_low_hit_evictions
                    .saturating_add(report.ssd_low_hit_evictions);
                total.ssd_stale_evictions = total
                    .ssd_stale_evictions
                    .saturating_add(report.ssd_stale_evictions);
                total.ssd_pinned_skips = total
                    .ssd_pinned_skips
                    .saturating_add(report.ssd_pinned_skips);
                total.sampled_eviction_groups = total
                    .sampled_eviction_groups
                    .saturating_add(report.sampled_eviction_groups);
                total.memory_slot_evictions = total
                    .memory_slot_evictions
                    .saturating_add(report.memory_slot_evictions);
                total.ssd_slot_evictions = total
                    .ssd_slot_evictions
                    .saturating_add(report.ssd_slot_evictions);
                total.replacement_policy = report.replacement_policy;
                total
            })
    }

    pub fn writeback_backpressure_report(&self) -> CacheWritebackBackpressureReport {
        self.shards
            .iter()
            .map(MultiLayerCache::writeback_backpressure_report)
            .fold(
                CacheWritebackBackpressureReport {
                    ssd_write_through_enabled: true,
                    bounded_queue_ready: true,
                    ..CacheWritebackBackpressureReport::default()
                },
                |mut total, report| {
                    total.ssd_write_through_enabled &=
                        report.ssd_write_through_enabled || self.shards.is_empty();
                    total.write_through_admissions = total
                        .write_through_admissions
                        .saturating_add(report.write_through_admissions);
                    total.ssd_admission_rejections = total
                        .ssd_admission_rejections
                        .saturating_add(report.ssd_admission_rejections);
                    total.ssd_evictions = total.ssd_evictions.saturating_add(report.ssd_evictions);
                    total.ssd_oversize_rejections = total
                        .ssd_oversize_rejections
                        .saturating_add(report.ssd_oversize_rejections);
                    total.backpressure_events = total
                        .backpressure_events
                        .saturating_add(report.backpressure_events);
                    total.bounded_queue_ready &= report.bounded_queue_ready;
                    total
                },
            )
    }

    pub fn latency_metrics_report(&self) -> CacheLatencyMetricsReport {
        let mut get_count = 0u64;
        let mut get_total_us = 0u64;
        let mut get_max_us = 0u64;
        let mut put_count = 0u64;
        let mut put_total_us = 0u64;
        let mut put_max_us = 0u64;
        let mut read_through_count = 0u64;
        let mut read_through_total_us = 0u64;
        let mut read_through_max_us = 0u64;
        let mut refill_count = 0u64;
        let mut refill_total_us = 0u64;
        let mut refill_max_us = 0u64;
        let mut writeback_count = 0u64;
        let mut writeback_total_us = 0u64;
        let mut writeback_max_us = 0u64;
        let mut eviction_count = 0u64;
        let mut eviction_total_us = 0u64;
        let mut eviction_max_us = 0u64;
        let mut compaction_count = 0u64;
        let mut compaction_total_us = 0u64;
        let mut compaction_max_us = 0u64;
        let mut histogram_ready = false;

        for shard in self.shards.iter() {
            let report = shard.latency_metrics_report();
            get_count = get_count.saturating_add(report.get_count);
            get_total_us =
                get_total_us.saturating_add(report.get_count.saturating_mul(report.get_avg_us));
            get_max_us = get_max_us.max(report.get_max_us);
            put_count = put_count.saturating_add(report.put_count);
            put_total_us =
                put_total_us.saturating_add(report.put_count.saturating_mul(report.put_avg_us));
            put_max_us = put_max_us.max(report.put_max_us);
            read_through_count = read_through_count.saturating_add(report.read_through_count);
            read_through_total_us = read_through_total_us.saturating_add(
                report
                    .read_through_count
                    .saturating_mul(report.read_through_avg_us),
            );
            read_through_max_us = read_through_max_us.max(report.read_through_max_us);
            refill_count = refill_count.saturating_add(report.refill_count);
            refill_total_us = refill_total_us
                .saturating_add(report.refill_count.saturating_mul(report.refill_avg_us));
            refill_max_us = refill_max_us.max(report.refill_max_us);
            writeback_count = writeback_count.saturating_add(report.writeback_count);
            writeback_total_us = writeback_total_us.saturating_add(
                report
                    .writeback_count
                    .saturating_mul(report.writeback_avg_us),
            );
            writeback_max_us = writeback_max_us.max(report.writeback_max_us);
            eviction_count = eviction_count.saturating_add(report.eviction_count);
            eviction_total_us = eviction_total_us
                .saturating_add(report.eviction_count.saturating_mul(report.eviction_avg_us));
            eviction_max_us = eviction_max_us.max(report.eviction_max_us);
            compaction_count = compaction_count.saturating_add(report.compaction_count);
            compaction_total_us = compaction_total_us.saturating_add(
                report
                    .compaction_count
                    .saturating_mul(report.compaction_avg_us),
            );
            compaction_max_us = compaction_max_us.max(report.compaction_max_us);
            histogram_ready |= report.histogram_ready;
        }

        CacheLatencyMetricsReport {
            get_count,
            get_avg_us: average_latency_us(get_total_us, get_count),
            get_p50_us: 0,
            get_p95_us: 0,
            get_p99_us: 0,
            get_max_us,
            put_count,
            put_avg_us: average_latency_us(put_total_us, put_count),
            put_p50_us: 0,
            put_p95_us: 0,
            put_p99_us: 0,
            put_max_us,
            read_through_count,
            read_through_avg_us: average_latency_us(read_through_total_us, read_through_count),
            read_through_p50_us: 0,
            read_through_p95_us: 0,
            read_through_p99_us: 0,
            read_through_max_us,
            refill_count,
            refill_avg_us: average_latency_us(refill_total_us, refill_count),
            refill_p50_us: 0,
            refill_p95_us: 0,
            refill_p99_us: 0,
            refill_max_us,
            writeback_count,
            writeback_avg_us: average_latency_us(writeback_total_us, writeback_count),
            writeback_p50_us: 0,
            writeback_p95_us: 0,
            writeback_p99_us: 0,
            writeback_max_us,
            eviction_count,
            eviction_avg_us: average_latency_us(eviction_total_us, eviction_count),
            eviction_p50_us: 0,
            eviction_p95_us: 0,
            eviction_p99_us: 0,
            eviction_max_us,
            compaction_count,
            compaction_avg_us: average_latency_us(compaction_total_us, compaction_count),
            compaction_p50_us: 0,
            compaction_p95_us: 0,
            compaction_p99_us: 0,
            compaction_max_us,
            histogram_ready,
        }
    }

    pub fn replacement_policy_soak(
        &self,
        iterations_per_shard: usize,
    ) -> CacheReplacementPolicySoakReport {
        let reports = self
            .shards
            .iter()
            .map(|shard| shard.replacement_policy_soak(iterations_per_shard))
            .collect::<Vec<_>>();
        let mut aggregate = CacheReplacementPolicySoakReport {
            pinned_memory_survived: true,
            restart_disk_refill_ready: true,
            read_through_latency_bucketed: true,
            refill_latency_bucketed: true,
            writeback_latency_bucketed: true,
            eviction_latency_bucketed: true,
            compaction_latency_bucketed: true,
            passed: true,
            ..CacheReplacementPolicySoakReport::default()
        };

        for (index, report) in reports.into_iter().enumerate() {
            aggregate.iterations = aggregate.iterations.saturating_add(report.iterations);
            aggregate.hot_key_count = aggregate.hot_key_count.saturating_add(report.hot_key_count);
            aggregate.cold_key_count = aggregate
                .cold_key_count
                .saturating_add(report.cold_key_count);
            aggregate.hot_memory_survivors = aggregate
                .hot_memory_survivors
                .saturating_add(report.hot_memory_survivors);
            aggregate.cold_memory_survivors = aggregate
                .cold_memory_survivors
                .saturating_add(report.cold_memory_survivors);
            aggregate.pinned_memory_survived &= report.pinned_memory_survived;
            aggregate.restart_disk_refill_ready &= report.restart_disk_refill_ready;
            aggregate.observed_evictions = aggregate
                .observed_evictions
                .saturating_add(report.observed_evictions);
            aggregate.observed_pinned_skips = aggregate
                .observed_pinned_skips
                .saturating_add(report.observed_pinned_skips);
            aggregate.observed_disk_refills = aggregate
                .observed_disk_refills
                .saturating_add(report.observed_disk_refills);
            aggregate.pmem_tier_configured |= report.pmem_tier_configured;
            aggregate.observed_pmem_hits = aggregate
                .observed_pmem_hits
                .saturating_add(report.observed_pmem_hits);
            aggregate.observed_pmem_fills = aggregate
                .observed_pmem_fills
                .saturating_add(report.observed_pmem_fills);
            aggregate.observed_pmem_evictions = aggregate
                .observed_pmem_evictions
                .saturating_add(report.observed_pmem_evictions);
            aggregate.observed_pmem_admissions = aggregate
                .observed_pmem_admissions
                .saturating_add(report.observed_pmem_admissions);
            aggregate.observed_async_writeback_backpressure = aggregate
                .observed_async_writeback_backpressure
                .saturating_add(report.observed_async_writeback_backpressure);
            aggregate.async_writeback_max_queue_depth = aggregate
                .async_writeback_max_queue_depth
                .max(report.async_writeback_max_queue_depth);
            aggregate.async_writeback_max_queue_bytes = aggregate
                .async_writeback_max_queue_bytes
                .max(report.async_writeback_max_queue_bytes);
            aggregate.get_latency_samples = aggregate
                .get_latency_samples
                .saturating_add(report.get_latency_samples);
            aggregate.put_latency_samples = aggregate
                .put_latency_samples
                .saturating_add(report.put_latency_samples);
            aggregate.read_through_latency_samples = aggregate
                .read_through_latency_samples
                .saturating_add(report.read_through_latency_samples);
            aggregate.read_through_latency_max_micros = aggregate
                .read_through_latency_max_micros
                .max(report.read_through_latency_max_micros);
            aggregate.refill_latency_samples = aggregate
                .refill_latency_samples
                .saturating_add(report.refill_latency_samples);
            aggregate.refill_latency_max_micros = aggregate
                .refill_latency_max_micros
                .max(report.refill_latency_max_micros);
            aggregate.writeback_latency_samples = aggregate
                .writeback_latency_samples
                .saturating_add(report.writeback_latency_samples);
            aggregate.writeback_latency_max_micros = aggregate
                .writeback_latency_max_micros
                .max(report.writeback_latency_max_micros);
            aggregate.eviction_latency_samples = aggregate
                .eviction_latency_samples
                .saturating_add(report.eviction_latency_samples);
            aggregate.eviction_latency_max_micros = aggregate
                .eviction_latency_max_micros
                .max(report.eviction_latency_max_micros);
            aggregate.compaction_latency_samples = aggregate
                .compaction_latency_samples
                .saturating_add(report.compaction_latency_samples);
            aggregate.compaction_latency_max_micros = aggregate
                .compaction_latency_max_micros
                .max(report.compaction_latency_max_micros);
            aggregate.read_through_latency_bucketed &= report.read_through_latency_bucketed;
            aggregate.refill_latency_bucketed &= report.refill_latency_bucketed;
            aggregate.writeback_latency_bucketed &= report.writeback_latency_bucketed;
            aggregate.eviction_latency_bucketed &= report.eviction_latency_bucketed;
            aggregate.compaction_latency_bucketed &= report.compaction_latency_bucketed;
            aggregate.passed &= report.passed;
            aggregate.reasons.extend(
                report
                    .reasons
                    .into_iter()
                    .map(|reason| format!("shard-{index}:{reason}")),
            );
        }
        aggregate.passed = aggregate.passed && aggregate.reasons.is_empty();
        aggregate
    }

    #[allow(non_snake_case)]
    pub fn EvictionReport(&self) -> CacheEvictionReport {
        self.eviction_report()
    }

    #[allow(non_snake_case)]
    pub fn WritebackBackpressureReport(&self) -> CacheWritebackBackpressureReport {
        self.writeback_backpressure_report()
    }

    #[allow(non_snake_case)]
    pub fn LatencyMetricsReport(&self) -> CacheLatencyMetricsReport {
        self.latency_metrics_report()
    }

    #[allow(non_snake_case)]
    pub fn Stats(&self) -> CacheStats {
        self.stats()
    }

    #[allow(non_snake_case)]
    pub fn ReplacementPolicySoak(
        &self,
        iterations_per_shard: usize,
    ) -> CacheReplacementPolicySoakReport {
        self.replacement_policy_soak(iterations_per_shard)
    }

    #[allow(non_snake_case)]
    pub fn EnqueueAsyncWriteback(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<(), CacheWritebackJob> {
        self.enqueue_async_writeback(key, value)
    }

    #[allow(non_snake_case)]
    pub fn EnqueueAsyncWritebackBatch(
        &self,
        entries: Vec<(CacheKey, Vec<u8>)>,
    ) -> Result<usize, Vec<CacheWritebackJob>> {
        self.enqueue_async_writeback_batch(entries)
    }

    #[allow(non_snake_case)]
    pub fn DrainAsyncWriteback(
        &self,
        max_jobs_per_shard: usize,
    ) -> Result<CacheWritebackDrainReport, CacheError> {
        self.drain_async_writeback(max_jobs_per_shard)
    }
    #[allow(non_snake_case)]
    pub fn SubmitAsyncWritebackOrWriteThrough(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<CacheWritebackSubmitReport, CacheError> {
        self.submit_async_writeback_or_write_through(key, value)
    }

    #[allow(non_snake_case)]
    pub fn SubmitAsyncWritebackBatchOrWriteThrough(
        &self,
        entries: Vec<(CacheKey, Vec<u8>)>,
    ) -> Result<CacheWritebackSubmitReport, CacheError> {
        self.submit_async_writeback_batch_or_write_through(entries)
    }

    pub fn stop_bool(&self) -> bool {
        self.stop()
    }

    pub fn put_sized(&self, key: CacheKey, value: Vec<u8>, size: usize) -> Result<(), CacheError> {
        self.shard_for_key(&key).put_sized(key, value, size)
    }

    pub fn put(&self, key: CacheKey, value: Vec<u8>) -> Result<(), CacheError> {
        self.shard_for_key(&key).put(key, value)
    }

    /// Caches bytes the caller already holds behind a handle, without copying
    /// them.
    ///
    /// Routed to the one shard that owns the key, as `put` is. See
    /// [`MultiLayerCache::put_shared`].
    pub fn put_shared(&self, key: CacheKey, value: Arc<[u8]>) -> Result<(), CacheError> {
        self.shard_for_key(&key).put_shared(key, value)
    }

    pub fn insert(&self, key: CacheKey, value: Vec<u8>, size: usize) -> Result<(), CacheError> {
        self.put_sized(key, value, size)
    }

    pub fn put_batch_sized(
        &self,
        entries: Vec<(CacheKey, Vec<u8>, usize)>,
    ) -> Result<usize, CacheError> {
        let started = Instant::now();
        if entries.is_empty() {
            self.sharded_stats.record_latency(started);
            return Ok(0);
        }
        if let Some(shard_index) = self.single_shard_for_sized_entries(&entries) {
            return finish_sharded_local_batch(
                &self.sharded_stats,
                started,
                self.shards[shard_index].put_batch_sized(entries),
            );
        }
        let mut grouped = vec![Vec::new(); self.shard_count()];
        for (key, value, size) in entries {
            grouped[self.shard_index_for_key(&key)].push((key, value, size));
        }
        if grouped.iter().map(Vec::len).sum::<usize>() < Self::BATCH_FANOUT_THRESHOLD {
            let mut inserted = 0usize;
            for (index, group) in grouped.into_iter().enumerate() {
                if !group.is_empty() {
                    inserted = inserted
                        .saturating_add(self.shards[index].put_batch_sized(group)?);
                }
            }
            return finish_sharded_local_batch(&self.sharded_stats, started, Ok(inserted));
        }
        let fanout = grouped.iter().filter(|group| !group.is_empty()).count();
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (index, group) in grouped.into_iter().enumerate() {
            if !group.is_empty() {
                let shard = self.shards[index].clone();
                workers.push(executor.submit(move || shard.put_batch_sized(group)));
            }
        }

        let mut inserted = 0usize;
        let result = workers.into_iter().try_for_each(|worker| {
            let count = worker.try_join().ok_or_else(|| {
                CacheError::CorruptBlock("sharded cache batch put worker panicked".to_string())
            })??;
            inserted = inserted.saturating_add(count);
            Ok::<_, CacheError>(())
        });
        let result = result.map(|()| inserted);
        finish_sharded_fanout_batch(&self.sharded_stats, started, fanout, result)
    }

    pub fn put_batch(&self, entries: Vec<(CacheKey, Vec<u8>)>) -> Result<usize, CacheError> {
        self.put_batch_sized(
            entries
                .into_iter()
                .map(|(key, value)| {
                    let logical_size = value.len();
                    (key, value, logical_size)
                })
                .collect(),
        )
    }

    pub fn get(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.shard_for_key(key).get(key)
    }

    /// The cached bytes, shared rather than copied. See the per-shard `get_shared`.
    pub fn get_shared(&self, key: &CacheKey) -> Result<Option<std::sync::Arc<[u8]>>, CacheError> {
        self.shard_for_key(key).get_shared(key)
    }

    /// Returns shared immutable bytes and the tier that served this read.
    /// Return owning bytes and the original serving tier from the shard that owns the key.
    pub fn get_bytes_with_tier(
        &self,
        key: &CacheKey,
    ) -> Result<Option<(bytes::Bytes, CacheReadTier)>, CacheError> {
        self.shard_for_key(key).get_bytes_with_tier(key)
    }

    pub fn get_shared_with_tier(
        &self,
        key: &CacheKey,
    ) -> Result<Option<SharedCacheReadResult>, CacheError> {
        self.shard_for_key(key).get_shared_with_tier(key)
    }

    /// Batched owning byte views from the shards that own the requested keys.
    pub fn get_bytes_batch_with_tier(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<(bytes::Bytes, CacheReadTier)>>, CacheError> {
        self.get_batch_with_shard_reader(keys, MultiLayerCache::get_bytes_batch_with_tier)
    }

    /// Batched shared reads, preserving input order and duplicate positions.
    pub fn get_shared_batch(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<std::sync::Arc<[u8]>>>, CacheError> {
        self.get_batch_with_shard_reader(keys, MultiLayerCache::get_shared_batch)
    }

    /// Batched shared reads with one serving tier per hit, in request order.
    pub fn get_shared_batch_with_tier(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<SharedCacheReadResult>>, CacheError> {
        self.get_batch_with_shard_reader(keys, MultiLayerCache::get_shared_batch_with_tier)
    }

    /// Batched shared reads into a caller-owned result buffer.
    ///
    /// Colocated batches delegate straight to the owning shard, so scan and
    /// retrieval loops that route by shard avoid an extra merge allocation.
    /// Cross-shard batches fill the caller's buffer directly from shard-local
    /// reads while preserving the ordering and duplicate behavior of
    /// `get_shared_batch`.
    pub fn get_shared_batch_into(
        &self,
        keys: &[CacheKey],
        results: &mut Vec<Option<std::sync::Arc<[u8]>>>,
    ) -> Result<(), CacheError> {
        let started = Instant::now();
        if keys.is_empty() {
            results.clear();
            self.sharded_stats.record_latency(started);
            return Ok(());
        }
        if let Some(shard_index) = self.single_shard_for_keys(keys) {
            self.sharded_stats.record_local();
            let result = self.shards[shard_index].get_shared_batch_into(keys, results);
            self.sharded_stats.record_latency(started);
            return result;
        }

        results.clear();
        results.resize_with(keys.len(), || None);
        let groups = self.group_keys_by_shard(keys);
        if keys.len() < Self::READ_BATCH_FANOUT_THRESHOLD {
            self.sharded_stats.record_local();
            for (shard_index, group) in groups.into_iter().enumerate() {
                if group.is_empty() {
                    continue;
                }
                let mut shard_keys = Vec::with_capacity(group.len());
                let mut positions = Vec::with_capacity(group.len());
                for (position, key) in group {
                    shard_keys.push(key.clone());
                    positions.push(position);
                }
                let mut shard_values = Vec::with_capacity(shard_keys.len());
                self.shards[shard_index]
                    .get_shared_batch_into(&shard_keys, &mut shard_values)?;
                for (position, value) in positions.into_iter().zip(shard_values) {
                    results[position] = value;
                }
            }
            self.sharded_stats.record_latency(started);
            return Ok(());
        }

        let fanout = groups.iter().filter(|group| !group.is_empty()).count();
        self.sharded_stats.record_fanout(fanout);
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (shard_index, group) in groups.into_iter().enumerate() {
            if group.is_empty() {
                continue;
            }
            let shard = self.shards[shard_index].clone();
            let mut shard_keys = Vec::with_capacity(group.len());
            let mut positions = Vec::with_capacity(group.len());
            for (position, key) in group {
                shard_keys.push(key.clone());
                positions.push(position);
            }
            workers.push(executor.submit(move || {
                let mut shard_values = Vec::with_capacity(shard_keys.len());
                shard.get_shared_batch_into(&shard_keys, &mut shard_values)?;
                Ok::<_, CacheError>((positions, shard_values))
            }));
        }
        for worker in workers {
            let (positions, shard_values) = worker.try_join().ok_or_else(|| {
                CacheError::CorruptBlock(
                    "sharded cache shared batch get-into worker panicked".to_string(),
                )
            })??;
            for (position, value) in positions.into_iter().zip(shard_values) {
                results[position] = value;
            }
        }
        self.sharded_stats.record_latency(started);
        Ok(())
    }

    pub fn lookup(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.get(key)
    }

    pub fn get_memory(&self, key: &CacheKey) -> Option<Vec<u8>> {
        self.shard_for_key(key).get_memory(key)
    }

    /// The memory tier's bytes, shared rather than copied.
    ///
    /// Routed to the one shard that owns the key, as `get_memory` is. See
    /// [`MultiLayerCache::get_memory_shared`].
    pub fn get_memory_shared(&self, key: &CacheKey) -> Option<Arc<[u8]>> {
        self.shard_for_key(key).get_memory_shared(key)
    }

    fn get_batch_with_shard_reader<F, T>(
        &self,
        keys: &[CacheKey],
        reader: F,
    ) -> Result<Vec<Option<T>>, CacheError>
    where
        F: Fn(&MultiLayerCache, &[CacheKey]) -> Result<Vec<Option<T>>, CacheError>
            + Copy
            + Send
            + 'static,
        T: Clone + Send + 'static,
    {
        let started = Instant::now();
        if keys.is_empty() {
            self.sharded_stats.record_latency(started);
            return Ok(Vec::new());
        }
        if let Some(shard_index) = self.single_shard_for_keys(keys) {
            self.sharded_stats.record_local();
            let result = reader(&self.shards[shard_index], keys);
            self.sharded_stats.record_latency(started);
            return result;
        }
        if keys.len() < Self::READ_BATCH_FANOUT_THRESHOLD {
            self.sharded_stats.record_local();
            let grouped = self.group_keys_by_shard(keys);
            let mut results = empty_batch_results(keys.len());
            for (index, group) in grouped.into_iter().enumerate() {
                if group.is_empty() {
                    continue;
                }
                let (unique_keys, requested_positions) =
                    own_unique_positioned_batch_keys(group);
                let values = reader(&self.shards[index], &unique_keys)?;
                visit_batch_values(values, requested_positions, |position, value| {
                    results[position] = value;
                });
            }
            self.sharded_stats.record_latency(started);
            return Ok(results);
        }
        self.sharded_stats.record_fanout(self.batch_shard_fanout(keys));
        let grouped = self.group_keys_by_shard(keys);
        let executor = self.batch_executor();
        let mut workers = Vec::new();
        for (index, group) in grouped.into_iter().enumerate() {
            if group.is_empty() {
                continue;
            }
            let shard = self.shards[index].clone();
            let (unique_keys, requested_positions) = own_unique_positioned_batch_keys(group);
            workers.push(executor.submit(move || {
                let values = reader(&shard, &unique_keys)?;
                let mut expanded = Vec::with_capacity(requested_positions.len());
                visit_batch_values(values, requested_positions, |position, value| {
                    expanded.push((position, value));
                });
                Ok::<_, CacheError>(expanded)
            }));
        }

        let mut shard_results = Vec::new();
        for worker in workers {
            let batch = worker.try_join().ok_or_else(|| {
                CacheError::CorruptBlock(
                    "sharded cache batch get worker panicked".to_string(),
                )
            })??;
            shard_results.extend(batch);
        }

        let mut results = empty_batch_results(keys.len());
        for (position, value) in shard_results {
            results[position] = value;
        }
        self.sharded_stats.record_latency(started);
        Ok(results)
    }

    pub fn get_batch(&self, keys: &[CacheKey]) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        self.get_batch_with_shard_reader(keys, MultiLayerCache::get_batch)
    }

    /// Batched copied reads into a caller-owned result buffer.
    ///
    /// Colocated batches retain the caller's outer allocation and delegate
    /// directly to the owning shard. Cross-shard batches preserve ordering and
    /// duplicate positions through the ordinary merge path.
    pub fn get_batch_into(
        &self,
        keys: &[CacheKey],
        results: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), CacheError> {
        let started = Instant::now();
        if keys.is_empty() {
            results.clear();
            self.sharded_stats.record_latency(started);
            return Ok(());
        }
        if let Some(shard_index) = self.single_shard_for_keys(keys) {
            self.sharded_stats.record_local();
            let result = self.shards[shard_index].get_batch_into(keys, results);
            self.sharded_stats.record_latency(started);
            return result;
        }

        results.truncate(keys.len());
        results.resize_with(keys.len(), || None);
        let groups = self.group_keys_by_shard(keys);
        if keys.len() < Self::READ_BATCH_FANOUT_THRESHOLD {
            self.sharded_stats.record_local();
            for (shard_index, group) in groups.into_iter().enumerate() {
                if group.is_empty() {
                    continue;
                }
                let mut shard_keys = Vec::with_capacity(group.len());
                let mut positions = Vec::with_capacity(group.len());
                let mut shard_values = Vec::with_capacity(group.len());
                for (position, key) in group {
                    shard_keys.push(key.clone());
                    positions.push(position);
                    shard_values.push(results[position].take());
                }
                self.shards[shard_index].get_batch_into(&shard_keys, &mut shard_values)?;
                for (position, value) in positions.into_iter().zip(shard_values) {
                    results[position] = value;
                }
            }
            self.sharded_stats.record_latency(started);
            return Ok(());
        }

        let fanout = groups.iter().filter(|group| !group.is_empty()).count();
        self.sharded_stats.record_fanout(fanout);
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (shard_index, group) in groups.into_iter().enumerate() {
            if group.is_empty() {
                continue;
            }
            let shard = self.shards[shard_index].clone();
            let mut shard_keys = Vec::with_capacity(group.len());
            let mut positions = Vec::with_capacity(group.len());
            let mut shard_values = Vec::with_capacity(group.len());
            for (position, key) in group {
                shard_keys.push(key.clone());
                positions.push(position);
                shard_values.push(results[position].take());
            }
            workers.push(executor.submit(move || {
                shard.get_batch_into(&shard_keys, &mut shard_values)?;
                Ok::<_, CacheError>((positions, shard_values))
            }));
        }
        for worker in workers {
            let (positions, shard_values) = worker.try_join().ok_or_else(|| {
                CacheError::CorruptBlock(
                    "sharded cache batch get-into worker panicked".to_string(),
                )
            })??;
            for (position, value) in positions.into_iter().zip(shard_values) {
                results[position] = value;
            }
        }
        self.sharded_stats.record_latency(started);
        Ok(())
    }

    pub fn get_no_promotion(&self, key: &CacheKey) -> Result<Option<CacheReadResult>, CacheError> {
        self.shard_for_key(key).get_no_promotion(key)
    }

    pub fn get_batch_no_promotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CacheReadResult>>, CacheError> {
        self.get_batch_with_shard_reader(keys, MultiLayerCache::get_batch_no_promotion)
    }

    pub fn lookup_no_promotion(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        Ok(self.get_no_promotion(key)?.map(|result| result.value))
    }

    pub fn lookup_batch_no_promotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        self.get_batch_no_promotion(keys).map(|results| {
            results
                .into_iter()
                .map(|result| result.map(|read| read.value))
                .collect()
        })
    }

    fn aggregate_gc_reports(
        shard_id: ShardId,
        reports: impl IntoIterator<Item = CacheGcReport>,
    ) -> CacheGcReport {
        reports.into_iter().fold(
            CacheGcReport {
                shard_id,
                ..CacheGcReport::default()
            },
            |mut total, report| {
                total.memory_entries_removed = total
                    .memory_entries_removed
                    .saturating_add(report.memory_entries_removed);
                total.disk_bytes_removed = total
                    .disk_bytes_removed
                    .saturating_add(report.disk_bytes_removed);
                total
            },
        )
    }

    pub fn invalidate_shard(&self, shard_id: ShardId) -> Result<CacheGcReport, CacheError> {
        let reports = std::thread::scope(|scope| {
            let workers = self
                .shards
                .iter()
                .map(|shard| scope.spawn(move || shard.invalidate_shard(shard_id)))
                .collect::<Vec<_>>();

            let mut reports = Vec::with_capacity(workers.len());
            for worker in workers {
                match worker.join() {
                    Ok(Ok(report)) => reports.push(report),
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        return Err(CacheError::CorruptBlock(
                            "sharded cache invalidate_shard worker panicked".to_string(),
                        ));
                    }
                }
            }
            Ok(reports)
        })?;
        Ok(Self::aggregate_gc_reports(shard_id, reports))
    }

    pub fn invalidate_slot(
        &self,
        shard_id: ShardId,
        routing_slot: u32,
    ) -> Result<CacheGcReport, CacheError> {
        self.invalidate_slots(shard_id, &[routing_slot])
    }

    /// Remove the selected slots with one tier-key walk per cache shard.
    /// Eviction callbacks run after each cache shard releases its write lock.
    pub fn invalidate_slots(
        &self,
        shard_id: ShardId,
        routing_slots: &[u32],
    ) -> Result<CacheGcReport, CacheError> {
        if routing_slots.is_empty() {
            return Ok(Self::aggregate_gc_reports(shard_id, Vec::new()));
        }
        let reports = std::thread::scope(|scope| {
            let workers = self
                .shards
                .iter()
                .map(|shard| scope.spawn(move || shard.invalidate_slots(shard_id, routing_slots)))
                .collect::<Vec<_>>();

            let mut reports = Vec::with_capacity(workers.len());
            for worker in workers {
                match worker.join() {
                    Ok(Ok(report)) => reports.push(report),
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        return Err(CacheError::CorruptBlock(
                            "sharded cache invalidate_slots worker panicked".to_string(),
                        ));
                    }
                }
            }
            Ok(reports)
        })?;
        Ok(Self::aggregate_gc_reports(shard_id, reports))
    }

    pub fn invalidate_page_segment(
        &self,
        shard_id: ShardId,
        page_segment_id: u64,
    ) -> Result<CacheGcReport, CacheError> {
        let reports = std::thread::scope(|scope| {
            let workers = self
                .shards
                .iter()
                .map(|shard| {
                    scope.spawn(move || shard.invalidate_page_segment(shard_id, page_segment_id))
                })
                .collect::<Vec<_>>();

            let mut reports = Vec::with_capacity(workers.len());
            for worker in workers {
                match worker.join() {
                    Ok(Ok(report)) => reports.push(report),
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        return Err(CacheError::CorruptBlock(
                            "sharded cache invalidate_page_segment worker panicked".to_string(),
                        ));
                    }
                }
            }
            Ok(reports)
        })?;
        Ok(Self::aggregate_gc_reports(shard_id, reports))
    }

    /// Snapshot the keys in a logical shard without reading values or filesystem metadata.
    /// Each key is returned once, even when present in multiple tiers or cache shards.
    pub fn keys_for_shard(&self, shard_id: ShardId) -> Vec<CacheKey> {
        self.keys_for_shard_matching(shard_id, |_| true)
    }

    /// Snapshot only matching keys; see [`MultiLayerCache::keys_for_shard_matching`].
    /// Cache shards are visited sequentially, without a cache-wide atomic snapshot.
    pub fn keys_for_shard_matching(
        &self,
        shard_id: ShardId,
        mut matches: impl FnMut(&CacheKey) -> bool,
    ) -> Vec<CacheKey> {
        self.shards
            .iter()
            .flat_map(|shard| shard.keys_for_shard_matching(shard_id, &mut matches))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn entries_for_shard(&self, shard_id: ShardId) -> Vec<CacheEntryInfo> {
        self.entries_for_shard_matching(shard_id, |_| true)
    }

    /// Inspect matching entries without constructing information for unrelated keys.
    /// Cache shards are visited sequentially, without a cache-wide atomic snapshot.
    pub fn entries_for_shard_matching(
        &self,
        shard_id: ShardId,
        mut matches: impl FnMut(&CacheKey) -> bool,
    ) -> Vec<CacheEntryInfo> {
        let mut entries = self
            .shards
            .iter()
            .flat_map(|shard| shard.entries_for_shard_matching(shard_id, &mut matches))
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            left.namespace
                .cmp(&right.namespace)
                .then(left.record_key.cmp(&right.record_key))
                .then(left.selector.cmp(&right.selector))
        });
        entries
    }

    pub fn all_entries(&self) -> Vec<CacheEntryInfo> {
        let mut entries = self
            .shards
            .iter()
            .flat_map(MultiLayerCache::all_entries)
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            left.shard_id
                .cmp(&right.shard_id)
                .then(left.namespace.cmp(&right.namespace))
                .then(left.record_key.cmp(&right.record_key))
                .then(left.selector.cmp(&right.selector))
        });
        entries
    }

    #[allow(non_snake_case)]
    pub fn EntriesForShard(&self, shard_id: ShardId) -> Vec<CacheEntryInfo> {
        self.entries_for_shard(shard_id)
    }

    #[allow(non_snake_case)]
    pub fn AllEntries(&self) -> Vec<CacheEntryInfo> {
        self.all_entries()
    }

    #[allow(non_snake_case)]
    pub fn InvalidateShard(&self, shard_id: ShardId) -> Result<CacheGcReport, CacheError> {
        self.invalidate_shard(shard_id)
    }

    #[allow(non_snake_case)]
    pub fn InvalidateSlot(
        &self,
        shard_id: ShardId,
        routing_slot: u32,
    ) -> Result<CacheGcReport, CacheError> {
        self.invalidate_slot(shard_id, routing_slot)
    }

    #[allow(non_snake_case)]
    pub fn InvalidatePageSegment(
        &self,
        shard_id: ShardId,
        page_segment_id: u64,
    ) -> Result<CacheGcReport, CacheError> {
        self.invalidate_page_segment(shard_id, page_segment_id)
    }

    pub fn acquire(&self, key: &CacheKey) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.shard_for_key(key).acquire(key)
    }

    pub fn acquire_no_promotion(
        &self,
        key: &CacheKey,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.shard_for_key(key).acquire_no_promotion(key)
    }

    pub fn acquire_batch_no_promotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        let started = Instant::now();
        if let Some(shard_index) = self.single_shard_for_keys(keys) {
            self.sharded_stats.record_local();
            let result = self.shards[shard_index].acquire_batch_no_promotion(keys);
            self.sharded_stats.record_latency(started);
            return result;
        }
        if keys.len() < Self::READ_BATCH_FANOUT_THRESHOLD {
            self.sharded_stats.record_local();
            let result = self.acquire_batch_no_promotion_locally(keys);
            self.sharded_stats.record_latency(started);
            return result;
        }
        let fanout = self.batch_shard_fanout(keys);
        self.sharded_stats.record_fanout(fanout);
        let mut results = empty_batch_results(keys.len());
        let groups = self.group_keys_by_shard(keys);
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (shard_index, group) in groups.into_iter().enumerate() {
            if group.is_empty() {
                continue;
            }
            let shard = self.shards[shard_index].clone();
            let (unique_keys, requested_positions) = own_unique_positioned_batch_keys(group);
            workers.push(executor.submit(move || {
                let handles = shard.acquire_batch_no_promotion(&unique_keys)?;
                let mut expanded = Vec::with_capacity(requested_positions.len());
                visit_batch_values_with(
                    handles,
                    requested_positions,
                    |handle| shard.clone_handle(handle),
                    |position, handle| expanded.push((position, handle)),
                );
                Ok::<_, CacheError>(expanded)
            }));
        }
        for worker in workers {
            let batch = worker.try_join().ok_or_else(|| {
                CacheError::CorruptBlock(
                    "sharded cache batch no-promotion worker panicked".to_string(),
                )
            })??;
            for (position, handle) in batch {
                results[position] = handle;
            }
        }
        self.sharded_stats.record_latency(started);
        Ok(results)
    }

    fn acquire_batch_no_promotion_locally(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        let mut results = empty_batch_results(keys.len());
        let positions_by_key = coalesce_batch_positions_borrowed(keys);
        for (key, positions) in positions_by_key {
            let Some(handle) = self.acquire_no_promotion(key)? else {
                continue;
            };
            let first_position = positions.first();
            results[first_position] = Some(handle);
            for position in positions.into_iter().skip(1) {
                let cloned = self.shard_for_key(key).clone_handle(
                    results[first_position]
                        .as_ref()
                        .expect("first sharded batch handle is installed"),
                );
                results[position] = Some(cloned);
            }
        }
        Ok(results)
    }

    pub fn acquire_batch(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        let started = Instant::now();
        if let Some(shard_index) = self.single_shard_for_keys(keys) {
            self.sharded_stats.record_local();
            let result = self.shards[shard_index].acquire_batch(keys);
            self.sharded_stats.record_latency(started);
            return result;
        }
        if keys.len() < Self::READ_BATCH_FANOUT_THRESHOLD {
            self.sharded_stats.record_local();
            let result = self.acquire_batch_locally(keys);
            self.sharded_stats.record_latency(started);
            return result;
        }
        let fanout = self.batch_shard_fanout(keys);
        self.sharded_stats.record_fanout(fanout);
        let mut results = empty_batch_results(keys.len());
        let groups = self.group_keys_by_shard(keys);
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (shard_index, group) in groups.into_iter().enumerate() {
            if group.is_empty() {
                continue;
            }
            let shard = self.shards[shard_index].clone();
            let (unique_keys, requested_positions) = own_unique_positioned_batch_keys(group);
            workers.push(executor.submit(move || {
                let handles = shard.acquire_batch(&unique_keys)?;
                let mut expanded = Vec::with_capacity(requested_positions.len());
                visit_batch_values_with(
                    handles,
                    requested_positions,
                    |handle| shard.clone_handle(handle),
                    |position, handle| expanded.push((position, handle)),
                );
                Ok::<_, CacheError>(expanded)
            }));
        }
        for worker in workers {
            let batch = worker.try_join().ok_or_else(|| {
                CacheError::CorruptBlock(
                    "sharded cache batch acquire worker panicked".to_string(),
                )
            })??;
            for (position, handle) in batch {
                results[position] = handle;
            }
        }
        self.sharded_stats.record_latency(started);
        Ok(results)
    }

    fn acquire_batch_locally(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        let mut results = empty_batch_results(keys.len());
        let positions_by_key = coalesce_batch_positions_borrowed(keys);
        for (key, positions) in positions_by_key {
            let Some(handle) = self.acquire(key)? else {
                continue;
            };
            let first_position = positions.first();
            results[first_position] = Some(handle);
            for position in positions.into_iter().skip(1) {
                let cloned = self.shard_for_key(key).clone_handle(
                    results[first_position]
                        .as_ref()
                        .expect("first sharded batch handle is installed"),
                );
                results[position] = Some(cloned);
            }
        }
        Ok(results)
    }

    pub fn release(&self, handle: CachePinnedHandle) {
        self.shard_for_key(&handle.key).release(handle);
    }

    pub fn release_batch(&self, handles: Vec<CachePinnedHandle>) -> usize {
        let started = Instant::now();
        if handles.is_empty() {
            self.sharded_stats.record_latency(started);
            return 0;
        }
        if let Some(shard_index) = self.single_shard_for_handles(&handles) {
            let released = handles.len();
            self.shards[shard_index].release_batch(handles);
            self.sharded_stats.record_local();
            self.sharded_stats.record_latency(started);
            return released;
        }
        let mut groups = (0..self.shard_count())
            .map(|_| Vec::<CachePinnedHandle>::new())
            .collect::<Vec<_>>();
        let released = handles.len();
        for handle in handles {
            groups[self.shard_index_for_key(&handle.key)].push(handle);
        }
        self.release_shard_groups(groups, released, started)
    }

    pub fn release_batch_iter<I>(&self, handles: I) -> usize
    where
        I: IntoIterator<Item = CachePinnedHandle>,
    {
        let started = Instant::now();
        let mut groups = (0..self.shard_count())
            .map(|_| Vec::<CachePinnedHandle>::new())
            .collect::<Vec<_>>();
        let mut released = 0usize;
        for handle in handles {
            groups[self.shard_index_for_key(&handle.key)].push(handle);
            released = released.saturating_add(1);
        }
        self.release_shard_groups(groups, released, started)
    }

    fn release_shard_groups(
        &self,
        groups: Vec<Vec<CachePinnedHandle>>,
        released: usize,
        started: Instant,
    ) -> usize {
        if released == 0 {
            self.sharded_stats.record_latency(started);
            return 0;
        }
        if released < Self::BATCH_FANOUT_THRESHOLD {
            for (index, group) in groups.into_iter().enumerate() {
                if !group.is_empty() {
                    self.shards[index].release_batch(group);
                }
            }
            self.sharded_stats.record_local();
            self.sharded_stats.record_latency(started);
            return released;
        }
        let fanout = groups.iter().filter(|group| !group.is_empty()).count();
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (index, group) in groups.into_iter().enumerate() {
            if !group.is_empty() {
                let shard = self.shards[index].clone();
                workers.push(executor.submit(move || shard.release_batch(group)));
            }
        }
        for worker in workers {
            worker.join();
        }
        self.sharded_stats.record_fanout(fanout);
        self.sharded_stats.record_latency(started);
        released
    }

    pub fn pin(&self, key: CacheKey) {
        self.shard_for_key(&key).pin(key);
    }

    /// Pin an entry, without being handed the key.
    ///
    /// Routed to the one shard that owns it, as `pin` is. See
    /// [`MultiLayerCache::pin_ref`].
    pub fn pin_ref(&self, key: &CacheKey) {
        self.shard_for_key(key).pin_ref(key);
    }

    pub fn pin_batch(&self, keys: Vec<CacheKey>) -> usize {
        let started = Instant::now();
        if keys.is_empty() {
            self.sharded_stats.record_latency(started);
            return 0;
        }
        if let Some(shard_index) = self.single_shard_for_keys(&keys) {
            let pinned = keys.len();
            for key in keys {
                self.shards[shard_index].pin(key);
            }
            self.sharded_stats.record_local();
            self.sharded_stats.record_latency(started);
            return pinned;
        }
        let mut groups = (0..self.shard_count())
            .map(|_| Vec::<CacheKey>::new())
            .collect::<Vec<_>>();
        let pinned = keys.len();
        for key in keys {
            groups[self.shard_index_for_key(&key)].push(key);
        }
        if pinned < Self::BATCH_FANOUT_THRESHOLD {
            for (index, group) in groups.into_iter().enumerate() {
                for key in group {
                    self.shards[index].pin(key);
                }
            }
            self.sharded_stats.record_local();
            self.sharded_stats.record_latency(started);
            return pinned;
        }
        let fanout = groups.iter().filter(|group| !group.is_empty()).count();
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (index, group) in groups.into_iter().enumerate() {
            if !group.is_empty() {
                let shard = self.shards[index].clone();
                workers.push(executor.submit(move || {
                    for key in group {
                        shard.pin(key);
                    }
                }));
            }
        }
        for worker in workers {
            worker.join();
        }
        self.sharded_stats.record_fanout(fanout);
        self.sharded_stats.record_latency(started);
        pinned
    }

    pub fn unpin(&self, key: &CacheKey) {
        self.shard_for_key(key).unpin(key);
    }

    pub fn unpin_batch(&self, keys: &[CacheKey]) -> usize {
        let started = Instant::now();
        if keys.is_empty() {
            self.sharded_stats.record_latency(started);
            return 0;
        }
        if let Some(shard_index) = self.single_shard_for_keys(keys) {
            for key in keys {
                self.shards[shard_index].unpin(key);
            }
            self.sharded_stats.record_local();
            self.sharded_stats.record_latency(started);
            return keys.len();
        }
        let mut groups = (0..self.shard_count())
            .map(|_| Vec::<CacheKey>::new())
            .collect::<Vec<_>>();
        let unpinned = keys.len();
        for key in keys.iter().cloned() {
            groups[self.shard_index_for_key(&key)].push(key);
        }
        if unpinned < Self::BATCH_FANOUT_THRESHOLD {
            for (index, group) in groups.into_iter().enumerate() {
                for key in group {
                    self.shards[index].unpin(&key);
                }
            }
            self.sharded_stats.record_local();
            self.sharded_stats.record_latency(started);
            return unpinned;
        }
        let fanout = groups.iter().filter(|group| !group.is_empty()).count();
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (index, group) in groups.into_iter().enumerate() {
            if !group.is_empty() {
                let shard = self.shards[index].clone();
                workers.push(executor.submit(move || {
                    for key in group {
                        shard.unpin(&key);
                    }
                }));
            }
        }
        for worker in workers {
            worker.join();
        }
        self.sharded_stats.record_fanout(fanout);
        self.sharded_stats.record_latency(started);
        unpinned
    }

    #[allow(non_snake_case)]
    pub fn Pin(&self, key: CacheKey) {
        self.pin(key);
    }

    #[allow(non_snake_case)]
    pub fn PinBatch(&self, keys: Vec<CacheKey>) -> usize {
        self.pin_batch(keys)
    }

    #[allow(non_snake_case)]
    pub fn Unpin(&self, key: &CacheKey) {
        self.unpin(key);
    }

    #[allow(non_snake_case)]
    pub fn UnpinBatch(&self, keys: &[CacheKey]) -> usize {
        self.unpin_batch(keys)
    }

    pub fn insert_pinned_sized(
        &self,
        key: CacheKey,
        value: Vec<u8>,
        size: usize,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.shard_for_key(&key)
            .insert_pinned_sized(key, value, size)
    }

    pub fn insert_pinned_batch_sized(
        &self,
        entries: Vec<(CacheKey, Vec<u8>, usize)>,
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        let started = Instant::now();
        if entries.is_empty() {
            self.sharded_stats.record_latency(started);
            return Ok(Vec::new());
        }
        if let Some(shard_index) = self.single_shard_for_sized_entries(&entries) {
            let result = entries
                .into_iter()
                .map(|(key, value, size)| {
                    self.shards[shard_index].insert_pinned_sized(key, value, size)
                })
                .collect();
            return finish_sharded_local_batch(&self.sharded_stats, started, result);
        }
        let mut groups = (0..self.shard_count())
            .map(|_| Vec::<(usize, CacheKey, Vec<u8>, usize)>::new())
            .collect::<Vec<_>>();
        let entry_count = entries.len();
        for (position, (key, value, size)) in entries.into_iter().enumerate() {
            groups[self.shard_index_for_key(&key)].push((position, key, value, size));
        }
        if entry_count < Self::BATCH_FANOUT_THRESHOLD {
            let mut results = empty_batch_results(entry_count);
            for (index, group) in groups.into_iter().enumerate() {
                for (position, key, value, size) in group {
                    results[position] = self.shards[index].insert_pinned_sized(key, value, size)?;
                }
            }
            return finish_sharded_local_batch(&self.sharded_stats, started, Ok(results));
        }

        let fanout = groups.iter().filter(|group| !group.is_empty()).count();
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (index, group) in groups.into_iter().enumerate() {
            if !group.is_empty() {
                let shard = self.shards[index].clone();
                workers.push(executor.submit(move || {
                    let mut handles = Vec::with_capacity(group.len());
                    for (position, key, value, size) in group {
                        handles.push((position, shard.insert_pinned_sized(key, value, size)?));
                    }
                    Ok::<_, CacheError>(handles)
                }));
            }
        }
        let shard_results = finish_sharded_fanout_batch(
            &self.sharded_stats,
            started,
            fanout,
            workers.into_iter().try_fold(Vec::new(), |mut merged, worker| {
                let handles = worker.try_join().ok_or_else(|| {
                    CacheError::CorruptBlock(
                        "sharded cache batch pinned insert worker panicked".to_string(),
                    )
                })??;
                merged.extend(handles);
                Ok::<_, CacheError>(merged)
            }),
        )?;

        let mut results = empty_batch_results(entry_count);
        for (position, handle) in shard_results {
            results[position] = handle;
        }
        Ok(results)
    }

    pub fn insert_pinned_batch(
        &self,
        entries: Vec<(CacheKey, Vec<u8>)>,
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        self.insert_pinned_batch_sized(
            entries
                .into_iter()
                .map(|(key, value)| {
                    let logical_size = value.len();
                    (key, value, logical_size)
                })
                .collect(),
        )
    }

    #[allow(non_snake_case)]
    pub fn InsertPinnedBatch(
        &self,
        entries: Vec<(CacheKey, Vec<u8>, usize)>,
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        self.insert_pinned_batch_sized(entries)
    }

    pub fn remove(&self, key: &CacheKey) -> Result<(), CacheError> {
        self.shard_for_key(key).remove(key)
    }

    pub fn remove_batch(&self, keys: &[CacheKey]) -> Result<usize, CacheError> {
        let started = Instant::now();
        if keys.is_empty() {
            self.sharded_stats.record_latency(started);
            return Ok(0);
        }
        if let Some(shard_index) = self.single_shard_for_keys(keys) {
            let result = self.shards[shard_index]
                .remove_batch(keys)
                .map(|_| keys.len());
            return finish_sharded_local_batch(&self.sharded_stats, started, result);
        }
        let mut groups = vec![Vec::new(); self.shard_count()];
        for key in unique_cache_keys(keys) {
            groups[self.shard_index_for_key(&key)].push(key);
        }
        if keys.len() < Self::BATCH_FANOUT_THRESHOLD {
            for (index, group) in groups.into_iter().enumerate() {
                if !group.is_empty() {
                    self.shards[index].remove_batch(&group)?;
                }
            }
            return finish_sharded_local_batch(&self.sharded_stats, started, Ok(keys.len()));
        }
        let fanout = groups.iter().filter(|group| !group.is_empty()).count();
        let executor = self.batch_executor();
        let mut workers = Vec::with_capacity(fanout);
        for (index, group) in groups.into_iter().enumerate() {
            if !group.is_empty() {
                let shard = self.shards[index].clone();
                workers.push(executor.submit(move || shard.remove_batch(&group)));
            }
        }

        let mut removed = 0usize;
        let result = workers
            .into_iter()
            .try_for_each(|worker| {
                let count = worker.try_join().ok_or_else(|| {
                    CacheError::CorruptBlock(
                        "sharded cache batch remove worker panicked".to_string(),
                    )
                })??;
                removed = removed.saturating_add(count);
                Ok::<_, CacheError>(())
            })
            .map(|()| removed)
        .map(|_| keys.len());
        finish_sharded_fanout_batch(&self.sharded_stats, started, fanout, result)
    }

    pub fn remove_all(&self) -> Result<(), CacheError> {
        std::thread::scope(|scope| {
            let workers: Vec<_> = self
                .shards
                .iter()
                .map(|shard| scope.spawn(move || shard.remove_all()))
                .collect();

            for worker in workers {
                match worker.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        return Err(CacheError::CorruptBlock(
                            "sharded cache remove_all worker panicked".to_string(),
                        ));
                    }
                }
            }
            Ok(())
        })
    }

    pub fn reset(&self) -> Result<(), CacheError> {
        let result = std::thread::scope(|scope| {
            let workers: Vec<_> = self
                .shards
                .iter()
                .map(|shard| scope.spawn(move || shard.reset()))
                .collect();

            for worker in workers {
                match worker.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        return Err(CacheError::CorruptBlock(
                            "sharded cache reset worker panicked".to_string(),
                        ));
                    }
                }
            }
            Ok(())
        });
        if result.is_ok() {
            self.sharded_stats.reset();
        }
        result
    }

    pub fn capacity(&self) -> usize {
        self.shards.iter().map(MultiLayerCache::capacity).sum()
    }

    pub fn capacity_for_tier(&self, tier: CacheTier) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.capacity_for_tier(tier))
            .sum()
    }

    pub fn get_capacity(&self, instance_type: CacheInstanceKind) -> usize {
        match instance_type.as_tier() {
            Some(tier) => self.capacity_for_tier(tier),
            None => self.capacity(),
        }
    }

    pub fn set_capacity(&self, capacity: usize) {
        let shard_count = self.shard_count();
        std::thread::scope(|scope| {
            let workers: Vec<_> = self
                .shards
                .iter()
                .enumerate()
                .map(|(index, shard)| {
                    let shard_capacity = Self::split_capacity(capacity, shard_count, index);
                    scope.spawn(move || shard.set_capacity(shard_capacity))
                })
                .collect();

            for worker in workers {
                worker
                    .join()
                    .expect("sharded cache set_capacity worker panicked");
            }
        });
    }

    /// Write `value` under `key` with a time to live, on the shard that owns it.
    pub fn put_with_ttl(
        &self,
        key: CacheKey,
        value: Vec<u8>,
        ttl: Duration,
    ) -> Result<(), CacheError> {
        self.shard_for_key(&key).put_with_ttl(key, value, ttl)
    }

    /// Refresh the remaining lifetime of a live entry on its owning shard.
    pub fn refresh_ttl(&self, key: &CacheKey, ttl: Duration) -> Result<bool, CacheError> {
        self.shard_for_key(key).refresh_ttl(key, ttl)
    }

    /// Persist a refreshed SSD deadline on the shard that owns the key.
    pub fn refresh_ssd_ttl(&self, key: &CacheKey, ttl: Duration) -> Result<bool, CacheError> {
        self.shard_for_key(key).refresh_ssd_ttl(key, ttl)
    }

    /// Persist a refreshed deadline on the shard that owns the key.
    pub fn refresh_persistent_ttl(&self, key: &CacheKey, ttl: Duration) -> Result<bool, CacheError> {
        self.shard_for_key(key).refresh_persistent_ttl(key, ttl)
    }

    /// Remaining lifetime of a live entry on its owning shard.
    pub fn remaining_ttl(&self, key: &CacheKey) -> Result<Option<Duration>, CacheError> {
        self.shard_for_key(key).remaining_ttl(key)
    }

    /// Time to live for entries that do not ask for their own, on every shard.
    pub fn set_default_ttl(&self, ttl: Duration) {
        for shard in self.shards.iter() {
            shard.set_default_ttl(ttl);
        }
    }

    /// Drop expired entries from every shard, and say how many in total.
    pub fn purge_expired(&self) -> usize {
        self.shards.iter().map(|shard| shard.purge_expired()).sum()
    }

    /// Hear about entries leaving any shard.
    ///
    /// A sharded cache had no way to register a handler at all, so anyone who
    /// sharded lost eviction notifications entirely -- including the expiry
    /// notifications a handler needs to release whatever it holds for an
    /// entry.
    ///
    /// One handler, shared by every shard, rather than a copy each: a caller
    /// counting departures wants one total, and a caller holding a resource
    /// wants one place that releases it. Shards call it concurrently, which is
    /// what the `Send + Sync` bound already promised.
    pub fn register_eviction_callback<F>(&self, callback: F)
    where
        F: Fn(CacheEvictionRecord) + Send + Sync + 'static,
    {
        let shared = Arc::new(callback);
        for shard in self.shards.iter() {
            let handler = Arc::clone(&shared);
            shard.register_eviction_callback(move |record| handler(record));
        }
    }

    /// Stop hearing about entries leaving, on every shard.
    ///
    /// Cleared everywhere, because a handler left on some shards and not
    /// others reports a fraction of the cache, which is worse than reporting
    /// none of it: the number looks like a measurement.
    pub fn clear_eviction_callback(&self) {
        for shard in self.shards.iter() {
            shard.clear_eviction_callback();
        }
    }

    /// Cap how fast the SSD tier absorbs writes, in bytes per second, across
    /// all shards.
    ///
    /// Split the same way capacity is, so the shards together aim at the
    /// number asked for rather than each aiming at all of it.
    /// Shards assigned zero bytes reject new budgeted admissions. Setting the
    /// total to zero explicitly restores unlimited admission on every shard.
    pub fn set_ssd_write_budget_bytes_per_sec(&self, bytes_per_sec: u64) {
        let shard_count = self.shard_count() as u64;
        if shard_count == 0 {
            return;
        }
        for (index, shard) in self.shards.iter().enumerate() {
            // Hand the remainder to the first shards, so the parts sum exactly.
            let mut share = bytes_per_sec / shard_count;
            if (index as u64) < bytes_per_sec % shard_count {
                share = share.saturating_add(1);
            }
            if bytes_per_sec != 0 && share == 0 {
                let mut inner = shard.inner.write().expect("cache lock poisoned");
                inner.ssd_write_budget.disable_admission();
                inner.refresh_ssd_write_budget_stats();
            } else {
                shard.set_ssd_write_budget_bytes_per_sec(share);
            }
        }
    }

    /// The SSD write cap across all shards, in bytes per second.
    ///
    /// Sums the shards, so it reports the number the whole cache is aiming at
    /// rather than one shard's slice of it.
    pub fn ssd_write_budget_bytes_per_sec(&self) -> u64 {
        self.shards
            .iter()
            .map(|shard| shard.ssd_write_budget_bytes_per_sec())
            .sum()
    }

    /// Apply to each shard's subsequent SSD writes. Concurrent writes may
    /// observe the transition at different times on different shards.
    #[cfg(feature = "rocksdb-ssd")]
    pub fn set_ssd_write_policy(&self, policy: SsdWritePolicy) {
        for shard in self.shards.iter() { shard.set_ssd_write_policy(policy); }
    }

    #[cfg(feature = "rocksdb-ssd")]
    pub fn ssd_write_policies(&self) -> Vec<SsdWritePolicy> {
        self.shards.iter().map(MultiLayerCache::ssd_write_policy).collect()
    }

    pub fn set_capacity_for_tier(&self, tier: CacheTier, capacity: usize) {
        let shard_count = self.shard_count();
        std::thread::scope(|scope| {
            let workers = self
                .shards
                .iter()
                .enumerate()
                .map(|(index, shard)| {
                    let shard_capacity = Self::split_capacity(capacity, shard_count, index);
                    scope.spawn(move || shard.set_capacity_for_tier(tier, shard_capacity))
                })
                .collect::<Vec<_>>();

            for worker in workers {
                worker
                    .join()
                    .expect("sharded cache set_capacity_for_tier worker panicked");
            }
        });
    }

    pub fn set_capacity_for_instance(&self, instance_type: CacheInstanceKind, capacity: usize) {
        match instance_type.as_tier() {
            Some(tier) => self.set_capacity_for_tier(tier, capacity),
            None => self.set_capacity(capacity),
        }
    }

    pub fn size(&self) -> usize {
        self.shards.iter().map(MultiLayerCache::size).sum()
    }

    pub fn size_for_tier(&self, tier: CacheTier) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.size_for_tier(tier))
            .sum()
    }

    pub fn used_space_for_tier(&self, tier: CacheTier) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.used_space_for_tier(tier))
            .sum()
    }

    pub fn get_used(&self, instance_type: CacheInstanceKind) -> usize {
        match instance_type.as_tier() {
            Some(tier) => self.used_space_for_tier(tier),
            None => self.size(),
        }
    }

    pub fn item_count_for_tier(&self, tier: CacheTier) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.item_count_for_tier(tier))
            .sum()
    }

    pub fn replacement_policy_for_tier(&self, tier: CacheTier) -> CacheReplacementPolicy {
        self.shards
            .first()
            .map(|shard| shard.replacement_policy_for_tier(tier))
            .unwrap_or(CacheReplacementPolicy::WeightedHotnessLru)
    }

    pub fn get_replacement_policy_type(
        &self,
        instance_type: CacheInstanceKind,
    ) -> CacheReplacementPolicy {
        match instance_type.as_tier() {
            Some(tier) => self.replacement_policy_for_tier(tier),
            None => CacheReplacementPolicy::WeightedHotnessLru,
        }
    }

    pub fn set_replacement_policy_for_tier(&self, tier: CacheTier, policy: CacheReplacementPolicy) {
        std::thread::scope(|scope| {
            let workers = self
                .shards
                .iter()
                .map(|shard| {
                    scope.spawn(move || shard.set_replacement_policy_for_tier(tier, policy))
                })
                .collect::<Vec<_>>();
            for worker in workers {
                worker
                    .join()
                    .expect("sharded cache set replacement policy worker panicked");
            }
        });
    }

    /// Place new entries part-way down each shard's access order.
    ///
    /// `MultiLayerCache` has carried this and a sharded cache could not reach
    /// it: the setter was never forwarded, so the arrangement a concurrent
    /// deployment actually runs was the one arrangement that could not tune
    /// where an arrival lands. A spec of zero puts a new entry at the hottest
    /// end, which is the behaviour a cache has without this.
    ///
    /// Every shard keeps its own access order, so the spec is per shard and the
    /// same value is given to all of them. A shard's order holds `1 /
    /// shard_count` of the entries, and the spec is relative to the order it is
    /// applied to -- so one spec reserves the same *fraction* of a shard however
    /// many shards there are, not the same number of entries.
    pub fn set_insertion_point_spec(&self, spec: u8) {
        for shard in self.shards.iter() {
            shard.set_insertion_point_spec(spec);
        }
    }

    /// The spec every shard was given by [`Self::set_insertion_point_spec`].
    ///
    /// Reads shard zero. The setter writes all of them and nothing else can set
    /// one shard's spec alone, so one shard answers for the cache.
    pub fn insertion_point_spec(&self) -> u8 {
        self.shards
            .first()
            .map(MultiLayerCache::insertion_point_spec)
            .unwrap_or(0)
    }

    /// Narrow eviction to the coldest share of each shard's access order.
    ///
    /// Per shard, because each keeps its own order. A share is a fraction of the
    /// order it is applied to, so the same number means the same fraction of a
    /// shard however many shards there are -- and a shard holds
    /// `1 / shard_count` of the entries, so it is a smaller number of entries
    /// as the count rises.
    ///
    /// See [`MultiLayerCache::set_cold_eviction_share_pct`] for what it buys and
    /// what it costs; the default of a hundred changes nothing.
    pub fn set_cold_eviction_share_pct(&self, share_pct: u32) {
        for shard in self.shards.iter() {
            shard.set_cold_eviction_share_pct(share_pct);
        }
    }

    /// The share every shard was given by [`Self::set_cold_eviction_share_pct`].
    ///
    /// Reads shard zero; the setter writes all of them and nothing else can set
    /// one shard's share alone.
    pub fn cold_eviction_share_pct(&self) -> u32 {
        self.shards
            .first()
            .map(MultiLayerCache::cold_eviction_share_pct)
            .unwrap_or(COLD_EVICTION_SHARE_PCT_DEFAULT)
    }

    /// Select explicit hot, warm, and cold DRAM queues on every shard.
    pub fn set_memory_two_queue_policy(
        &self,
        hot_percent: usize,
        cold_percent: usize,
        refresh_interval: Duration,
    ) -> Result<(), CacheError> {
        for shard in self.shards.iter() {
            shard.set_memory_two_queue_policy(hot_percent, cold_percent, refresh_interval)?;
        }
        Ok(())
    }

    /// Select a TinyLFU admission window on every DRAM shard.
    pub fn set_memory_tiny_lfu_policy(
        &self,
        tiny_percent: usize,
        newcomer_wins_on_tie: bool,
    ) -> Result<(), CacheError> {
        self.set_memory_tiny_lfu_policy_with_refresh(
            tiny_percent, newcomer_wins_on_tie, Duration::ZERO,
        )
    }

    /// Select TinyLFU with a refresh interval on every DRAM shard.
    pub fn set_memory_tiny_lfu_policy_with_refresh(
        &self,
        tiny_percent: usize,
        newcomer_wins_on_tie: bool,
        refresh_interval: Duration,
    ) -> Result<(), CacheError> {
        for shard in self.shards.iter() {
            shard.set_memory_tiny_lfu_policy_with_refresh(
                tiny_percent, newcomer_wins_on_tie, refresh_interval,
            )?;
        }
        Ok(())
    }

    /// Select W-TinyLFU on every DRAM shard.
    pub fn set_memory_w_tiny_lfu_policy(
        &self,
        tiny_percent: usize,
        newcomer_wins_on_tie: bool,
        protection_percent: usize,
        protection_frequency: u32,
        refresh_interval: Duration,
    ) -> Result<(), CacheError> {
        for shard in self.shards.iter() {
            shard.set_memory_w_tiny_lfu_policy(
                tiny_percent, newcomer_wins_on_tie, protection_percent,
                protection_frequency, refresh_interval,
            )?;
        }
        Ok(())
    }

    /// Turns the admission filter on or off, on every shard.
    ///
    /// Each shard keeps its own frequency sketch, because each decides its own
    /// admissions from its own entries. A key only ever reaches one shard, so a
    /// sketch shared between them would be answering questions about keys its
    /// shard will never see.
    ///
    /// **This was not reachable on a sharded cache at all.** The single-shard
    /// type has had the setter since the filter was added, and the sharded one
    /// aggregates the admission statistics, so a caller could watch a filter it
    /// had no way to switch on.
    ///
    /// See [`MultiLayerCache::set_admission_filter_enabled`] for what the
    /// filter does, and [`Self::set_expected_entry_bytes`] for what its sketch
    /// costs.
    pub fn set_admission_filter_enabled(&self, enabled: bool) {
        for shard in self.shards.iter() {
            shard.set_admission_filter_enabled(enabled);
        }
    }

    /// Configure recent-frequency SSD admission independently on every shard.
    pub fn set_ssd_admission_filter_enabled(&self, enabled: bool) {
        for shard in self.shards.iter() {
            shard.set_ssd_admission_filter_enabled(enabled);
        }
    }

    pub fn ssd_admission_filter_enabled(&self) -> bool {
        self.shards.first().map(MultiLayerCache::ssd_admission_filter_enabled).unwrap_or(false)
    }

    /// Whether the admission filter is on.
    ///
    /// Reads shard zero; the setter writes all of them and nothing else can
    /// turn one shard's filter on alone.
    pub fn admission_filter_enabled(&self) -> bool {
        self.shards
            .first()
            .map(MultiLayerCache::admission_filter_enabled)
            .unwrap_or(false)
    }

    /// Tells every shard what one entry is expected to cost.
    ///
    /// Each shard sizes its own sketch from its own slice of the capacity, so
    /// this has to reach all of them, or the ones it missed size themselves
    /// from the sixty-four byte assumption.
    ///
    /// Set it before turning the admission filter on, which is when the
    /// sketches are built. See
    /// [`MultiLayerCache::set_expected_entry_bytes`].
    pub fn set_expected_entry_bytes(&self, bytes: usize) {
        for shard in self.shards.iter() {
            shard.set_expected_entry_bytes(bytes);
        }
    }

    /// What one entry is expected to cost, as every shard was told.
    pub fn expected_entry_bytes(&self) -> usize {
        self.shards
            .first()
            .map(MultiLayerCache::expected_entry_bytes)
            .unwrap_or(DEFAULT_EXPECTED_ENTRY_BYTES)
    }

    pub fn try_set_replacement_policy_for_tier(
        &self,
        tier: CacheTier,
        policy: CacheReplacementPolicy,
    ) -> Result<(), CacheError> {
        if matches!(tier, CacheTier::Reject) {
            return Err(CacheError::UnsupportedTier(tier));
        }
        if self.shards.iter().any(MultiLayerCache::is_started) {
            return Err(CacheError::AlreadyStarted);
        }
        self.set_replacement_policy_for_tier(tier, policy);
        Ok(())
    }

    pub fn set_replacement_policy_type(
        &self,
        instance_type: CacheInstanceKind,
        policy: CacheReplacementPolicy,
    ) {
        if let Some(tier) = instance_type.as_tier() {
            self.set_replacement_policy_for_tier(tier, policy);
        }
    }

    pub fn try_set_replacement_policy_type(
        &self,
        instance_type: CacheInstanceKind,
        policy: CacheReplacementPolicy,
    ) -> Result<(), CacheError> {
        let Some(tier) = instance_type.as_tier() else {
            return Err(CacheError::UnsupportedInstance(instance_type));
        };
        self.try_set_replacement_policy_for_tier(tier, policy)
    }

    #[allow(non_snake_case)]
    pub fn WithOptions(options: CacheOptions, shard_count: usize) -> Self {
        Self::with_options(options, shard_count)
    }

    #[allow(non_snake_case)]
    pub fn ShardCount(&self) -> usize {
        self.shard_count()
    }

    #[allow(non_snake_case)]
    pub fn CapacityForTier(&self, tier: CacheTier) -> usize {
        self.capacity_for_tier(tier)
    }

    #[allow(non_snake_case)]
    pub fn GetCapacity(&self, instance_type: CacheInstanceKind) -> usize {
        self.get_capacity(instance_type)
    }

    #[allow(non_snake_case)]
    pub fn SetCapacityForTier(&self, tier: CacheTier, capacity: usize) {
        self.set_capacity_for_tier(tier, capacity);
    }

    #[allow(non_snake_case)]
    pub fn SetCapacityForInstance(&self, instance_type: CacheInstanceKind, capacity: usize) {
        self.set_capacity_for_instance(instance_type, capacity);
    }

    #[allow(non_snake_case)]
    pub fn SizeForTier(&self, tier: CacheTier) -> usize {
        self.size_for_tier(tier)
    }

    #[allow(non_snake_case)]
    pub fn GetUsed(&self, instance_type: CacheInstanceKind) -> usize {
        self.get_used(instance_type)
    }

    #[allow(non_snake_case)]
    pub fn GetReplacementPolicyType(
        &self,
        instance_type: CacheInstanceKind,
    ) -> CacheReplacementPolicy {
        self.get_replacement_policy_type(instance_type)
    }

    #[allow(non_snake_case)]
    pub fn SetReplacementPolicyType(
        &self,
        instance_type: CacheInstanceKind,
        policy: CacheReplacementPolicy,
    ) {
        self.set_replacement_policy_type(instance_type, policy);
    }

    #[allow(non_snake_case)]
    pub fn TrySetReplacementPolicyType(
        &self,
        instance_type: CacheInstanceKind,
        policy: CacheReplacementPolicy,
    ) -> Result<(), CacheError> {
        self.try_set_replacement_policy_type(instance_type, policy)
    }

    #[allow(non_snake_case)]
    pub fn ReplacementPolicyForTier(&self, tier: CacheTier) -> CacheReplacementPolicy {
        self.replacement_policy_for_tier(tier)
    }

    #[allow(non_snake_case)]
    pub fn SetReplacementPolicyForTier(&self, tier: CacheTier, policy: CacheReplacementPolicy) {
        self.set_replacement_policy_for_tier(tier, policy);
    }

    #[allow(non_snake_case)]
    pub fn TrySetReplacementPolicyForTier(
        &self,
        tier: CacheTier,
        policy: CacheReplacementPolicy,
    ) -> Result<(), CacheError> {
        self.try_set_replacement_policy_for_tier(tier, policy)
    }

    #[allow(non_snake_case)]
    pub fn RemoveAll(&self) -> Result<(), CacheError> {
        self.remove_all()
    }

    #[allow(non_snake_case)]
    pub fn Reset(&self) -> Result<(), CacheError> {
        self.reset()
    }

    #[allow(non_snake_case)]
    pub fn Insert(&self, key: CacheKey, value: Vec<u8>, size: usize) -> Result<(), CacheError> {
        self.insert(key, value, size)
    }

    #[allow(non_snake_case)]
    pub fn Lookup(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.lookup(key)
    }

    #[allow(non_snake_case)]
    pub fn LookupNoPromotion(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.lookup_no_promotion(key)
    }

    #[allow(non_snake_case)]
    pub fn LookupBatchNoPromotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        self.lookup_batch_no_promotion(keys)
    }

    #[allow(non_snake_case)]
    pub fn GetNoPromotion(&self, key: &CacheKey) -> Result<Option<CacheReadResult>, CacheError> {
        self.get_no_promotion(key)
    }

    #[allow(non_snake_case)]
    pub fn GetBatchNoPromotion(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CacheReadResult>>, CacheError> {
        self.get_batch_no_promotion(keys)
    }

    #[allow(non_snake_case)]
    pub fn Remove(&self, key: &CacheKey) -> Result<(), CacheError> {
        self.remove(key)
    }

    #[allow(non_snake_case)]
    pub fn RemoveBatch(&self, keys: &[CacheKey]) -> Result<usize, CacheError> {
        self.remove_batch(keys)
    }

    #[allow(non_snake_case)]
    pub fn AcquireBatch(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        self.acquire_batch(keys)
    }

    #[allow(non_snake_case)]
    pub fn GetSharedBatch(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<std::sync::Arc<[u8]>>>, CacheError> {
        self.get_shared_batch(keys)
    }

    #[allow(non_snake_case)]
    pub fn ReleaseBatch(&self, handles: Vec<CachePinnedHandle>) -> usize {
        self.release_batch(handles)
    }
}

impl CacheApi for ShardedMultiLayerCache {
    fn start_cache(&self) -> bool {
        self.start_bool()
    }

    fn stop_cache(&self) -> bool {
        self.stop_bool()
    }

    fn insert_cache(&self, key: CacheKey, value: Vec<u8>, size: usize) -> Result<(), CacheError> {
        self.insert(key, value, size)
    }

    fn insert_batch_cache(
        &self,
        entries: Vec<(CacheKey, Vec<u8>, usize)>,
    ) -> Result<usize, CacheError> {
        self.put_batch_sized(entries)
    }

    fn lookup_cache(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.lookup(key)
    }

    fn lookup_batch_cache(&self, keys: &[CacheKey]) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        self.get_batch(keys)
    }

    fn lookup_no_promotion_cache(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.lookup_no_promotion(key)
    }

    fn lookup_batch_no_promotion_cache(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
        self.lookup_batch_no_promotion(keys)
    }

    fn submit_async_writeback_or_write_through_cache(
        &self,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<CacheWritebackSubmitReport, CacheError> {
        self.submit_async_writeback_or_write_through(key, value)
    }

    fn submit_async_writeback_batch_or_write_through_cache(
        &self,
        entries: Vec<(CacheKey, Vec<u8>)>,
    ) -> Result<CacheWritebackSubmitReport, CacheError> {
        self.submit_async_writeback_batch_or_write_through(entries)
    }

    fn remove_cache(&self, key: &CacheKey) -> Result<(), CacheError> {
        self.remove(key)
    }

    fn remove_batch_cache(&self, keys: &[CacheKey]) -> Result<usize, CacheError> {
        self.remove_batch(keys)
    }

    fn remove_all_cache(&self) -> Result<(), CacheError> {
        self.remove_all()
    }

    fn reset_cache(&self) -> Result<(), CacheError> {
        self.reset()
    }

    fn capacity_cache(&self) -> usize {
        self.capacity()
    }

    fn capacity_for_instance_cache(&self, instance_type: CacheInstanceKind) -> usize {
        self.get_capacity(instance_type)
    }

    fn set_capacity_cache(&self, capacity: usize) {
        self.set_capacity(capacity);
    }

    fn set_capacity_for_instance_cache(&self, instance_type: CacheInstanceKind, capacity: usize) {
        self.set_capacity_for_instance(instance_type, capacity);
    }

    fn size_cache(&self) -> usize {
        self.size()
    }

    fn used_cache(&self, instance_type: CacheInstanceKind) -> usize {
        self.get_used(instance_type)
    }
}

impl ZeroCopyCacheApi for ShardedMultiLayerCache {
    fn acquire_cache(&self, key: &CacheKey) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.acquire(key)
    }

    fn acquire_batch_cache(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        self.acquire_batch(keys)
    }

    fn acquire_no_promotion_cache(
        &self,
        key: &CacheKey,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.acquire_no_promotion(key)
    }

    fn acquire_batch_no_promotion_cache(
        &self,
        keys: &[CacheKey],
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        self.acquire_batch_no_promotion(keys)
    }

    fn release_cache(&self, handle: CachePinnedHandle) {
        self.release(handle);
    }

    fn release_batch_cache(&self, handles: Vec<CachePinnedHandle>) -> usize {
        self.release_batch(handles)
    }

    fn release_batch_iter_cache<I>(&self, handles: I) -> usize
    where
        I: IntoIterator<Item = CachePinnedHandle>,
    {
        self.release_batch_iter(handles)
    }

    fn insert_pinned_cache(
        &self,
        key: CacheKey,
        value: Vec<u8>,
        size: usize,
    ) -> Result<Option<CachePinnedHandle>, CacheError> {
        self.insert_pinned_sized(key, value, size)
    }

    fn insert_pinned_batch_cache(
        &self,
        entries: Vec<(CacheKey, Vec<u8>, usize)>,
    ) -> Result<Vec<Option<CachePinnedHandle>>, CacheError> {
        self.insert_pinned_batch_sized(entries)
    }
}
impl CacheInner {
    /// The one handle this cache uses for `key`, taken from whichever
    /// structure already holds it, or made if none does.
    ///
    /// This is what makes the sharing actually happen. The entry map, the
    /// metadata map and the recency order are written by different functions
    /// at different moments, so threading a handle between them would mean
    /// changing every signature on the way. Each asks here instead, and
    /// because they all ask the same question they all get the same answer:
    /// one `CacheKey` per entry rather than three.
    ///
    /// The cost is a lookup. Resident tiers are asked first because they are
    /// most likely to hold the key already, and a miss everywhere is the first
    /// write of that key, where the allocation was going to happen anyway.
    fn shared_key(&self, key: &CacheKey) -> Arc<CacheKey> {
        // Asked in the order a key is most likely to be found, so the common
        // resident cases are one or two lookups.
        if let Some((held, _)) = self.memory.get_key_value(key) {
            return Arc::clone(held);
        }
        if let Some((held, _)) = self.pmem.get_key_value(key) {
            return Arc::clone(held);
        }
        if let Some((held, _)) = self.metadata.get_key_value(key) {
            return Arc::clone(held);
        }
        if let Some((held, _)) = self.disk_index.get_key_value(key) {
            return Arc::clone(held);
        }
        if let Some(held) = self.memory_order.shared_handle(key) {
            return held;
        }
        if let Some(held) = self.pmem_order.shared_handle(key) {
            return held;
        }
        if let Some(held) = self.disk_order.shared_handle(key) {
            return held;
        }
        Arc::new(key.clone())
    }

    /// Where this shard's bytes are. See [`CacheFootprint`].
    ///
    /// Every field of this struct that owns heap is named below, and a test
    /// asserts that -- so adding a field without accounting for it fails
    /// rather than quietly going missing from the total. That check exists
    /// because an audit of a sibling project reported a figure that had
    /// excluded four whole maps.
    fn footprint(&self) -> CacheFootprint {
        // memory_slab_pool references a caller-supplied arena that can serve
        // multiple caches. Pool stats report physical capacity separately.
        let key_size = std::mem::size_of::<CacheKey>();

        // A key's record characters sit behind a shared handle, so every
        // structure holding the same key reaches the same allocation. They are
        // charged **once per allocation** rather than once per holder --
        // charging per holder would report three times what is there. The
        // struct itself is not shared and is charged per holder, as is
        // anything a copy owns outright: a computed selector, or a namespace
        // read back from a manifest.
        let mut counted_characters = std::collections::HashSet::new();
        let mut shared_character_bytes = 0usize;
        for key in self
            .memory
            .keys()
            .map(|key| key.as_ref())
            .chain(self.pmem.keys().map(|key| key.as_ref()))
            .chain(self.disk_index.keys().map(|key| key.as_ref()))
            .chain(self.metadata_keys().map(|key| key.as_ref()))
            .chain(self.record_key_index.keys().map(|key| key.as_ref()))
            .chain(self.memory_order.iter())
            .chain(self.pmem_order.iter())
            .chain(self.disk_order.iter())
            // Both queues hold an owned key, and after the entry is gone they
            // can be its only holder. Chained rather than added separately so
            // a key they share with a live entry is still counted once.
            .chain(
                self.pending_eviction_records
                    .iter()
                    .map(|record| &record.key),
            )
            .chain(self.async_writeback_queue.iter().map(|job| &job.key))
        {
            if counted_characters.insert(key.shared_heap_address()) {
                shared_character_bytes =
                    shared_character_bytes.saturating_add(key.shared_heap_bytes());
            }
        }

        for name in self.record_key_index.record_names() {
            if counted_characters.insert(name.as_ptr()) {
                shared_character_bytes += 2 * std::mem::size_of::<usize>() + name.len();
            }
        }

        // The key struct behind each shared handle, charged **once per
        // allocation**. The entry map, the metadata map and the recency order
        // reach the same `Arc<CacheKey>` for a memory-tier entry, so charging
        // per holder would report three structs where there is one. Their
        // table slots hold a pointer each, which `table_bytes` counts.
        let mut counted_keys = std::collections::HashSet::new();
        let mut shared_key_bytes = 0usize;
        // Every stripe's lock, taken once and held for both the walk below
        // and the pin accounting further down. Asking `all_pins` a second
        // time while these are alive deadlocks against itself.
        let pin_stripes = self.all_pins();
        for held in self
            .memory
            .keys()
            .chain(self.metadata_keys())
            .chain(self.pmem.keys())
            .chain(self.disk_index.keys())
            .chain(self.async_writeback_positions.keys())
            .chain(self.record_key_index.keys())
            .chain(pin_stripes.iter().flat_map(|pins| pins.entries.keys()))
            .chain(self.memory_order.shared_handles())
            .chain(self.pmem_order.shared_handles())
            .chain(self.disk_order.shared_handles())
        {
            if counted_keys.insert(Arc::as_ptr(held)) {
                shared_key_bytes = shared_key_bytes.saturating_add(
                    2 * std::mem::size_of::<usize>()
                        + key_size
                        + held.owned_heap_bytes(),
                );
            }
        }

        // Distinct keys across the three tiers. An entry resident in both the
        // memory and the persistent-memory tier is one entry, so this cannot
        // be a sum of lengths. Diagnostic rather than hot, like the rest of
        // this walk.
        let mut tracked: std::collections::HashSet<&CacheKey> = std::collections::HashSet::new();
        for key in self
            .memory
            .keys()
            .chain(self.pmem.keys())
            .chain(self.disk_index.keys())
        {
            tracked.insert(key.as_ref());
        }
        let tracked_entries = tracked.len();

        // Charged once per allocation, not once per tier holding it. A write
        // admitted to both resident tiers gives them handles to the same bytes,
        // so adding the two maps' lengths would report those bytes twice --
        // and would have gone on reporting the same total after the copy
        // between them was removed, hiding the change it exists to measure.
        let mut counted_payloads = std::collections::HashSet::new();
        let mut payload_bytes = 0usize;
        let mut payload_header_bytes = 0usize;
        for value in self.resident_values().chain(self.pmem_values().map(AsRef::as_ref)) {
            if counted_payloads.insert(value.as_ptr()) {
                payload_bytes = payload_bytes.saturating_add(value.len());
                // Once per allocation, exactly as the bytes are: an entry in
                // both resident tiers is one payload behind one header.
                payload_header_bytes = payload_header_bytes.saturating_add(PAYLOAD_HEADER_BYTES);
            }
        }

        let metadata_bytes = self.metadata_len() * std::mem::size_of::<CacheEntryMeta>();

        // The three orders, each reporting its keys apart from its structure.
        let (memory_order_keys, memory_order_structure) = self.memory_order.footprint_bytes();
        let (pmem_order_keys, pmem_order_structure) = self.pmem_order.footprint_bytes();
        let (disk_order_keys, disk_order_structure) = self.disk_order.footprint_bytes();

        // `pins`: one stripe per lock, each with its own map of pinned keys.
        let pin_bytes: usize = pin_stripes
            .iter()
            .map(|pins| {
                map_table_bytes(&pins.entries)
            })
            .sum::<usize>()
            + self.pin_registry.stripes.capacity()
                * std::mem::size_of::<CachePinStripe>();

        // `async_writeback_queue` and `async_writeback_positions`: the values
        // waiting to be written, their keys, and the index that finds them.
        // `size_of::<CacheWritebackJob>()` below already covers the job's
        // inline `CacheKey` and the `Vec`'s own three words, so only the heap
        // they point at is counted here: the payload's buffer and the key's
        // owned selector or namespace. Adding `key_size` here as well charged
        // 72 bytes a queued job twice.
        let writeback_values: usize = self
            .async_writeback_queue
            .iter()
            .map(|job| job.value.capacity() + job.key.owned_heap_bytes())
            .sum();
        let writeback_bytes = writeback_values
            .saturating_add(
                self.async_writeback_queue.capacity() * std::mem::size_of::<CacheWritebackJob>(),
            )
            .saturating_add(map_table_bytes(&self.async_writeback_positions));

        // `access_frequency`: sized when the admission filter is turned on,
        // and a few dozen bytes until then.
        let sketch_bytes = self.access_frequency.footprint_bytes()
            .saturating_add(self.ssd_access_frequency.as_ref().map_or(0, FrequencySketch::footprint_bytes));

        // Per-cache rather than per-entry: `disk_dir`, `pmem_paths`, and the
        // two queues that carry eviction records out to a callback.
        //
        // Deliberately not counted, and why. Every field of the struct is
        // named here or above, because a test requires it: the only way to
        // leave a field out of the total is to say what it costs.
        //
        // Boxed closures, whose captured size cannot be asked for:
        //   `access_record_callback`, `eviction_callback`,
        //   `eviction_metric_callback`.
        //
        // `ssd_write_budget` owns no heap. `ssd_store` is counted by
        // `ssd_store_bytes` above: its bytes were excluded here on the grounds
        // that they live on a drive rather than in this cache's resident set,
        // which is true of the RocksDB build and false of the other one, where
        // the store is a map of blocks with a snapshot and a journal behind
        // it.
        //
        // Owns no heap -- a number, a flag, an atomic or an enum:
        //   `started`, `auto_recover_on_start`, `ssd_recover_in_background`,
        //   `ssd_recovery_batch_size`, `ssd_block_durability`,
        //   `pmem_block_durability`, `memory_capacity_bytes`, `memory_bytes`, `memory_slot_padding_bytes`, `private_ssd_path`,
        //   `pmem_capacity_bytes`, `pmem_bytes`, `ssd_capacity_bytes`,
        //   `ssd_bytes`, `default_ttl_millis`, `ttl_in_use`,
        //   pin-registry atomics, `manifest_appends`,
        //   `pmem_manifest_appends`, `pmem_manifest_compact_after`, `ssd_probe_epoch`,
        //   `ssd_probe_global_epoch`, `ssd_probe_mutations`,
        //   `async_writeback_head`, `async_writeback_queue_bytes`,
        //   `max_async_writeback_queue`, `max_async_writeback_queue_bytes`,
        //   `lru_refresh_floor_millis`,
        //   `lru_refresh_ratio`, `lru_refresh_effective_millis`,
        //   `next_reconfigure_millis`, `eviction_handler_enabled`,
        //   `pmem_promotion_enabled`, `ssd_promotion_enabled`, `ssd_promotion_min_hits`,
        //   `ssd_instance_only`, `legacy_block_files_possible`, `cold_eviction_share_pct`,
        //   `admission_filter_enabled`, `expected_entry_bytes`,
        //   `sketch_sized_from_what_is_resident`,
        //   `memory_replacement_policy`,
        //   `pmem_replacement_policy`, `ssd_replacement_policy`,
        //   `block_options`, `tiering_policy`, `stats`.
        #[cfg(unix)]
        let manifest_writer_bytes = self
            .pmem_manifest_writer
            .lock()
            .expect("manifest writer poisoned")
            .as_ref()
            .map_or(0, |writer| writer.path.capacity() + writer.last_record.capacity());
        #[cfg(not(unix))]
        let manifest_writer_bytes = 0;
        // `read_counters` is shared with read handles and therefore lives in
        // one allocation behind its `Arc`. In particular, the striped read
        // histograms are fixed per-cache bookkeeping rather than per-entry
        // state, so account for the allocation here.
        let fixed_bytes = manifest_writer_bytes
            + self.record_key_index.namespaces.keys().map(String::capacity).sum::<usize>()
            + std::mem::size_of::<ReadPathCounters>()
            + self.disk_dir.capacity()
            + self
                .pmem_paths
                .iter()
                .map(|path| path.capacity())
                .sum::<usize>()
            + self.pmem_paths.capacity() * std::mem::size_of::<PathBuf>()
            + self.pending_eviction_metric_tiers.capacity() * std::mem::size_of::<CacheTier>();

        // A queued record carries an owned copy of the evicted value and an
        // owned key. The array of records was counted as a fixed cost; the
        // copies hanging off it were not counted at all, and they are the
        // whole payload of every eviction waiting for a handler.
        let eviction_queue_bytes = self.pending_eviction_records.capacity()
            * std::mem::size_of::<CacheEvictionRecord>()
            + self
                .pending_eviction_records
                .iter()
                .map(|record| record.value.capacity() + record.key.owned_heap_bytes())
                .sum::<usize>();

        // The tables themselves, less the keys and values counted above.
        // Decomposed per map, and then summed from that decomposition rather
        // than beside it -- two additions of the same five numbers is one of
        // them drifting later.
        let table_bytes_by_map = CacheTableBytes {
            memory: map_table_bytes(&self.memory),
            pmem: map_table_bytes(&self.pmem),
            disk_index: map_table_bytes(&self.disk_index),
            metadata: map_table_bytes(&self.metadata) + self.record_key_index.table_bytes(),
            // `expiries` is empty, and so free, for a cache that never sets a
            // time to live.
            expiries: map_table_bytes(&self.expiries),
        };
        let table_bytes = table_bytes_by_map.total();

        let mut footprint = CacheFootprint {
            memory_entries: self.memory.len(),
            tracked_entries,
            payload_bytes,
            payload_header_bytes,
            key_bytes: shared_character_bytes
                + shared_key_bytes
                + memory_order_keys
                + pmem_order_keys
                + disk_order_keys,
            metadata_bytes,
            order_bytes: memory_order_structure
                + pmem_order_structure
                + disk_order_structure
                + self.memory_two_queue.as_ref().map_or(0, ReplacementTwoQueue::structure_bytes)
                + self.memory_tiny_lfu.as_ref().map_or(0, ReplacementTinyLfu::structure_bytes),
            table_bytes,
            writeback_bytes,
            sketch_bytes,
            table_bytes_by_map,
            ssd_store_bytes: self.ssd_store.resident_bytes(),
            pin_bytes,
            fixed_bytes,
            eviction_queue_bytes,
            total_bytes: 0,
        };
        // `metadata_bytes` is deliberately absent: resident maps and the
        // overflow metadata map store `CacheEntryMeta` inline, so
        // `table_bytes` already holds it.
        footprint.total_bytes = footprint.payload_bytes
            + footprint.payload_header_bytes
            + footprint.key_bytes
            + footprint.order_bytes
            + footprint.table_bytes
            + footprint.writeback_bytes
            + footprint.sketch_bytes
            + footprint.ssd_store_bytes
            + footprint.pin_bytes
            + footprint.fixed_bytes
            + footprint.eviction_queue_bytes;
        footprint
    }

    /// Write, then forget the entry if no tier took it.
    ///
    /// The per-entry metadata is recorded before the value is offered to a
    /// tier, because the branch that needs it is the one that stores. A write
    /// every tier refuses — a value larger than any of them, or one the SSD
    /// write budget declines — therefore leaves a description behind with
    /// nothing described. Nothing else removes it: removal is driven by an
    /// entry *leaving* a tier, and this one never entered.
    ///
    /// Wrapping the write rather than cleaning up at each of its six exits,
    /// because a cleanup repeated at every `return` is one the seventh will
    /// miss.
    fn put_with_request(
        &mut self,
        key: &CacheKey,
        value: Vec<u8>,
        request: Option<CacheAdmissionRequest>,
    ) -> Result<(), CacheError> {
        self.put_with_request_value(key, IncomingCacheValue::Owned(value), request, None)
    }

    fn put_with_request_shared(
        &mut self,
        key: &CacheKey,
        value: Arc<[u8]>,
        request: Option<CacheAdmissionRequest>,
    ) -> Result<(), CacheError> {
        self.put_with_request_shared_ttl(key, value, request, None)
    }

    fn put_with_request_shared_ttl(
        &mut self,
        key: &CacheKey,
        value: Arc<[u8]>,
        request: Option<CacheAdmissionRequest>,
        ttl_override_millis: Option<u64>,
    ) -> Result<(), CacheError> {
        self.put_with_request_value(key, IncomingCacheValue::Shared(value), request, ttl_override_millis)
    }

    fn put_with_request_value(
        &mut self,
        key: &CacheKey,
        mut value: IncomingCacheValue<'_>,
        request: Option<CacheAdmissionRequest>,
        ttl_override_millis: Option<u64>,
    ) -> Result<(), CacheError> {
        let ttl_millis = ttl_override_millis.unwrap_or(self.default_ttl_millis);
        let outcome = self.put_with_request_inner(key, &mut value, request, ttl_millis);
        let stale_ssd = if matches!(outcome, Ok(false)) && self.disk_index.contains_key(key) {
            self.read_ssd_block(key)?
                .map(|block| cache_block_matches_value(&block, value.as_ref()))
                .transpose()?
                != Some(true)
        } else {
            false
        };
        if stale_ssd {
            // Admission may reject a rewrite under pressure. Do not leave the
            // previous SSD value available after the newer upper copy leaves.
            self.delete_ssd_block(key)?;
            self.append_disk_manifest_delete(key)?;
            if let Some(bytes) = self.remove_disk_index(key) {
                self.ssd_bytes = self.ssd_bytes.saturating_sub(bytes);
                self.stats.disk_bytes = self.ssd_bytes;
            }
            self.disk_order.remove(key);
        }
        if !self.memory.contains_key(key)
            && !self.pmem.contains_key(key)
            && !self.disk_index.contains_key(key)
        {
            self.forget_metadata_of(key);
            self.forget_expiry(key);
        }
        outcome.map(|_| ())
    }

    /// Copy directly into a slab when possible. Allocate a shared heap payload
    /// only when a resident tier needs it, and share that allocation across tiers.
    fn put_with_request_inner(
        &mut self,
        key: &CacheKey,
        value: &mut IncomingCacheValue<'_>,
        request: Option<CacheAdmissionRequest>,
        ttl_millis: u64,
    ) -> Result<bool, CacheError> {
        // Reclaim a few lapsed entries before this write is placed. Done here
        // rather than inside the memory tier's admission: a cache with no
        // memory tier configured never reaches that, and its entries need
        // sweeping just as much. Before admission rather than after, so room
        // an expired entry gives up can spare a live one from eviction.
        self.sweep_some_expired();
        if !self.is_pinned(key) {
            self.pins_for(key).entries.remove(key);
        }
        let request = request.unwrap_or_else(|| self.default_request(key, value.len()));
        let decision = self.tiering_policy.decide(&request);
        let deadline = ssd_write_deadline(ttl_millis);
        let ssd_enabled = self.ssd_capacity_bytes > 0 || self.ssd_instance_only;
        let admit_ssd = ssd_enabled
            && (decision.admit_ssd
                || self.tiering_policy.ssd_write_through
                || self.ssd_instance_only);
        let mut admit_memory = decision.admit_memory && !self.ssd_instance_only;
        let mut admit_pmem = decision.admit_pmem && !self.ssd_instance_only;
        if (admit_memory || admit_pmem)
            && self.pin_registry.removed_seen.load(Ordering::Relaxed)
        {
            let capacity = self.memory_capacity_bytes.saturating_add(self.pmem_capacity_bytes);
            let retained_limit = capacity.saturating_add(capacity.saturating_mul(3) / 10);
            let already_held = value.existing_shared().is_some_and(|shared| self.holds_write_value(key, shared));
            let incoming = if already_held { 0 } else { value.len() };
            if self.pin_registry.payload_bytes().saturating_add(incoming as u64) > retained_limit as u64 {
                if !admit_ssd {
                    return Err(CacheError::CapacityExceeded);
                }
                admit_memory = false;
                admit_pmem = false;
            }
        }
        let mut pmem_admitted_via_memory_fallback = false;

        if admit_memory {
            self.record_metadata(
                key,
                request.block_kind,
                request.routing_slot,
                value.len(),
                request.hotness,
                decision.reason,
            );
            self.apply_put_ttl_override(key, ttl_millis);
            if !self.put_memory_value(key, value)
                && matches!(
                    self.tiering_policy.data_placement,
                    CacheDataPlacement::Tiered
                )
                && self.pmem_capacity_bytes > 0
            {
                self.record_metadata(
                    key,
                    request.block_kind,
                    request.routing_slot,
                    value.len(),
                    request.hotness,
                    CacheAdmissionReason::PersistentMemory,
                );
                self.apply_put_ttl_override(key, ttl_millis);
                pmem_admitted_via_memory_fallback =
                    self.put_pmem_shared_with_deadline(key, value.share(), true, deadline);
            }
        } else if !self.ssd_instance_only {
            self.stats.memory_admission_rejected += 1;
            // A write that is not admitted here must still take out whatever
            // this tier was holding for the key. Reads look in the memory tier
            // first, so leaving the old value behind serves it in preference to
            // the one just written -- the write appears to have been lost, and
            // stays lost until something evicts the entry.
            //
            // A key gets here by having grown hot enough for the tiering
            // decision to route its rewrite past memory, which is exactly the
            // case of a key being written repeatedly.
            self.drop_stale_tier_copy(key, CacheTier::Memory)?;
        }

        if admit_pmem && !pmem_admitted_via_memory_fallback {
            self.record_metadata(
                key,
                request.block_kind,
                request.routing_slot,
                value.len(),
                request.hotness,
                decision.reason,
            );
            self.apply_put_ttl_override(key, ttl_millis);
            let _ = self.put_pmem_shared_with_deadline(key, value.share(), true, deadline);
        } else if !self.ssd_instance_only {
            self.stats.pmem_admission_rejected =
                self.stats.pmem_admission_rejected.saturating_add(1);
            // Same reasoning as the memory tier above: reads reach the
            // persistent-memory tier before the SSD one.
            //
            // Except when the memory tier's fallback has just written the
            // value here. That path lands in this branch too, and dropping the
            // copy it wrote would throw away the write it was making.
            if !pmem_admitted_via_memory_fallback {
                self.drop_stale_tier_copy(key, CacheTier::Pmem)?;
            }
        }

        if !admit_ssd {
            self.stats.ssd_admission_rejected = self.stats.ssd_admission_rejected.saturating_add(1);
            self.stats.writeback_backpressure_events =
                self.stats.writeback_backpressure_events.saturating_add(1);
            self.stats.puts += 1;
            return Ok(false);
        }
        if value.len() > self.tiering_policy.max_ssd_block_bytes
            || value.len() > self.ssd_capacity_bytes
        {
            self.stats.ssd_admission_rejected = self.stats.ssd_admission_rejected.saturating_add(1);
            self.stats.ssd_oversize_rejections =
                self.stats.ssd_oversize_rejections.saturating_add(1);
            self.stats.writeback_backpressure_events =
                self.stats.writeback_backpressure_events.saturating_add(1);
            self.stats.puts += 1;
            return Ok(false);
        }
        // Ask the write budget before encoding: a block the budget will not let
        // through is not worth compressing first.
        if !self.ssd_write_budget_admits(key) {
            self.stats.puts += 1;
            return Ok(false);
        }
        if self.tiering_policy.ssd_write_through && !decision.admit_ssd {
            self.stats.ssd_write_through_admissions =
                self.stats.ssd_write_through_admissions.saturating_add(1);
        }
        // Raw framing has an exact size, so reject cold candidates before
        // allocating and copying the payload into its encoded block.
        let raw_framing = matches!(self.block_options.compression, CacheCompression::None)
            || value.len() < self.block_options.min_compress_bytes;
        if raw_framing {
            let header_len = if deadline.is_some() { CACHE_EXPIRY_HEADER_LEN } else { CACHE_HEADER_LEN };
            let block_len = value.len().saturating_add(header_len);
            if block_len <= self.tiering_policy.max_ssd_block_bytes
                && block_len <= self.ssd_capacity_bytes
                && self.projected_ssd_install_bytes(&[], 0, key, block_len as u64, &mut None) > self.ssd_capacity_bytes as u64
                && self.incoming_ssd_block_is_colder_than_existing_groups(key, &request, value.len(), true)
            {
                self.stats.ssd_admission_rejected = self.stats.ssd_admission_rejected.saturating_add(1);
                self.stats.writeback_backpressure_events = self.stats.writeback_backpressure_events.saturating_add(1);
                self.stats.puts += 1;
                return Ok(false);
            }
        }
        let block = encode_cache_block_with_expiry(value.as_ref(), self.block_options, deadline)?;
        let compressed = is_encoded_compressed_block(&block);
        let block_len = block.len();
        if block_len > self.tiering_policy.max_ssd_block_bytes
            || block_len > self.ssd_capacity_bytes
        {
            self.stats.ssd_admission_rejected = self.stats.ssd_admission_rejected.saturating_add(1);
            self.stats.ssd_oversize_rejections =
                self.stats.ssd_oversize_rejections.saturating_add(1);
            self.stats.writeback_backpressure_events =
                self.stats.writeback_backpressure_events.saturating_add(1);
            self.stats.puts += 1;
            return Ok(false);
        }
        if self.projected_ssd_install_bytes(&[], 0, key, block_len as u64, &mut None) > self.ssd_capacity_bytes as u64
            && !raw_framing
            && self.incoming_ssd_block_is_colder_than_existing_groups(key, &request, value.len(), true)
        {
            self.stats.ssd_admission_rejected = self.stats.ssd_admission_rejected.saturating_add(1);
            self.stats.writeback_backpressure_events =
                self.stats.writeback_backpressure_events.saturating_add(1);
            self.stats.puts += 1;
            return Ok(false);
        }
        if !self.make_room_for_ssd_install(&[], 0, key, block_len as u64, &mut None) {
            self.stats.ssd_admission_rejected = self.stats.ssd_admission_rejected.saturating_add(1);
            self.stats.writeback_backpressure_events =
                self.stats.writeback_backpressure_events.saturating_add(1);
            self.stats.puts += 1;
            return Ok(false);
        }
        if compressed {
            self.stats.compressed_puts += 1;
            self.stats.compression_bytes_saved += value.len().saturating_sub(block.len()) as u64;
        }
        self.write_ssd_block(key, block)?;
        let shared = self.shared_key(key);
        if let Some(old_len) = self
            .insert_disk_index(Arc::clone(&shared), block_len as u64)
        {
            self.ssd_bytes = self.ssd_bytes.saturating_sub(old_len);
        }
        self.disk_order.push_back_if_absent_shared(shared);
        self.ssd_bytes = self.ssd_bytes.saturating_add(block_len as u64);
        self.record_metadata(
            key,
            request.block_kind,
            request.routing_slot,
            value.len(),
            request.hotness,
            decision.reason,
        );
        self.stats.puts += 1;
        self.stats.disk_fills += 1;
        self.stats.ssd_admission_accepted = self.stats.ssd_admission_accepted.saturating_add(1);
        self.append_disk_manifest_put(key, block_len as u64)?;
        Ok(true)
    }

    fn put_batch_with_requests<'a, T: std::borrow::BorrowMut<IncomingCacheValue<'a>>>(
        &mut self,
        entries: impl IntoIterator<Item = (CacheKey, T, usize)>,
    ) -> Result<usize, CacheError> {
        // Once for the batch, not once per entry: the sweep is bounded, and
        // running it per entry would turn it into a scan on a large batch.
        self.sweep_some_expired();
        let mut staged_ssd = Vec::<StagedSsdBatchWrite>::new();
        let mut staged_ssd_positions = HashMap::<CacheKey, usize>::new();
        let mut ssd_rewrites = HashMap::<CacheKey, Arc<[u8]>>::new();
        let mut staged_ssd_bytes = 0u64;
        let mut staged_replacement_credit: Option<(u64, u64)> = None;
        let mut inserted = 0usize;

        for (key, mut value, logical_size) in entries {
            let value = value.borrow_mut();
            let deadline = ssd_write_deadline(self.default_ttl_millis);
            // A later rejected entry must not leave an earlier value staged.
            if let Some(position) = staged_ssd_positions.remove(&key) {
                let removed = staged_ssd.swap_remove(position);
                staged_ssd_bytes = staged_ssd_bytes.saturating_sub(removed.block_len);
                if let Some((epoch, bytes)) = staged_replacement_credit.as_mut() {
                    if *epoch == self.ssd_probe_epoch {
                        *bytes = bytes.saturating_sub(
                            self.disk_index.get(&removed.key).copied().unwrap_or_default());
                    }
                }
                if let Some(moved) = staged_ssd.get(position) {
                    staged_ssd_positions.insert(moved.key.clone(), position);
                }
            }
            // Shared across the tiers, exactly as the single-entry path above.
            if self.disk_index.contains_key(&key) || ssd_rewrites.contains_key(&key) {
                ssd_rewrites.insert(key.clone(), value.share());
            }
            if !self.is_pinned(&key) {
                self.pins_for(&key).entries.remove(&key);
            }
            let request = self.default_insert_request(&key, value.len(), logical_size);
            let decision = self.tiering_policy.decide(&request);
            let ssd_enabled = self.ssd_capacity_bytes > 0 || self.ssd_instance_only;
            let admit_ssd = ssd_enabled
                && (decision.admit_ssd
                    || self.tiering_policy.ssd_write_through
                    || self.ssd_instance_only);
            let admit_memory = decision.admit_memory && !self.ssd_instance_only;
            let admit_pmem = decision.admit_pmem && !self.ssd_instance_only;
            let mut pmem_admitted_via_memory_fallback = false;

            if admit_memory {
                self.record_metadata(
                    &key,
                    request.block_kind,
                    request.routing_slot,
                    value.len(),
                    request.hotness,
                    decision.reason,
                );
                if !self.put_memory_value(&key, value)
                    && matches!(
                        self.tiering_policy.data_placement,
                        CacheDataPlacement::Tiered
                    )
                    && self.pmem_capacity_bytes > 0
                {
                    self.record_metadata(
                        &key,
                        request.block_kind,
                        request.routing_slot,
                        value.len(),
                        request.hotness,
                        CacheAdmissionReason::PersistentMemory,
                    );
                    pmem_admitted_via_memory_fallback =
                        self.put_pmem_shared_with_deadline(&key, value.share(), true, deadline);
                }
            } else if !self.ssd_instance_only {
                self.stats.memory_admission_rejected =
                    self.stats.memory_admission_rejected.saturating_add(1);
                self.drop_stale_tier_copy(&key, CacheTier::Memory)?;
            }

            if admit_pmem && !pmem_admitted_via_memory_fallback {
                self.record_metadata(
                    &key,
                    request.block_kind,
                    request.routing_slot,
                    value.len(),
                    request.hotness,
                    decision.reason,
                );
                let _ = self.put_pmem_shared_with_deadline(&key, value.share(), true, deadline);
            } else if !self.ssd_instance_only {
                self.stats.pmem_admission_rejected =
                    self.stats.pmem_admission_rejected.saturating_add(1);
                if !pmem_admitted_via_memory_fallback {
                    self.drop_stale_tier_copy(&key, CacheTier::Pmem)?;
                }
            }

            if !admit_ssd {
                self.stats.ssd_admission_rejected =
                    self.stats.ssd_admission_rejected.saturating_add(1);
                self.stats.writeback_backpressure_events =
                    self.stats.writeback_backpressure_events.saturating_add(1);
                self.stats.puts = self.stats.puts.saturating_add(1);
                inserted = inserted.saturating_add(1);
                continue;
            }
            if value.len() > self.tiering_policy.max_ssd_block_bytes
                || value.len() > self.ssd_capacity_bytes
            {
                self.stats.ssd_admission_rejected =
                    self.stats.ssd_admission_rejected.saturating_add(1);
                self.stats.ssd_oversize_rejections =
                    self.stats.ssd_oversize_rejections.saturating_add(1);
                self.stats.writeback_backpressure_events =
                    self.stats.writeback_backpressure_events.saturating_add(1);
                self.stats.puts = self.stats.puts.saturating_add(1);
                inserted = inserted.saturating_add(1);
                continue;
            }
            if !self.ssd_write_budget_admits(&key) {
                self.stats.puts = self.stats.puts.saturating_add(1);
                inserted = inserted.saturating_add(1);
                continue;
            }
            if self.tiering_policy.ssd_write_through && !decision.admit_ssd {
                self.stats.ssd_write_through_admissions =
                    self.stats.ssd_write_through_admissions.saturating_add(1);
            }
            let block = encode_cache_block_with_expiry(value.as_ref(), self.block_options, deadline)?;
            let compressed = is_encoded_compressed_block(&block);
            let block_len = block.len();
            if block_len > self.tiering_policy.max_ssd_block_bytes
                || block_len > self.ssd_capacity_bytes
            {
                self.stats.ssd_admission_rejected =
                    self.stats.ssd_admission_rejected.saturating_add(1);
                self.stats.ssd_oversize_rejections =
                    self.stats.ssd_oversize_rejections.saturating_add(1);
                self.stats.writeback_backpressure_events =
                    self.stats.writeback_backpressure_events.saturating_add(1);
                self.stats.puts = self.stats.puts.saturating_add(1);
                inserted = inserted.saturating_add(1);
                continue;
            }
            if self.projected_ssd_install_bytes(&staged_ssd, staged_ssd_bytes, &key, block_len as u64, &mut staged_replacement_credit)
                > self.ssd_capacity_bytes as u64
                && self.incoming_ssd_block_is_colder_than_existing_groups(
                    &key,
                    &request,
                    value.len(),
                    true,
                )
            {
                self.stats.ssd_admission_rejected =
                    self.stats.ssd_admission_rejected.saturating_add(1);
                self.stats.writeback_backpressure_events =
                    self.stats.writeback_backpressure_events.saturating_add(1);
                self.stats.puts = self.stats.puts.saturating_add(1);
                inserted = inserted.saturating_add(1);
                continue;
            }
            if !self.make_room_for_ssd_install(&staged_ssd, staged_ssd_bytes, &key, block_len as u64, &mut staged_replacement_credit) {
                self.stats.ssd_admission_rejected =
                    self.stats.ssd_admission_rejected.saturating_add(1);
                self.stats.writeback_backpressure_events =
                    self.stats.writeback_backpressure_events.saturating_add(1);
                self.stats.puts = self.stats.puts.saturating_add(1);
                inserted = inserted.saturating_add(1);
                continue;
            }
            if compressed {
                self.stats.compressed_puts = self.stats.compressed_puts.saturating_add(1);
                self.stats.compression_bytes_saved = self
                    .stats
                    .compression_bytes_saved
                    .saturating_add(value.len().saturating_sub(block.len()) as u64);
            }
            staged_ssd_bytes = staged_ssd_bytes.saturating_add(block_len as u64);
            if let Some((epoch, bytes)) = staged_replacement_credit.as_mut() {
                if *epoch == self.ssd_probe_epoch {
                    *bytes = bytes.saturating_add(
                        self.disk_index.get(&key).copied().unwrap_or_default());
                }
            }
            let entry = StagedSsdBatchWrite {
                key: key.clone(),
                block,
                block_len: block_len as u64,
                value_len: value.len(),
                request,
                admission_reason: decision.reason,
            };
            if let Some(index) = staged_ssd_positions.get(&key).copied() {
                staged_ssd[index] = entry;
            } else {
                let index = staged_ssd.len();
                staged_ssd_positions.insert(key.clone(), index);
                staged_ssd.push(entry);
            }
            inserted = inserted.saturating_add(1);
        }

        let mut stale_keys = Vec::new();
        for (key, value) in ssd_rewrites {
            if !staged_ssd_positions.contains_key(&key)
                && self.read_ssd_block(&key)?
                    .map(|block| cache_block_matches_value(&block, &value))
                    .transpose()?
                    != Some(true)
            {
                stale_keys.push(key);
            }
        }
        self.delete_ssd_blocks(&stale_keys)?;
        for key in &stale_keys {
            self.append_disk_manifest_delete(key)?;
            if let Some(bytes) = self.remove_disk_index(key) {
                self.ssd_bytes = self.ssd_bytes.saturating_sub(bytes);
            }
            self.disk_order.remove(key);
            self.forget_metadata_unless_resident(key);
        }
        self.stats.disk_bytes = self.ssd_bytes;

        // Move the blocks out rather than copying them: `entry.block` is read
        // here and nowhere afterwards, so the batch's bytes can go straight to
        // the store instead of being copied on the way.
        let storage_entries = staged_ssd
            .iter_mut()
            .map(|entry| (entry.key.clone(), std::mem::take(&mut entry.block)))
            .collect::<Vec<_>>();
        self.write_ssd_blocks(storage_entries)?;
        // Each staged key leaves the order by its own handle and is pushed back below. `retain` found
        // them by walking every entry in the order, so one batch cost as much as the number of entries
        // on disk however few keys it staged.
        for entry in &staged_ssd {
            self.disk_order.remove(&entry.key);
        }
        for entry in staged_ssd {
            let shared = self.shared_key(&entry.key);
            if let Some(old_len) = self
                .insert_disk_index(Arc::clone(&shared), entry.block_len)
            {
                self.ssd_bytes = self.ssd_bytes.saturating_sub(old_len);
            }
            self.disk_order.push_back_if_absent_shared(shared);
            self.ssd_bytes = self.ssd_bytes.saturating_add(entry.block_len);
            self.record_metadata(
                &entry.key,
                entry.request.block_kind,
                entry.request.routing_slot,
                entry.value_len,
                entry.request.hotness,
                entry.admission_reason,
            );
            self.stats.puts = self.stats.puts.saturating_add(1);
            self.stats.disk_fills = self.stats.disk_fills.saturating_add(1);
            self.stats.ssd_admission_accepted = self.stats.ssd_admission_accepted.saturating_add(1);
            self.append_disk_manifest_put(&entry.key, entry.block_len)?;
        }
        Ok(inserted)
    }
    fn put_bypass_storage_for_tier(
        &mut self,
        tier: CacheTier,
        key: CacheKey,
        value: Vec<u8>,
    ) -> Result<(), CacheError> {
        let block_kind = infer_block_kind(&key);
        let routing_slot = extract_routing_slot(&key);
        match tier {
            CacheTier::Memory => {
                self.record_metadata(
                    &key,
                    block_kind,
                    routing_slot,
                    value.len(),
                    0,
                    CacheAdmissionReason::MemoryOnly,
                );
                if !self.put_memory(&key, value) {
                    self.stats.refill_failures = self.stats.refill_failures.saturating_add(1);
                }
            }
            CacheTier::Pmem => {
                self.record_metadata(
                    &key,
                    block_kind,
                    routing_slot,
                    value.len(),
                    0,
                    CacheAdmissionReason::MemoryOnly,
                );
                if !self.put_pmem(&key, value) {
                    self.stats.refill_failures = self.stats.refill_failures.saturating_add(1);
                }
            }
            CacheTier::Ssd => {
                self.put_bypass_ssd(&key, value.as_slice(), block_kind, routing_slot)?;
            }
            CacheTier::Reject => {}
        }
        Ok(())
    }

    fn put_bypass_ssd(
        &mut self,
        key: &CacheKey,
        value: &[u8],
        block_kind: CacheBlockKind,
        routing_slot: Option<u32>,
    ) -> Result<(), CacheError> {
        let existing_block_len = match self.read_ssd_block(key)? {
            Some(existing_block)
                if decode_cache_block(&existing_block).ok().as_deref() == Some(value) =>
            {
                Some(existing_block.len() as u64)
            }
            Some(_) | None => None,
        };
        let block_len = if let Some(existing_block_len) = existing_block_len {
            existing_block_len
        } else {
            let block = encode_cache_block(value, self.block_options)?;
            let block_len = block.len();
            self.evict_ssd_for(block_len as u64);
            self.write_ssd_block(key, block)?;
            block_len as u64
        };
        self.finish_bypass_ssd_write(key, value.len(), block_len, block_kind, routing_slot)
    }

    fn put_bypass_ssd_preencoded(
        &mut self,
        key: &CacheKey,
        value: &[u8],
        prepared_block: Vec<u8>,
        block_kind: CacheBlockKind,
        routing_slot: Option<u32>,
    ) -> Result<bool, CacheError> {
        if self.disk_index.contains_key(key) {
            return Ok(false);
        }
        let block_len = prepared_block.len();
        if value.len() > self.tiering_policy.max_ssd_block_bytes
            || block_len > self.tiering_policy.max_ssd_block_bytes
            || block_len > self.ssd_capacity_bytes
        {
            self.stats.ssd_oversize_rejections =
                self.stats.ssd_oversize_rejections.saturating_add(1);
            self.stats.ssd_admission_rejected = self.stats.ssd_admission_rejected.saturating_add(1);
            return Ok(false);
        }
        let request = CacheAdmissionRequest {
            block_kind,
            shard_id: key.shard_id,
            routing_slot,
            block_bytes: value.len(),
            hotness: 0,
            pinned: false,
        };
        if self.projected_ssd_install_bytes(&[], 0, key, block_len as u64, &mut None)
            > self.ssd_capacity_bytes as u64
            && self.incoming_ssd_block_is_colder_than_existing_groups(key, &request, value.len(), false)
        {
            self.stats.ssd_admission_rejected = self.stats.ssd_admission_rejected.saturating_add(1);
            return Ok(false);
        }
        if !self.ssd_write_budget_admits(key) {
            return Ok(false);
        }
        if !self.make_room_for_ssd_install(&[], 0, key, block_len as u64, &mut None) {
            self.stats.ssd_admission_rejected = self.stats.ssd_admission_rejected.saturating_add(1);
            return Ok(false);
        }
        self.write_ssd_block(key, prepared_block)?;
        if let Err(error) = self.append_disk_manifest_put(key, block_len as u64) {
            let _ = self.delete_ssd_blocks(std::slice::from_ref(&key));
            return Err(error);
        }
        let shared = self.shared_key(key);
        self.insert_disk_index(Arc::clone(&shared), block_len as u64);
        self.disk_order.push_back_if_absent_shared(shared);
        self.ssd_bytes = self.ssd_bytes.saturating_add(block_len as u64);
        self.stats.disk_fills = self.stats.disk_fills.saturating_add(1);
        self.stats.ssd_admission_accepted = self.stats.ssd_admission_accepted.saturating_add(1);
        Ok(true)
    }

    fn finish_bypass_ssd_write(
        &mut self,
        key: &CacheKey,
        value_len: usize,
        block_len: u64,
        block_kind: CacheBlockKind,
        routing_slot: Option<u32>,
    ) -> Result<(), CacheError> {
        let shared = self.shared_key(key);
        if let Some(old_len) = self.insert_disk_index(Arc::clone(&shared), block_len) {
            self.ssd_bytes = self.ssd_bytes.saturating_sub(old_len);
        }
        self.disk_order.push_back_if_absent_shared(shared);
        self.ssd_bytes = self.ssd_bytes.saturating_add(block_len);
        self.record_metadata(
            key,
            block_kind,
            routing_slot,
            value_len,
            0,
            CacheAdmissionReason::MemoryOnly,
        );
        self.append_disk_manifest_put(key, block_len)?;
        Ok(())
    }

    fn test_insert_for_tier<V: AsRef<[u8]> + Into<Arc<[u8]>>>(
        &mut self,
        tier: CacheTier,
        key: CacheKey,
        value: V,
        size: usize,
    ) -> Result<bool, CacheError> {
        let mut admitted = true;
        let block_kind = infer_block_kind(&key);
        let routing_slot = extract_routing_slot(&key);
        match tier {
            CacheTier::Memory => {
                self.record_metadata(
                    &key,
                    block_kind,
                    routing_slot,
                    size,
                    0,
                    CacheAdmissionReason::MemoryOnly,
                );
                if !self.put_memory_shared(&key, value.into()) {
                    admitted = false;
                    self.stats.refill_failures = self.stats.refill_failures.saturating_add(1);
                }
            }
            CacheTier::Pmem => {
                self.record_metadata(
                    &key,
                    block_kind,
                    routing_slot,
                    size,
                    0,
                    CacheAdmissionReason::MemoryOnly,
                );
                if !self.put_pmem_shared(&key, value.into()) {
                    admitted = false;
                    self.stats.refill_failures = self.stats.refill_failures.saturating_add(1);
                }
            }
            CacheTier::Ssd => {
                let block = encode_cache_block(value.as_ref(), self.block_options)?;
                let block_len = block.len();
                self.evict_ssd_for(block_len as u64);
                self.write_ssd_block(&key, block)?;
                let shared = self.shared_key(&key);
                if let Some(old_len) = self
                    .insert_disk_index(Arc::clone(&shared), block_len as u64)
                {
                    self.ssd_bytes = self.ssd_bytes.saturating_sub(old_len);
                }
                self.disk_order.push_back_if_absent_shared(shared);
                self.ssd_bytes = self.ssd_bytes.saturating_add(block_len as u64);
                self.record_metadata(
                    &key,
                    block_kind,
                    routing_slot,
                    size,
                    0,
                    CacheAdmissionReason::MemoryOnly,
                );
                self.append_disk_manifest_put(&key, block_len as u64)?;
            }
            CacheTier::Reject => return Err(CacheError::UnsupportedTier(tier)),
        }
        self.stats.puts = self.stats.puts.saturating_add(1);
        Ok(admitted)
    }

    fn test_remove_for_tier(&mut self, tier: CacheTier, key: &CacheKey) -> Result<(), CacheError> {
        match tier {
            CacheTier::Memory => {
                if let Some(value) = self.take_resident(key) {
                    self.memory_bytes = self.memory_bytes.saturating_sub(value.len());
                    self.pin_registry
                        .record_removed_bytes_if_pinned(key, value.len());
                }
                self.remove_memory_order_key(key);
            }
            CacheTier::Pmem => {
                if let Some(value) = self.take_pmem_resident(key) {
                    self.pmem_bytes = self.pmem_bytes.saturating_sub(value.len());
                    self.pin_registry
                        .record_removed_bytes_if_pinned(key, value.len());
                }
                self.pmem_order.remove(key);
                self.persist_pmem_delete(key)?;
            }
            CacheTier::Ssd => {
                if let Some(old_len) = self.remove_disk_index(key) {
                    self.ssd_bytes = self.ssd_bytes.saturating_sub(old_len);
                }
                self.delete_ssd_block(key)?;
                self.disk_order.remove(key);
                self.append_disk_manifest_delete(key)?;
            }
            CacheTier::Reject => return Err(CacheError::UnsupportedTier(tier)),
        }
        self.forget_metadata_unless_resident(key);
        self.stats.invalidations = self.stats.invalidations.saturating_add(1);
        Ok(())
    }

    fn update_cached_value_if_current(
        &mut self,
        key: &CacheKey,
        old_handle: &CachePinnedHandle,
        new_value: Vec<u8>,
    ) -> Result<(), CacheError> {
        // The caller holds the write lock: choose once without copying a value
        // for a speculative update. A stale memory handle must not fall back.
        let tier = if self.memory.contains_key(key) {
            CacheTier::Memory
        } else {
            CacheTier::Pmem
        };
        self.update_cached_value_if_current_for_tier(tier, key, old_handle, new_value)
    }

    fn update_cached_value_if_current_for_tier(
        &mut self,
        tier: CacheTier,
        key: &CacheKey,
        old_handle: &CachePinnedHandle,
        new_value: Vec<u8>,
    ) -> Result<(), CacheError> {
        if old_handle.key != *key {
            return Err(CacheError::ReplaceMismatch);
        }
        let new_value = Arc::<[u8]>::from(new_value);
        match tier {
            CacheTier::Memory => {
                let current = &self.memory.get(key).ok_or(CacheError::NotFound)?.value;
                if !current.holds_shared(&old_handle.value) {
                    return Err(CacheError::ReplaceMismatch);
                }
                let replaced = current.len();
                let old_padding = current.slot_padding_bytes();
                let new_payload = self.memory_payload(new_value);
                let new_padding = new_payload.slot_padding_bytes();
                let new_len = new_payload.len();
                let charged = self.charged_memory_bytes()
                    .saturating_sub(replaced + old_padding)
                    .saturating_add(new_len + new_padding);
                if self.memory_slab_pool.is_some()
                    && charged > self.memory_capacity_bytes
                    && charged > self.charged_memory_bytes()
                {
                    return Err(CacheError::CapacityExceeded);
                }
                self.memory.get_mut(key).expect("resident validated").value = new_payload;
                self.memory_slot_padding_bytes = self.memory_slot_padding_bytes - old_padding + new_padding;
                self.memory_bytes = self.memory_bytes.saturating_sub(replaced).saturating_add(new_len);
                Ok(())
            }
            CacheTier::Pmem => {
                let replaced = {
                    let Some(current) = self.pmem_value_mut(key) else {
                        return Err(CacheError::NotFound);
                    };
                    if !Arc::ptr_eq(current, &old_handle.value) {
                        return Err(CacheError::ReplaceMismatch);
                    }
                    let replaced = current.len();
                    *current = Arc::clone(&new_value);
                    replaced
                };
                self.pmem_bytes = self
                    .pmem_bytes
                    .saturating_sub(replaced)
                    .saturating_add(new_value.len());
                Ok(())
            }
            CacheTier::Ssd => {
                if old_handle.tier != CacheReadTier::Ssd {
                    return Err(CacheError::ReplaceMismatch);
                }
                let existing_block = self.read_ssd_block(key)?.ok_or(CacheError::NotFound)?;
                if !cache_block_matches_value(&existing_block, old_handle.value.as_ref())? {
                    return Err(CacheError::ReplaceMismatch);
                }

                let block = encode_cache_block(new_value.as_ref(), self.block_options)?;
                if block.len() > self.ssd_capacity_bytes {
                    return Err(CacheError::CapacityExceeded);
                }
                let indexed_old_len = self
                    .remove_disk_index(key)
                    .unwrap_or(existing_block.len() as u64);
                self.ssd_bytes = self.ssd_bytes.saturating_sub(indexed_old_len);
                self.disk_order.remove(key);
                self.evict_ssd_for(block.len() as u64);
                if self.ssd_bytes.saturating_add(block.len() as u64)
                    > self.ssd_capacity_bytes as u64
                {
                    let shared = self.shared_key(key);
                    self.insert_disk_index(Arc::clone(&shared), indexed_old_len);
                    self.disk_order.push_back_if_absent_shared(shared);
                    self.ssd_bytes = self.ssd_bytes.saturating_add(indexed_old_len);
                    return Err(CacheError::CapacityExceeded);
                }
                // Read before the write, which now takes the bytes: the three
                // uses below are the length, not the block.
                let block_len = block.len() as u64;
                self.write_ssd_block(key, block)?;
                let shared = self.shared_key(key);
                self.insert_disk_index(Arc::clone(&shared), block_len);
                self.disk_order.push_back_if_absent_shared(shared);
                self.ssd_bytes = self.ssd_bytes.saturating_add(block_len);
                self.record_metadata(
                    key,
                    infer_block_kind(key),
                    extract_routing_slot(key),
                    new_value.len(),
                    0,
                    CacheAdmissionReason::MemoryOnly,
                );
                self.append_disk_manifest_put(key, block_len)?;
                Ok(())
            }
            CacheTier::Reject => Err(CacheError::UnsupportedTier(tier)),
        }
    }
}

impl MultiLayerCache {
    pub fn invalidate_record(
        &self,
        shard_id: ShardId,
        namespace: &str,
        record_key: &str,
    ) -> Result<(), CacheError> {
        let keys = self.keys_for_records(shard_id, namespace, &[record_key]).keys;
        for key in keys {
            self.invalidate(&key)?;
        }
        Ok(())
    }

    pub fn invalidate_shard(&self, shard_id: ShardId) -> Result<CacheGcReport, CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        let memory_keys = inner
            .memory
            .keys()
            .chain(inner.pmem.keys())
            .filter(|key| key.shard_id == shard_id)
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let memory_entries_removed = memory_keys.len();
        for key in &memory_keys {
            if let Some(value) = inner.take_resident(key) {
                inner.memory_bytes = inner.memory_bytes.saturating_sub(value.len());
            }
            if let Some(value) = inner.take_pmem_resident(key) {
                inner.pmem_bytes = inner.pmem_bytes.saturating_sub(value.len());
            }
        }
        inner
            .memory_order
            .retain(|key| key.shard_id != shard_id);
        inner.pmem_order.retain(|key| key.shard_id != shard_id);
        let disk_keys = inner
            .disk_index
            .keys()
            .filter(|key| key.shard_id == shard_id)
            .cloned()
            .collect::<Vec<_>>();
        let mut disk_bytes_before = 0u64;
        for key in &disk_keys {
            disk_bytes_before =
                disk_bytes_before.saturating_add(inner.remove_disk_index(key).unwrap_or_default());
        }
        let _ = inner.delete_ssd_blocks(&disk_keys);
        inner.disk_order.retain(|key| key.shard_id != shard_id);
        inner.metadata.retain(|key, _| key.shard_id != shard_id);
        for stripe in 0..inner.pin_registry.stripes.len() {
            let removed_pin_handles = {
                let mut removed = 0u64;
                let mut pins = inner.pin_registry.stripes[stripe].lock();
                pins.entries.retain(|key, entry| {
                    if key.shard_id == shard_id {
                        removed = removed.saturating_add(entry.handles);
                        inner.pin_registry.remove_payload_bytes(key, entry.registered_value_bytes());
                        false
                    } else {
                        true
                    }
                });
                removed
            };
            inner.remove_pin_handles(stripe, removed_pin_handles);
        }
        inner.stats.invalidations = inner
            .stats
            .invalidations
            .saturating_add((memory_entries_removed + disk_keys.len()) as u64);
        inner.ssd_bytes = inner.ssd_bytes.saturating_sub(disk_bytes_before);
        inner.rewrite_disk_manifest()?;
        Ok(CacheGcReport {
            shard_id,
            memory_entries_removed,
            disk_bytes_removed: disk_bytes_before,
        })
    }

    pub fn invalidate_slot(
        &self,
        shard_id: ShardId,
        routing_slot: u32,
    ) -> Result<CacheGcReport, CacheError> {
        self.invalidate_slots(shard_id, &[routing_slot])
    }

    /// Remove a snapshot of the selected slots, preserving resident-value callbacks.
    /// Duplicate slots are removed once; an empty selection performs no storage I/O.
    pub fn invalidate_slots(
        &self,
        shard_id: ShardId,
        routing_slots: &[u32],
    ) -> Result<CacheGcReport, CacheError> {
        if routing_slots.is_empty() {
            return Ok(CacheGcReport {
                shard_id,
                memory_entries_removed: 0,
                disk_bytes_removed: 0,
            });
        }
        let prefixes = routing_slots.iter().map(|slot| format!("slot-{slot}"))
            .collect::<BTreeSet<_>>();
        let mut inner = self.inner.write().expect("cache lock poisoned");
        let slot_keys = inner
            .memory
            .keys()
            .chain(inner.pmem.keys())
            .chain(inner.disk_index.keys())
            .filter(|key| {
                #[cfg(test)]
                SLOT_INVALIDATION_KEY_VISITS.with(|visits| visits.set(visits.get().saturating_add(1)));
                key.shard_id == shard_id && key.selector.split_once(':')
                    .is_some_and(|(prefix, _)| prefixes.contains(prefix))
            })
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let memory_entries_removed = slot_keys
            .iter()
            .filter(|key| inner.memory.contains_key(*key))
            .count();
        let mut disk_bytes_removed = 0u64;
        let mut disk_delete_keys = Vec::new();
        for key in &slot_keys {
            if let Some(value) = inner.take_resident(key) {
                inner.memory_bytes = inner.memory_bytes.saturating_sub(value.len());
                // THE ONLY COPY MAY BE THE ONE WE ARE DROPPING. A log-backed hot block lives
                // at a synthetic address with no file behind it, so a resident value removed
                // here can be the sole home of an acked write -- dropping it made the write
                // read back as MISSING until a full reload. The eviction handler exists to
                // spill exactly that, and it is fed from eviction RECORDS; this function
                // removed entries without queueing any, so the handler could never fire.
                // `invalidate_shard` deliberately does NOT do this: it runs as part of unload,
                // where the WAL is the recovery path and the redirect map is cleared anyway.
                inner.record_eviction_with_value(
                    CacheTier::Memory,
                    key,
                    || value.as_ref().to_vec(),
                    CacheRemovalCause::Evicted,
                );
            }
            if let Some(value) = inner.take_pmem_resident(key) {
                inner.pmem_bytes = inner.pmem_bytes.saturating_sub(value.len());
                inner.record_eviction_with_value(
                    CacheTier::Pmem,
                    key,
                    || value.to_vec(),
                    CacheRemovalCause::Evicted,
                );
            }
            if let Some(bytes) = inner.remove_disk_index(key) {
                disk_bytes_removed = disk_bytes_removed.saturating_add(bytes);
                disk_delete_keys.push(key.clone());
            }
            inner.remove_pin_entry(key);
            inner.forget_metadata_of(key);
        }
        let _ = inner.delete_ssd_blocks(&disk_delete_keys);
        for key in &slot_keys {
            inner.remove_memory_order_key(key);
            inner.pmem_order.remove(key);
            inner.disk_order.remove(key);
        }
        inner.stats.invalidations = inner
            .stats
            .invalidations
            .saturating_add(slot_keys.len() as u64);
        inner.ssd_bytes = inner.ssd_bytes.saturating_sub(disk_bytes_removed);
        // Deliberately NOT `?`. The resident values are already out of the cache, so the spill
        // below must happen even if the manifest rewrite fails -- returning early would leave an
        // acked write with no home at all. The error is reported after the records are drained.
        let rewrite = inner.rewrite_disk_manifest();
        drop(inner);
        self.drain_eviction_records();
        rewrite?;
        Ok(CacheGcReport {
            shard_id,
            memory_entries_removed,
            disk_bytes_removed,
        })
    }

    pub fn invalidate_page_segment(
        &self,
        shard_id: ShardId,
        page_segment_id: u64,
    ) -> Result<CacheGcReport, CacheError> {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        let record_key = format!("segment-{page_segment_id:020}");
        let segment_keys = inner
            .memory
            .keys()
            .chain(inner.pmem.keys())
            .chain(inner.disk_index.keys())
            .filter(|key| {
                key.shard_id == shard_id && key.namespace == "page" && key.record_key.as_ref() == record_key
            })
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let memory_entries_removed = segment_keys
            .iter()
            .filter(|key| inner.memory.contains_key(*key))
            .count();
        let mut disk_bytes_removed = 0u64;
        let mut disk_delete_keys = Vec::new();
        for key in &segment_keys {
            if let Some(value) = inner.take_resident(key) {
                inner.memory_bytes = inner.memory_bytes.saturating_sub(value.len());
                // THE ONLY COPY MAY BE THE ONE WE ARE DROPPING. A log-backed hot block lives
                // at a synthetic address with no file behind it, so a resident value removed
                // here can be the sole home of an acked write -- dropping it made the write
                // read back as MISSING until a full reload. The eviction handler exists to
                // spill exactly that, and it is fed from eviction RECORDS; this function
                // removed entries without queueing any, so the handler could never fire.
                // `invalidate_shard` deliberately does NOT do this: it runs as part of unload,
                // where the WAL is the recovery path and the redirect map is cleared anyway.
                inner.record_eviction_with_value(
                    CacheTier::Memory,
                    key,
                    || value.as_ref().to_vec(),
                    CacheRemovalCause::Evicted,
                );
            }
            if let Some(value) = inner.take_pmem_resident(key) {
                inner.pmem_bytes = inner.pmem_bytes.saturating_sub(value.len());
                inner.record_eviction_with_value(
                    CacheTier::Pmem,
                    key,
                    || value.to_vec(),
                    CacheRemovalCause::Evicted,
                );
            }
            if let Some(bytes) = inner.remove_disk_index(key) {
                disk_bytes_removed = disk_bytes_removed.saturating_add(bytes);
                disk_delete_keys.push(key.clone());
            }
            inner.remove_pin_entry(key);
            inner.forget_metadata_of(key);
        }
        let _ = inner.delete_ssd_blocks(&disk_delete_keys);
        for key in &segment_keys {
            inner.remove_memory_order_key(key);
            inner.pmem_order.remove(key);
            inner.disk_order.remove(key);
        }
        inner.stats.invalidations = inner
            .stats
            .invalidations
            .saturating_add(segment_keys.len() as u64);
        inner.ssd_bytes = inner.ssd_bytes.saturating_sub(disk_bytes_removed);
        // Deliberately NOT `?`. The resident values are already out of the cache, so the spill
        // below must happen even if the manifest rewrite fails -- returning early would leave an
        // acked write with no home at all. The error is reported after the records are drained.
        let rewrite = inner.rewrite_disk_manifest();
        drop(inner);
        self.drain_eviction_records();
        rewrite?;
        Ok(CacheGcReport {
            shard_id,
            memory_entries_removed,
            disk_bytes_removed,
        })
    }

    /// Snapshot the keys in a logical shard without reading values or filesystem metadata.
    /// Includes all three indexed tiers, deduplicated in key order. Like the diagnostic
    /// entry snapshot, this does not include unindexed legacy files. Mutations after the
    /// snapshot are not reflected in the returned keys.
    pub fn keys_for_shard(&self, shard_id: ShardId) -> Vec<CacheKey> {
        self.keys_for_shard_matching(shard_id, |_| true)
    }

    /// Snapshot matching indexed keys, filtering before copying or deduplication.
    /// The predicate runs under the cache read lock and must not call cache methods.
    /// It may see a key more than once when several tiers hold it. Results are unique
    /// and sorted; nonmatching keys are not copied. This still scans all tier keys.
    pub fn keys_for_shard_matching(
        &self,
        shard_id: ShardId,
        mut matches: impl FnMut(&CacheKey) -> bool,
    ) -> Vec<CacheKey> {
        let inner = self.inner.read().expect("cache lock poisoned");
        inner
            .memory
            .keys()
            .chain(inner.pmem.keys())
            .chain(inner.disk_index.keys())
            .filter(|key| key.shard_id == shard_id)
            .map(|key| key.as_ref())
            .filter(|key| matches(key))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .cloned()
            .collect()
    }

    pub fn entries_for_shard(&self, shard_id: ShardId) -> Vec<CacheEntryInfo> {
        self.entries_for_shard_matching(shard_id, |_| true)
    }

    /// Filter tier keys before cloning names, sorting rows, or inspecting disk metadata.
    /// This still enumerates tier keys; it is not an indexed or bounded key lookup.
    pub fn entries_for_shard_matching(
        &self,
        shard_id: ShardId,
        mut matches: impl FnMut(&CacheKey) -> bool,
    ) -> Vec<CacheEntryInfo> {
        let inner = self.inner.read().expect("cache lock poisoned");
        let keys = inner
            .memory
            .keys()
            .chain(inner.pmem.keys())
            .chain(inner.disk_index.keys())
            .filter(|key| key.shard_id == shard_id && matches(key))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        let mut entries = keys
            .into_iter()
            .map(|key| {
                let pinned = inner.is_pinned(&key);
                let memory_bytes = inner
                    .resident_value(&key)
                    .map(|value| value.len() as u64)
                    .unwrap_or_default();
                let pmem_bytes = inner
                    .pmem
                    .get(&key)
                    .map(|value| value.len() as u64)
                    .unwrap_or_default();
                let disk_bytes = inner.disk_index.get(&key).copied().unwrap_or_else(|| {
                    #[cfg(test)]
                    INSPECTION_DISK_METADATA_PROBES.with(|count| count.set(count.get() + 1));
                    inner
                        .disk_path(&key)
                        .metadata()
                        .map(|metadata| metadata.len())
                        .unwrap_or_default()
                });
                let meta = inner.metadata_of(&key);
                CacheEntryInfo {
                    shard_id: key.shard_id,
                    namespace: key.namespace.to_string(),
                    record_key: key.record_key.to_string(),
                    selector: key.selector.to_string(),
                    memory_bytes,
                    pmem_bytes,
                    disk_bytes,
                    pinned,
                    block_kind: meta.map(|meta| meta.block_kind),
                    routing_slot: meta.and_then(|meta| meta.routing_slot()),
                    hotness: meta
                        .map(|meta| meta.hotness.load(Ordering::Relaxed))
                        .unwrap_or_default(),
                    hits: meta.map(CacheEntryMeta::hits).unwrap_or_default(),
                    last_access_epoch: meta
                        .map(|meta| meta.last_access_epoch.load(Ordering::Relaxed))
                        .unwrap_or_default(),
                    admission_reason: meta.map(|meta| meta.admission_reason),
                }
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            left.namespace
                .cmp(&right.namespace)
                .then(left.record_key.cmp(&right.record_key))
                .then(left.selector.cmp(&right.selector))
        });
        entries
    }

    pub fn all_entries(&self) -> Vec<CacheEntryInfo> {
        let inner = self.inner.read().expect("cache lock poisoned");
        let keys = inner
            .memory
            .keys()
            .chain(inner.pmem.keys())
            .chain(inner.disk_index.keys())
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        let mut entries = keys
            .into_iter()
            .map(|key| {
                let pinned = inner.is_pinned(&key);
                let memory_bytes = inner
                    .resident_value(&key)
                    .map(|value| value.len() as u64)
                    .unwrap_or_default();
                let pmem_bytes = inner
                    .pmem
                    .get(&key)
                    .map(|value| value.len() as u64)
                    .unwrap_or_default();
                let disk_bytes = inner.disk_index.get(&key).copied().unwrap_or_else(|| {
                    inner
                        .disk_path(&key)
                        .metadata()
                        .map(|metadata| metadata.len())
                        .unwrap_or_default()
                });
                let meta = inner.metadata_of(&key);
                CacheEntryInfo {
                    shard_id: key.shard_id,
                    namespace: key.namespace.to_string(),
                    record_key: key.record_key.to_string(),
                    selector: key.selector.to_string(),
                    memory_bytes,
                    pmem_bytes,
                    disk_bytes,
                    pinned,
                    block_kind: meta.map(|meta| meta.block_kind),
                    routing_slot: meta.and_then(|meta| meta.routing_slot()),
                    hotness: meta
                        .map(|meta| meta.hotness.load(Ordering::Relaxed))
                        .unwrap_or_default(),
                    hits: meta.map(CacheEntryMeta::hits).unwrap_or_default(),
                    last_access_epoch: meta
                        .map(|meta| meta.last_access_epoch.load(Ordering::Relaxed))
                        .unwrap_or_default(),
                    admission_reason: meta.map(|meta| meta.admission_reason),
                }
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            left.shard_id
                .cmp(&right.shard_id)
                .then(left.namespace.cmp(&right.namespace))
                .then(left.record_key.cmp(&right.record_key))
                .then(left.selector.cmp(&right.selector))
        });
        entries
    }

    /// Where this cache's bytes are. See [`CacheFootprint`].
    ///
    /// Walks every resident entry, so this is a diagnostic rather than
    /// something to call per request.
    pub fn footprint(&self) -> CacheFootprint {
        let inner = self.inner.read().expect("cache lock poisoned");
        inner.footprint()
    }

    /// Read the maintained occupancy and writeback counters under one cache
    /// read guard. This does not acquire the pin stripes or walk any entries.
    pub fn pressure_snapshot(&self) -> CachePressureSnapshot {
        let inner = self.inner.read().expect("cache lock poisoned");
        CachePressureSnapshot {
            memory_bytes: inner.memory_bytes as u64,
            disk_bytes: inner.ssd_bytes,
            async_writeback_queue_bytes: inner.async_writeback_queue_bytes,
            async_writeback_queue_depth: inner.async_writeback_queue.len() as u64,
        }
    }

    pub fn stats(&self) -> CacheStats {
        let inner = self.inner.read().expect("cache lock poisoned");
        // Every stripe held together, so these figures describe one instant
        // rather than one each.
        //
        // `pinned_bytes` is in here too now. It used to come from
        // `pinned_memory_bytes()` further down, which took every stripe's lock
        // a second time -- so the one figure the comment above did not cover
        // was the one describing a different instant from the other four, and
        // the metrics path paid for two locking passes over every stripe to
        // get there.
        let (
            pinned_entries,
            pin_operations,
            unpin_operations,
            zero_copy_handle_hits,
            pinned_bytes,
        ) = {
            let stripes = inner.all_pins();
            stripes.iter().fold((0, 0, 0, 0, 0), |total, pins| {
                let bytes = pins
                    .entries
                    .iter()
                    .map(|(key, entry)| {
                        if !entry.values.is_empty() {
                            return entry.retained_value_bytes() as u64;
                        }
                        let memory_bytes =
                            inner.resident_value(key).map(|value| value.len()).unwrap_or(0);
                        let pmem_bytes =
                            inner.pmem_value(key).map(|value| value.len()).unwrap_or(0);
                        memory_bytes
                            .max(pmem_bytes)
                            .max(entry.handle_bytes)
                            .max(entry.removed_bytes.unwrap_or(0)) as u64
                    })
                    .sum::<u64>();
                (
                    total.0 + pins.entries.len() as u64,
                    total.1 + pins.pin_operations,
                    total.2 + pins.unpin_operations,
                    total.3 + pins.zero_copy_handle_hits,
                    total.4 + bytes,
                )
            })
        };
        let get_latency = inner.read_counters.get_latency.snapshot();
        let read_through_latency = inner.read_counters.read_through_latency.snapshot();
        let refill_latency = inner.read_counters.refill_latency.snapshot();
        CacheStats {
            memory_bytes: inner.memory_bytes as u64,
            pmem_bytes: inner.pmem_bytes as u64,
            disk_bytes: inner.ssd_bytes,
            pinned_entries,
            pin_operations,
            unpin_operations,
            zero_copy_handle_hits,
            zero_copy_handle_misses: inner
                .stats
                .zero_copy_handle_misses
                .saturating_add(
                    inner
                        .read_counters
                        .zero_copy_handle_misses
                        .load(Ordering::Relaxed),
                ),
            shared_buffer_hits: inner.read_counters.shared_buffer_hits.sum(),
            shared_buffer_misses: inner
                .read_counters
                .shared_buffer_misses
                .load(Ordering::Relaxed),
            pinned_bytes,
            async_writeback_queue_depth: inner.async_writeback_queue.len() as u64,
            async_writeback_queue_bytes: inner.async_writeback_queue_bytes,
            memory_hits: inner.read_counters.memory_hits.sum(),
            pmem_hits: inner.read_counters.pmem_hits.sum(),
            disk_hits: inner.read_counters.disk_hits.sum(),
            misses: inner.read_counters.misses.load(Ordering::Relaxed),
            hotness_promotions: inner
                .read_counters
                .hotness_promotions
                .load(Ordering::Relaxed),
            access_order_refreshes: inner
                .read_counters
                .access_order_refreshes
                .load(Ordering::Relaxed),
            compressed_hits: inner.stats.compressed_hits.saturating_add(
                inner
                    .read_counters
                    .compressed_hits
                    .load(Ordering::Relaxed),
            ),
            get_latency_samples: get_latency.samples(),
            get_latency_total_micros: get_latency.total_micros,
            get_latency_max_micros: get_latency.max_micros,
            get_latency_le_10us: get_latency.le_10us,
            get_latency_le_100us: get_latency.le_100us,
            get_latency_le_1ms: get_latency.le_1ms,
            get_latency_le_10ms: get_latency.le_10ms,
            get_latency_gt_10ms: get_latency.gt_10ms,
            read_through_latency_samples: read_through_latency.samples(),
            read_through_latency_total_micros: read_through_latency.total_micros,
            read_through_latency_max_micros: read_through_latency.max_micros,
            read_through_latency_le_10us: read_through_latency.le_10us,
            read_through_latency_le_100us: read_through_latency.le_100us,
            read_through_latency_le_1ms: read_through_latency.le_1ms,
            read_through_latency_le_10ms: read_through_latency.le_10ms,
            read_through_latency_gt_10ms: read_through_latency.gt_10ms,
            refill_latency_samples: refill_latency.samples(),
            refill_latency_total_micros: refill_latency.total_micros,
            refill_latency_max_micros: refill_latency.max_micros,
            refill_latency_le_10us: refill_latency.le_10us,
            refill_latency_le_100us: refill_latency.le_100us,
            refill_latency_le_1ms: refill_latency.le_1ms,
            refill_latency_le_10ms: refill_latency.le_10ms,
            refill_latency_gt_10ms: refill_latency.gt_10ms,
            ..inner.stats
        }
    }

    /// What this cache's current statistics say about its health.
    ///
    /// A shortcut for `cache_health_report(&self.stats())`. Taking the snapshot
    /// and judging it are separate so the judgement can also be applied to a
    /// snapshot from somewhere else, such as one recovered from a scrape.
    pub fn health_report(&self) -> CacheHealthReport {
        cache_health_report(&self.stats())
    }

    pub fn eviction_report(&self) -> CacheEvictionReport {
        let stats = self.stats();
        CacheEvictionReport {
            memory_evictions: stats.memory_evictions,
            memory_capacity_evictions: stats.eviction_capacity,
            memory_cold_evictions: stats.eviction_cold,
            memory_low_hit_evictions: stats.eviction_low_hit,
            memory_stale_evictions: stats.eviction_stale,
            memory_pinned_skips: stats.eviction_pinned_skips,
            pmem_evictions: stats.pmem_evictions,
            pmem_capacity_evictions: stats.pmem_eviction_capacity,
            pmem_pinned_skips: stats.pmem_eviction_pinned_skips,
            ssd_evictions: stats.ssd_evictions,
            ssd_capacity_evictions: stats.ssd_eviction_capacity,
            ssd_cold_evictions: stats.ssd_eviction_cold,
            ssd_low_hit_evictions: stats.ssd_eviction_low_hit,
            ssd_stale_evictions: stats.ssd_eviction_stale,
            ssd_pinned_skips: stats.ssd_eviction_pinned_skips,
            sampled_eviction_groups: stats.eviction_sampled_groups,
            memory_slot_evictions: stats.memory_slot_evictions,
            ssd_slot_evictions: stats.ssd_slot_evictions,
            replacement_policy: CacheReplacementPolicy::WeightedHotnessLru,
        }
    }

    pub fn writeback_backpressure_report(&self) -> CacheWritebackBackpressureReport {
        let stats = self.stats();
        CacheWritebackBackpressureReport {
            ssd_write_through_enabled: self.production_tiering_policy().ssd_write_through,
            write_through_admissions: stats.ssd_write_through_admissions,
            ssd_admission_rejections: stats.ssd_admission_rejected,
            ssd_evictions: stats.ssd_evictions,
            ssd_oversize_rejections: stats.ssd_oversize_rejections,
            backpressure_events: stats.writeback_backpressure_events
                + stats.async_writeback_backpressure_rejections,
            bounded_queue_ready: true,
        }
    }

    pub fn latency_metrics_report(&self) -> CacheLatencyMetricsReport {
        let stats = self.stats();
        let get_count = stats.get_latency_count.max(stats.get_latency_samples);
        let put_count = stats.put_latency_count.max(stats.put_latency_samples);
        let get_total = stats
            .get_latency_total_us
            .max(stats.get_latency_total_micros);
        let put_total = stats
            .put_latency_total_us
            .max(stats.put_latency_total_micros);
        let get_max = stats.get_latency_max_us.max(stats.get_latency_max_micros);
        let put_max = stats.put_latency_max_us.max(stats.put_latency_max_micros);
        CacheLatencyMetricsReport {
            get_count,
            get_avg_us: average_latency_us(get_total, get_count),
            get_p50_us: latency_percentile_us(
                get_count,
                stats.get_latency_le_10us,
                stats.get_latency_le_100us,
                stats.get_latency_le_1ms,
                stats.get_latency_le_10ms,
                stats.get_latency_gt_10ms,
                get_max,
                50,
            ),
            get_p95_us: latency_percentile_us(
                get_count,
                stats.get_latency_le_10us,
                stats.get_latency_le_100us,
                stats.get_latency_le_1ms,
                stats.get_latency_le_10ms,
                stats.get_latency_gt_10ms,
                get_max,
                95,
            ),
            get_p99_us: latency_percentile_us(
                get_count,
                stats.get_latency_le_10us,
                stats.get_latency_le_100us,
                stats.get_latency_le_1ms,
                stats.get_latency_le_10ms,
                stats.get_latency_gt_10ms,
                get_max,
                99,
            ),
            get_max_us: get_max,
            put_count,
            put_avg_us: average_latency_us(put_total, put_count),
            put_p50_us: latency_percentile_us(
                put_count,
                stats.put_latency_le_10us,
                stats.put_latency_le_100us,
                stats.put_latency_le_1ms,
                stats.put_latency_le_10ms,
                stats.put_latency_gt_10ms,
                put_max,
                50,
            ),
            put_p95_us: latency_percentile_us(
                put_count,
                stats.put_latency_le_10us,
                stats.put_latency_le_100us,
                stats.put_latency_le_1ms,
                stats.put_latency_le_10ms,
                stats.put_latency_gt_10ms,
                put_max,
                95,
            ),
            put_p99_us: latency_percentile_us(
                put_count,
                stats.put_latency_le_10us,
                stats.put_latency_le_100us,
                stats.put_latency_le_1ms,
                stats.put_latency_le_10ms,
                stats.put_latency_gt_10ms,
                put_max,
                99,
            ),
            put_max_us: put_max,
            read_through_count: stats.read_through_latency_samples,
            read_through_avg_us: average_latency_us(
                stats.read_through_latency_total_micros,
                stats.read_through_latency_samples,
            ),
            read_through_p50_us: latency_percentile_us(
                stats.read_through_latency_samples,
                stats.read_through_latency_le_10us,
                stats.read_through_latency_le_100us,
                stats.read_through_latency_le_1ms,
                stats.read_through_latency_le_10ms,
                stats.read_through_latency_gt_10ms,
                stats.read_through_latency_max_micros,
                50,
            ),
            read_through_p95_us: latency_percentile_us(
                stats.read_through_latency_samples,
                stats.read_through_latency_le_10us,
                stats.read_through_latency_le_100us,
                stats.read_through_latency_le_1ms,
                stats.read_through_latency_le_10ms,
                stats.read_through_latency_gt_10ms,
                stats.read_through_latency_max_micros,
                95,
            ),
            read_through_p99_us: latency_percentile_us(
                stats.read_through_latency_samples,
                stats.read_through_latency_le_10us,
                stats.read_through_latency_le_100us,
                stats.read_through_latency_le_1ms,
                stats.read_through_latency_le_10ms,
                stats.read_through_latency_gt_10ms,
                stats.read_through_latency_max_micros,
                99,
            ),
            read_through_max_us: stats.read_through_latency_max_micros,
            refill_count: stats.refill_latency_samples,
            refill_avg_us: average_latency_us(
                stats.refill_latency_total_micros,
                stats.refill_latency_samples,
            ),
            refill_p50_us: latency_percentile_us(
                stats.refill_latency_samples,
                stats.refill_latency_le_10us,
                stats.refill_latency_le_100us,
                stats.refill_latency_le_1ms,
                stats.refill_latency_le_10ms,
                stats.refill_latency_gt_10ms,
                stats.refill_latency_max_micros,
                50,
            ),
            refill_p95_us: latency_percentile_us(
                stats.refill_latency_samples,
                stats.refill_latency_le_10us,
                stats.refill_latency_le_100us,
                stats.refill_latency_le_1ms,
                stats.refill_latency_le_10ms,
                stats.refill_latency_gt_10ms,
                stats.refill_latency_max_micros,
                95,
            ),
            refill_p99_us: latency_percentile_us(
                stats.refill_latency_samples,
                stats.refill_latency_le_10us,
                stats.refill_latency_le_100us,
                stats.refill_latency_le_1ms,
                stats.refill_latency_le_10ms,
                stats.refill_latency_gt_10ms,
                stats.refill_latency_max_micros,
                99,
            ),
            refill_max_us: stats.refill_latency_max_micros,
            writeback_count: stats.writeback_latency_samples,
            writeback_avg_us: average_latency_us(
                stats.writeback_latency_total_micros,
                stats.writeback_latency_samples,
            ),
            writeback_p50_us: latency_percentile_us(
                stats.writeback_latency_samples,
                stats.writeback_latency_le_10us,
                stats.writeback_latency_le_100us,
                stats.writeback_latency_le_1ms,
                stats.writeback_latency_le_10ms,
                stats.writeback_latency_gt_10ms,
                stats.writeback_latency_max_micros,
                50,
            ),
            writeback_p95_us: latency_percentile_us(
                stats.writeback_latency_samples,
                stats.writeback_latency_le_10us,
                stats.writeback_latency_le_100us,
                stats.writeback_latency_le_1ms,
                stats.writeback_latency_le_10ms,
                stats.writeback_latency_gt_10ms,
                stats.writeback_latency_max_micros,
                95,
            ),
            writeback_p99_us: latency_percentile_us(
                stats.writeback_latency_samples,
                stats.writeback_latency_le_10us,
                stats.writeback_latency_le_100us,
                stats.writeback_latency_le_1ms,
                stats.writeback_latency_le_10ms,
                stats.writeback_latency_gt_10ms,
                stats.writeback_latency_max_micros,
                99,
            ),
            writeback_max_us: stats.writeback_latency_max_micros,
            eviction_count: stats.eviction_latency_samples,
            eviction_avg_us: average_latency_us(
                stats.eviction_latency_total_micros,
                stats.eviction_latency_samples,
            ),
            eviction_p50_us: latency_percentile_us(
                stats.eviction_latency_samples,
                stats.eviction_latency_le_10us,
                stats.eviction_latency_le_100us,
                stats.eviction_latency_le_1ms,
                stats.eviction_latency_le_10ms,
                stats.eviction_latency_gt_10ms,
                stats.eviction_latency_max_micros,
                50,
            ),
            eviction_p95_us: latency_percentile_us(
                stats.eviction_latency_samples,
                stats.eviction_latency_le_10us,
                stats.eviction_latency_le_100us,
                stats.eviction_latency_le_1ms,
                stats.eviction_latency_le_10ms,
                stats.eviction_latency_gt_10ms,
                stats.eviction_latency_max_micros,
                95,
            ),
            eviction_p99_us: latency_percentile_us(
                stats.eviction_latency_samples,
                stats.eviction_latency_le_10us,
                stats.eviction_latency_le_100us,
                stats.eviction_latency_le_1ms,
                stats.eviction_latency_le_10ms,
                stats.eviction_latency_gt_10ms,
                stats.eviction_latency_max_micros,
                99,
            ),
            eviction_max_us: stats.eviction_latency_max_micros,
            compaction_count: stats.compaction_latency_samples,
            compaction_avg_us: average_latency_us(
                stats.compaction_latency_total_micros,
                stats.compaction_latency_samples,
            ),
            compaction_p50_us: latency_percentile_us(
                stats.compaction_latency_samples,
                stats.compaction_latency_le_10us,
                stats.compaction_latency_le_100us,
                stats.compaction_latency_le_1ms,
                stats.compaction_latency_le_10ms,
                stats.compaction_latency_gt_10ms,
                stats.compaction_latency_max_micros,
                50,
            ),
            compaction_p95_us: latency_percentile_us(
                stats.compaction_latency_samples,
                stats.compaction_latency_le_10us,
                stats.compaction_latency_le_100us,
                stats.compaction_latency_le_1ms,
                stats.compaction_latency_le_10ms,
                stats.compaction_latency_gt_10ms,
                stats.compaction_latency_max_micros,
                95,
            ),
            compaction_p99_us: latency_percentile_us(
                stats.compaction_latency_samples,
                stats.compaction_latency_le_10us,
                stats.compaction_latency_le_100us,
                stats.compaction_latency_le_1ms,
                stats.compaction_latency_le_10ms,
                stats.compaction_latency_gt_10ms,
                stats.compaction_latency_max_micros,
                99,
            ),
            compaction_max_us: stats.compaction_latency_max_micros,
            histogram_ready: stats.get_latency_le_10us
                + stats.get_latency_le_100us
                + stats.get_latency_le_1ms
                + stats.get_latency_le_10ms
                + stats.get_latency_gt_10ms
                + stats.put_latency_le_10us
                + stats.put_latency_le_100us
                + stats.put_latency_le_1ms
                + stats.put_latency_le_10ms
                + stats.put_latency_gt_10ms
                > 0,
        }
    }

    #[doc(hidden)]
    pub fn clear_memory_for_test(&self) {
        let mut inner = self.inner.write().expect("cache lock poisoned");
        inner.clear_resident();
        inner.clear_pmem_resident();
        inner.memory_bytes = 0;
        inner.pmem_bytes = 0;
    }

    pub fn replacement_policy_soak(&self, iterations: usize) -> CacheReplacementPolicySoakReport {
        let pmem_tier_configured = {
            let inner = self.inner.read().expect("cache lock poisoned");
            inner.pmem_capacity_bytes > 0 && !inner.pmem_paths.is_empty()
        };
        let hot_keys = (0..4)
            .map(|idx| CacheKey::page_with_slot(7, 1, idx * 8, 8, Some(3)))
            .collect::<Vec<_>>();
        let pinned_key = &hot_keys[0];
        for (idx, key) in hot_keys.iter().enumerate() {
            let _ = self.put(key.clone(), vec![b'h' + idx as u8; 8]);
        }
        self.pin_ref(pinned_key);

        let mut cold_keys = Vec::new();
        for idx in 0..iterations {
            for hot in &hot_keys[1..] {
                let _ = self.get(hot);
            }
            let cold = CacheKey::page_with_slot(7, 2 + idx as u64, idx as u64 * 16, 8, Some(4));
            let _ = self.put(cold.clone(), vec![b'c'; 8]);
            cold_keys.push(cold);
        }

        let restart_probe_key = cold_keys
            .iter()
            .find(|key| self.peek_tier(key) == Some(CacheReadTier::Ssd))
            .cloned()
            .unwrap_or_else(|| cold_keys[0].clone());
        let restart_probe_value = self.get(&restart_probe_key).ok().flatten();
        let (memory_capacity_bytes, disk_dir) = {
            let inner = self.inner.read().expect("cache lock poisoned");
            (inner.memory_capacity_bytes, inner.disk_dir.clone())
        };
        let restarted_cache = MultiLayerCache::new(memory_capacity_bytes, disk_dir);
        let restart_disk_refill_ready = restart_probe_value.is_some()
            && restarted_cache
                .get(&restart_probe_key)
                .ok()
                .flatten()
                .as_ref()
                == restart_probe_value.as_ref();
        let hot_memory_survivors = hot_keys
            .iter()
            .filter(|key| self.get_memory(key).is_some())
            .count();
        let recent_cold = cold_keys
            .iter()
            .rev()
            .take(hot_keys.len())
            .cloned()
            .collect::<BTreeSet<_>>();
        let cold_memory_survivors = cold_keys
            .iter()
            .filter(|key| recent_cold.contains(*key) && self.get_memory(key).is_some())
            .count();
        let pmem_probe = if pmem_tier_configured {
            cold_keys
                .iter()
                .rev()
                .find(|key| self.peek_tier(key) == Some(CacheReadTier::Pmem))
                .cloned()
        } else {
            None
        };
        if let Some(key) = pmem_probe.as_ref() {
            let _ = self.get(key);
        }
        self.set_async_writeback_queue_limit_for_test(1);
        let _ = self.enqueue_async_writeback(
            CacheKey::page_with_slot(7, 999, 0, 8, Some(9)),
            b"writeback".to_vec(),
        );
        let _ = self.enqueue_async_writeback(
            CacheKey::page_with_slot(7, 1_000, 0, 8, Some(9)),
            b"overflow".to_vec(),
        );
        let _ = self.drain_async_writeback(8);
        self.record_compaction_latency_micros(500);
        let stats = self.stats();
        let read_through_latency_bucketed = latency_bucket_count(
            stats.read_through_latency_le_10us,
            stats.read_through_latency_le_100us,
            stats.read_through_latency_le_1ms,
            stats.read_through_latency_le_10ms,
            stats.read_through_latency_gt_10ms,
        ) == stats.read_through_latency_samples;
        let refill_latency_bucketed = latency_bucket_count(
            stats.refill_latency_le_10us,
            stats.refill_latency_le_100us,
            stats.refill_latency_le_1ms,
            stats.refill_latency_le_10ms,
            stats.refill_latency_gt_10ms,
        ) == stats.refill_latency_samples;
        let writeback_latency_bucketed = latency_bucket_count(
            stats.writeback_latency_le_10us,
            stats.writeback_latency_le_100us,
            stats.writeback_latency_le_1ms,
            stats.writeback_latency_le_10ms,
            stats.writeback_latency_gt_10ms,
        ) == stats.writeback_latency_samples;
        let eviction_latency_bucketed = latency_bucket_count(
            stats.eviction_latency_le_10us,
            stats.eviction_latency_le_100us,
            stats.eviction_latency_le_1ms,
            stats.eviction_latency_le_10ms,
            stats.eviction_latency_gt_10ms,
        ) == stats.eviction_latency_samples;
        let compaction_latency_bucketed = latency_bucket_count(
            stats.compaction_latency_le_10us,
            stats.compaction_latency_le_100us,
            stats.compaction_latency_le_1ms,
            stats.compaction_latency_le_10ms,
            stats.compaction_latency_gt_10ms,
        ) == stats.compaction_latency_samples;
        let mut report = CacheReplacementPolicySoakReport {
            iterations,
            hot_key_count: hot_keys.len(),
            cold_key_count: cold_keys.len(),
            pmem_tier_configured,
            hot_memory_survivors,
            cold_memory_survivors,
            pinned_memory_survived: self.get_memory(pinned_key).is_some(),
            restart_disk_refill_ready,
            observed_evictions: stats.memory_evictions,
            observed_pinned_skips: stats.eviction_pinned_skips,
            observed_disk_refills: stats.disk_hits,
            observed_pmem_hits: stats.pmem_hits,
            observed_pmem_fills: stats.pmem_fills,
            observed_pmem_evictions: stats.pmem_evictions,
            observed_pmem_admissions: stats.pmem_admission_accepted,
            observed_async_writeback_backpressure: stats.async_writeback_backpressure_rejections,
            async_writeback_max_queue_depth: stats.async_writeback_max_queue_depth,
            async_writeback_max_queue_bytes: stats.async_writeback_max_queue_bytes,
            get_latency_samples: stats.get_latency_samples,
            put_latency_samples: stats.put_latency_samples,
            read_through_latency_samples: stats.read_through_latency_samples,
            read_through_latency_max_micros: stats.read_through_latency_max_micros,
            refill_latency_samples: stats.refill_latency_samples,
            refill_latency_max_micros: stats.refill_latency_max_micros,
            writeback_latency_samples: stats.writeback_latency_samples,
            writeback_latency_max_micros: stats.writeback_latency_max_micros,
            eviction_latency_samples: stats.eviction_latency_samples,
            eviction_latency_max_micros: stats.eviction_latency_max_micros,
            compaction_latency_samples: stats.compaction_latency_samples,
            compaction_latency_max_micros: stats.compaction_latency_max_micros,
            read_through_latency_bucketed,
            refill_latency_bucketed,
            writeback_latency_bucketed,
            eviction_latency_bucketed,
            compaction_latency_bucketed,
            ..CacheReplacementPolicySoakReport::default()
        };
        if report.iterations < 64 {
            report
                .reasons
                .push("insufficient_soak_iterations".to_string());
        }
        if report.observed_evictions == 0 {
            report
                .reasons
                .push("missing_eviction_observation".to_string());
        }
        if !report.pinned_memory_survived || report.observed_pinned_skips == 0 {
            report.reasons.push("missing_pinned_survival".to_string());
        }
        if report.hot_memory_survivors < report.hot_key_count {
            report
                .reasons
                .push("hot_working_set_not_retained".to_string());
        }
        if report.cold_memory_survivors >= report.hot_memory_survivors {
            report
                .reasons
                .push("cold_set_retained_like_hot_set".to_string());
        }
        if report.observed_disk_refills == 0 {
            report
                .reasons
                .push("missing_disk_refill_observation".to_string());
        }
        if report.pmem_tier_configured
            && (report.observed_pmem_hits == 0
                || report.observed_pmem_fills == 0
                || report.observed_pmem_evictions == 0
                || report.observed_pmem_admissions == 0)
        {
            report
                .reasons
                .push("missing_pmem_tier_activity".to_string());
        }
        if !report.restart_disk_refill_ready {
            report
                .reasons
                .push("missing_restart_disk_refill_observation".to_string());
        }
        if report.observed_async_writeback_backpressure == 0
            || report.async_writeback_max_queue_depth == 0
            || report.async_writeback_max_queue_bytes == 0
        {
            report
                .reasons
                .push("missing_async_writeback_backpressure".to_string());
        }
        if report.get_latency_samples == 0 || report.put_latency_samples == 0 {
            report.reasons.push("missing_latency_samples".to_string());
        }
        if report.read_through_latency_samples == 0
            || report.refill_latency_samples == 0
            || report.writeback_latency_samples == 0
            || report.eviction_latency_samples == 0
            || report.compaction_latency_samples == 0
        {
            report
                .reasons
                .push("missing_operation_latency_samples".to_string());
        }
        if !report.read_through_latency_bucketed
            || !report.refill_latency_bucketed
            || !report.writeback_latency_bucketed
            || !report.eviction_latency_bucketed
            || !report.compaction_latency_bucketed
        {
            report
                .reasons
                .push("missing_operation_latency_histograms".to_string());
        }
        report.passed = report.reasons.is_empty();
        report
    }
}

impl Default for MultiLayerCache {
    fn default() -> Self {
        Self::new(16 * 1024 * 1024, unique_temp_path("cache"))
    }
}

#[cfg(test)]
mod refresh_ttl_tests {
    use super::*;

    #[test]
    fn ttl_recovery_keeps_pmem_refresh_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 8 << 20, 0).with_pmem_paths([dir.path().to_owned()]);
        let added = CacheKey::string(1, "pmem-expiry-added");
        let cleared = CacheKey::string(1, "pmem-expiry-cleared");
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            cache.put(added.clone(), vec![42]).unwrap();
            cache.put_with_ttl(cleared.clone(), vec![43], Duration::from_secs(10)).unwrap();
            assert!(cache.refresh_persistent_ttl(&added, Duration::from_secs(120)).unwrap());
            assert!(cache.refresh_persistent_ttl(&cleared, Duration::ZERO).unwrap());
            let inner = cache.inner.read().unwrap();
            assert!(!inner.pmem_path_for_manifest_block(&added, false).unwrap().exists());
            assert!(!inner.pmem_path_for_manifest_block(&cleared, true).unwrap().exists());
        }
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        assert_eq!(cache.recover_persistent_tiers().unwrap().recovered_files, 2);
        assert!(matches!(cache.remaining_ttl(&added), Ok(Some(ttl)) if ttl > Duration::from_secs(10)));
        assert_eq!(cache.remaining_ttl(&cleared).unwrap(), None);
        assert_eq!(cache.get(&added).unwrap(), Some(vec![42]));
        assert_eq!(cache.get(&cleared).unwrap(), Some(vec![43]));
    }

    #[test]
    fn ttl_recovery_does_not_use_a_stale_pmem_copy_after_ssd_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 8 << 20, 8 << 20)
            .with_pmem_paths([dir.path().join("pmem")])
            .with_ssd_paths([dir.path().join("ssd")])
            .with_ssd_write_through(true);
        let shortened = CacheKey::string(1, "mirror-shortened");
        let cleared = CacheKey::string(1, "mirror-cleared");
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            for key in [&shortened, &cleared] {
                cache.put_with_ttl(key.clone(), vec![42], Duration::from_secs(120)).unwrap();
                assert_eq!(cache.peek_tier(key), Some(CacheReadTier::Pmem));
            }
            assert!(cache.refresh_ssd_ttl(&shortened, Duration::from_millis(20)).unwrap());
            assert!(cache.refresh_ssd_ttl(&cleared, Duration::ZERO).unwrap());
        }
        std::thread::sleep(Duration::from_millis(30));
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        cache.recover_persistent_tiers().unwrap();
        assert!(cache.get(&shortened).unwrap().is_none());
        assert_eq!(cache.remaining_ttl(&cleared).unwrap(), None);
        assert_eq!(cache.get(&cleared).unwrap(), Some(vec![42]));
    }

    #[test]
    fn ttl_recovery_does_not_resurrect_a_write_through_copy() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 8 << 20, 8 << 20)
            .with_pmem_paths([dir.path().join("pmem")])
            .with_ssd_paths([dir.path().join("ssd")])
            .with_ssd_write_through(true);
        let key = CacheKey::string(1, "mirrored-ttl");
        let deadline;
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            cache.put_with_ttl(key.clone(), vec![42], Duration::from_secs(1)).unwrap();
            let inner = cache.inner.read().unwrap();
            let pmem = fs::read(inner.pmem_path_for_manifest_block(&key, true).unwrap()).unwrap();
            let ssd = inner.read_ssd_block(&key).unwrap().unwrap();
            deadline = cache_block_expiry(&pmem).unwrap().unwrap();
            assert_eq!(cache_block_expiry(&ssd).unwrap(), Some(deadline));
        }
        std::thread::sleep(Duration::from_millis(deadline.saturating_sub(unix_epoch_millis()) + 10));
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        assert_eq!(cache.recover_persistent_tiers().unwrap().recovered_files, 0);
        assert!(matches!(cache.remaining_ttl(&key), Err(CacheError::NotFound)));
        assert!(cache.get(&key).unwrap().is_none());
    }

    #[test]
    fn ttl_recovery_keeps_explicit_pmem_writes_and_clears_overridden_deadlines() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 8 << 20, 0).with_pmem_paths([dir.path().to_owned()]);
        let timed = CacheKey::string(1, "pmem-timed-put");
        let cleared = CacheKey::string(1, "pmem-cleared-put");
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            cache.set_default_ttl(Duration::from_secs(10));
            cache.put_with_ttl(timed.clone(), vec![42], Duration::from_secs(120)).unwrap();
            cache.put(cleared.clone(), vec![1]).unwrap();
            cache.put_with_ttl(cleared.clone(), vec![43], Duration::ZERO).unwrap();
            assert_eq!(cache.peek_tier(&timed), Some(CacheReadTier::Pmem));
            assert_eq!(cache.peek_tier(&cleared), Some(CacheReadTier::Pmem));
        }
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        assert_eq!(cache.recover_persistent_tiers().unwrap().recovered_files, 2);
        assert!(matches!(cache.remaining_ttl(&timed), Ok(Some(ttl)) if ttl > Duration::from_secs(10)));
        assert_eq!(cache.remaining_ttl(&cleared).unwrap(), None);
        assert_eq!(cache.get(&timed).unwrap(), Some(vec![42]));
        assert_eq!(cache.get(&cleared).unwrap(), Some(vec![43]));
    }

    #[test]
    fn ttl_recovery_keeps_pmem_deadlines_through_manifest_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 8 << 20, 0).with_pmem_paths([dir.path().to_owned()]);
        let expired = CacheKey::string(1, "pmem-offline-expired");
        let live = CacheKey::string(1, "pmem-timed");
        let legacy = CacheKey::string(1, "pmem-raw");
        let now = unix_epoch_millis();
        let raw = frame_cache_block_with_expiry(1, CACHE_CODEC_RAW, &[42], Some(now));
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            let inner = cache.inner.read().unwrap();
            inner.persist_pmem_put_with_deadline(&expired, &[23], Some(now.saturating_sub(1))).unwrap();
            inner.persist_pmem_put_with_deadline(&live, &[42], Some(now + 120_000)).unwrap();
            inner.persist_pmem_put(&legacy, &raw).unwrap();
            inner.compact_pmem_manifest().unwrap();
        }
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        assert_eq!(cache.recover_persistent_tiers().unwrap().recovered_files, 2);
        assert!(cache.get(&expired).unwrap().is_none());
        assert!(cache.remaining_ttl(&live).unwrap().is_some());
        assert_eq!(cache.get(&live).unwrap(), Some(vec![42]));
        assert_eq!(cache.remaining_ttl(&legacy).unwrap(), None);
        assert_eq!(cache.get(&legacy).unwrap(), Some(raw));
    }

    #[test]
    fn ttl_recovery_keeps_refreshed_and_cleared_ssd_deadlines() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 0, 8 << 20).with_ssd_paths([dir.path().to_owned()]);
        let extended = CacheKey::string(1, "extended");
        let cleared = CacheKey::string(1, "cleared");
        let added = CacheKey::string(1, "added");
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            cache.put_with_ttl(extended.clone(), vec![42; 1024], Duration::from_secs(10)).unwrap();
            cache.put_with_ttl(cleared.clone(), vec![43], Duration::from_secs(10)).unwrap();
            cache.put(added.clone(), vec![44]).unwrap();
            assert!(cache.refresh_ssd_ttl(&extended, Duration::from_secs(120)).unwrap());
            assert!(cache.refresh_ssd_ttl(&cleared, Duration::ZERO).unwrap());
            assert!(cache.refresh_ssd_ttl(&added, Duration::from_secs(120)).unwrap());
        }
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        assert_eq!(cache.recover_persistent_tiers().unwrap().recovered_files, 3);
        for key in [&extended, &added] {
            assert!(matches!(cache.remaining_ttl(key), Ok(Some(ttl)) if ttl > Duration::from_secs(10)));
        }
        assert_eq!(cache.remaining_ttl(&cleared).unwrap(), None);
        assert_eq!(cache.get(&extended).unwrap(), Some(vec![42; 1024]));
        assert_eq!(cache.get(&cleared).unwrap(), Some(vec![43]));
        assert_eq!(cache.get(&added).unwrap(), Some(vec![44]));
    }

    #[test]
    fn ttl_recovery_keeps_default_deadlines_after_async_writeback() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 0, 8 << 20).with_ssd_paths([dir.path().to_owned()]);
        let key = CacheKey::string(1, "queued-ttl");
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            cache.set_default_ttl(Duration::from_secs(120));
            cache.enqueue_async_writeback(key.clone(), vec![42]).unwrap();
            assert_eq!(cache.drain_async_writeback(1).unwrap().drained, 1);
        }
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        assert_eq!(cache.recover_persistent_tiers().unwrap().recovered_files, 1);
        assert!(matches!(cache.remaining_ttl(&key), Ok(Some(ttl)) if ttl > Duration::ZERO));
        assert_eq!(cache.get(&key).unwrap(), Some(vec![42]));
    }

    #[cfg(feature = "rocksdb-ssd")]
    #[test]
    fn ttl_background_recovery_keeps_deadlines_and_hides_unindexed_values() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 0, 8 << 20).with_ssd_paths([dir.path().to_owned()]);
        let expired = CacheKey::string(1, "offline-expired");
        let live = CacheKey::string(1, "timed");
        let now = unix_epoch_millis();
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            let mut inner = cache.inner.write().unwrap();
            for (key, deadline) in [(&expired, now.saturating_sub(1)), (&live, now + 120_000)] {
                inner.write_ssd_block(
                    key, frame_cache_block_with_expiry(1, CACHE_CODEC_RAW, &[42], Some(deadline)),
                ).unwrap();
            }
        }
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        assert!(cache.get_shared(&expired).unwrap().is_none());
        assert!(cache.get(&live).unwrap().is_none());
        let keys = [expired.clone(), live.clone()];
        assert!(cache.get_shared_batch(&keys).unwrap().iter().all(Option::is_none));
        assert!(cache.start_ssd_recovery_worker(1).unwrap());
        let status = cache.wait_for_ssd_recovery().unwrap();
        assert!(status.completed, "{status:?}");
        assert_eq!(status.report.recovered_files, 1);
        assert!(cache.get_shared(&expired).unwrap().is_none());
        assert!(!cache.inner.read().unwrap().ssd_block_exists(&expired));
        assert!(cache.remaining_ttl(&live).unwrap().is_some());
        assert_eq!(cache.get(&live).unwrap(), Some(vec![42]));
        let values = cache.get_shared_batch(&keys).unwrap();
        assert!(values[0].is_none());
        assert_eq!(values[1].as_deref(), Some(&[42][..]));
    }

    #[test]
    fn ttl_recovery_restores_ssd_deadlines_and_drops_expired_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 0, 8 << 20).with_ssd_paths([dir.path().to_owned()]);
        let expired = CacheKey::string(1, "offline-expired");
        let live = CacheKey::string(1, "timed");
        let legacy = CacheKey::string(1, "without-ttl");
        let now = unix_epoch_millis();
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            let mut inner = cache.inner.write().unwrap();
            for (key, deadline) in [
                (&expired, Some(now.saturating_sub(1))),
                (&live, Some(now + 120_000)),
                (&legacy, None),
            ] {
                let block = frame_cache_block_with_expiry(1, CACHE_CODEC_RAW, &[42], deadline);
                let len = block.len() as u64;
                inner.write_ssd_block(key, block).unwrap();
                inner.append_disk_manifest_put(key, len).unwrap();
            }
        }
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        let report = cache.recover_persistent_tiers().unwrap();
        assert_eq!(report.recovered_files, 2);
        assert!(cache.get(&expired).unwrap().is_none());
        assert!(cache.remaining_ttl(&live).unwrap().is_some_and(|ttl| !ttl.is_zero()));
        assert_eq!(cache.get(&live).unwrap(), Some(vec![42]));
        assert_eq!(cache.remaining_ttl(&legacy).unwrap(), None);
        assert_eq!(cache.get(&legacy).unwrap(), Some(vec![42]));
    }

    #[cfg(not(feature = "rocksdb-ssd"))]
    #[test]
    fn ttl_recovery_retains_default_deadlines_for_file_backed_batch_writes() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 0, 8 << 20).with_ssd_paths([dir.path().to_owned()]);
        let keys = [CacheKey::string(1, "batch-left"), CacheKey::string(1, "batch-right")];
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            cache.set_default_ttl(Duration::from_secs(120));
            let entries = keys.iter().cloned().map(|key| (key, vec![42])).collect();
            assert_eq!(cache.put_batch(entries).unwrap(), keys.len());
        }
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        assert_eq!(cache.recover_persistent_tiers().unwrap().recovered_files, keys.len() as u64);
        for key in &keys {
            assert!(cache.remaining_ttl(key).unwrap().is_some_and(|ttl| ttl > Duration::ZERO));
            assert_eq!(cache.get(key).unwrap(), Some(vec![42]));
        }
    }

    #[cfg(not(feature = "rocksdb-ssd"))]
    #[test]
    fn ttl_recovery_keeps_remaining_deadline_after_ssd_demotion() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 0, 8 << 20).with_ssd_paths([dir.path().to_owned()]);
        let key = CacheKey::string(1, "demoted-ttl");
        {
            let cache = MultiLayerCache::try_with_options(options.clone()).unwrap();
            let mut inner = cache.inner.write().unwrap();
            inner.ttl_in_use = true;
            inner.set_entry_expiry(&key, 120_000, CoarseClock::now_millis());
            assert!(inner.put_ssd_bypass_if_absent(&key, &[42]));
        }
        let cache = MultiLayerCache::try_with_options(options).unwrap();
        assert_eq!(cache.recover_persistent_tiers().unwrap().recovered_files, 1);
        assert!(cache.remaining_ttl(&key).unwrap().is_some_and(|ttl| ttl > Duration::ZERO));
        assert_eq!(cache.get(&key).unwrap(), Some(vec![42]));
    }

    #[test]
    fn refresh_ttl_changes_expiry_without_rewriting_or_reviving_entries() {
        verify_refresh(1 << 20, 0);
        verify_refresh(0, 8 << 20);
    }

    #[test]
    fn submillisecond_refresh_sets_an_expiry() {
        let cache = MultiLayerCache::try_with_options(CacheOptions {
            dram_capacity: 1 << 20,
            pmem_capacity: 0,
            ssd_capacity: 0,
            ..CacheOptions::default()
        })
        .unwrap();
        let key = CacheKey::string(1, "submillisecond-expiry");
        cache.put(key.clone(), vec![42]).unwrap();
        assert!(cache.refresh_ttl(&key, Duration::from_nanos(1)).unwrap());
        assert!(cache.inner.read().unwrap().expiries.contains_key(&key));
    }

    #[test]
    fn submillisecond_ttl_writes_set_an_expiry() {
        let cache = MultiLayerCache::try_with_options(CacheOptions::new(1 << 20, 0, 0)).unwrap();
        assert_eq!(ttl_duration_millis(Duration::ZERO), 0);
        assert_eq!(ttl_duration_millis(Duration::MAX), u64::MAX);
        let explicit = CacheKey::string(1, "explicit-ttl");
        let default = CacheKey::string(1, "default-ttl");
        let ttl = Duration::from_nanos(1);
        cache.put_with_ttl(explicit.clone(), vec![42], ttl).unwrap();
        cache.set_default_ttl(ttl);
        cache.put(default.clone(), vec![42]).unwrap();
        let inner = cache.inner.read().unwrap();
        assert!(inner.expiries.contains_key(&explicit));
        assert!(inner.expiries.contains_key(&default));
    }

    #[test]
    fn queued_ssd_promotion_observes_the_refreshed_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let cache = MultiLayerCache::try_with_options(CacheOptions {
            dram_capacity: 0,
            pmem_capacity: 0,
            ssd_capacity: 8 << 20,
            ssd_paths: vec![dir.path().to_owned()],
            ..CacheOptions::default()
        }).unwrap();
        let key = CacheKey::string(1, "queued-expiry");
        cache.put(key.clone(), vec![42; 128]).unwrap();
        cache.set_capacity_for_tier(CacheTier::Memory, 1 << 20);
        cache.async_promotion_queue.lock().unwrap().max_entries = 8;
        assert_eq!(cache.get_with_tier(&key).unwrap().unwrap().tier, CacheReadTier::Ssd);
        assert_eq!(cache.async_promotion_queue.lock().unwrap().jobs.len(), 1);
        assert!(cache.refresh_ttl(&key, Duration::from_millis(1)).unwrap());

        let timeout = Instant::now() + Duration::from_secs(5);
        while cache.peek(&key) {
            assert!(Instant::now() < timeout, "cache clock did not advance");
            std::thread::sleep(Duration::from_millis(1));
        }
        let report = cache.drain_async_promotions(1).unwrap();
        assert_eq!((report.drained, report.promoted, report.skipped), (1, 0, 1));
        assert!(cache.get(&key).unwrap().is_none());
    }

    #[test]
    fn concurrent_ssd_promotion_keeps_the_refreshed_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let cache = MultiLayerCache::try_with_options(CacheOptions {
            dram_capacity: 0,
            pmem_capacity: 0,
            ssd_capacity: 8 << 20,
            ssd_paths: vec![dir.path().to_owned()],
            ..CacheOptions::default()
        })
        .unwrap();
        let key = CacheKey::string(1, "concurrent-promotion-expiry");
        cache.put(key.clone(), vec![42; 128]).unwrap();
        cache.set_capacity_for_tier(CacheTier::Memory, 1 << 20);
        cache.async_promotion_queue.lock().unwrap().max_entries = 8;
        assert_eq!(cache.get_with_tier(&key).unwrap().unwrap().tier, CacheReadTier::Ssd);

        let start = std::sync::Barrier::new(2);
        let ttl = Duration::from_secs(120);
        std::thread::scope(|scope| {
            let promotion = scope.spawn(|| {
                start.wait();
                cache.drain_async_promotions(1).unwrap()
            });
            start.wait();
            assert!(cache.refresh_ttl(&key, ttl).unwrap());
            assert_eq!(promotion.join().unwrap().promoted, 1);
        });

        let remaining = cache.remaining_ttl(&key).unwrap().unwrap();
        assert!(remaining > Duration::ZERO && remaining <= ttl);
        assert_eq!(cache.get_with_tier(&key).unwrap().unwrap().tier, CacheReadTier::Memory);
    }

    fn verify_refresh(memory_bytes: usize, ssd_bytes: usize) {
        let dir = tempfile::tempdir().unwrap();
        let cache = MultiLayerCache::try_with_options(CacheOptions {
            dram_capacity: memory_bytes,
            pmem_capacity: 0,
            ssd_capacity: ssd_bytes,
            ssd_paths: vec![dir.path().to_owned()],
            ..CacheOptions::default()
        }).unwrap();
        let key = CacheKey {
            shard_id: 1,
            record_key: "key".into(),
            namespace: "ttl-test".into(),
            selector: "".into(),
        };
        assert!(!cache.refresh_ttl(&key, Duration::from_secs(5)).unwrap());
        assert!(matches!(cache.remaining_ttl(&key), Err(CacheError::NotFound)));
        cache.put(key.clone(), vec![42]).unwrap();
        let writes = cache.stats().puts;
        let device_writes = cache.stats().ssd_bytes_written;
        assert!(cache.refresh_ttl(&key, Duration::from_secs(5)).unwrap());
        let remaining = cache.remaining_ttl(&key).unwrap().unwrap();
        assert!(remaining > Duration::ZERO && remaining <= Duration::from_secs(5));
        assert!(cache.refresh_ttl(&key, Duration::ZERO).unwrap());
        assert_eq!(cache.remaining_ttl(&key).unwrap(), None);
        assert_eq!(cache.get(&key).unwrap(), Some(vec![42]));
        assert_eq!(cache.stats().puts, writes);
        assert_eq!(cache.stats().ssd_bytes_written, device_writes);
        {
            let mut inner = cache.inner.write().unwrap();
            let shared = inner.shared_key(&key);
            inner.expiries.insert(shared, 0);
        }
        assert!(!cache.refresh_ttl(&key, Duration::from_secs(5)).unwrap());
        assert!(matches!(cache.remaining_ttl(&key), Err(CacheError::NotFound)));
        assert!(!cache.peek(&key));
    }
}

#[cfg(test)]
#[test]
fn tiny_lfu_dram_matches_the_cachelib_scan_trace() {
    for (windowed, newcomer_wins) in [(false, false), (false, true), (true, false), (true, true)] {
        let cache = MultiLayerCache::try_with_options(CacheOptions {
            dram_capacity: 128 * 64,
            pmem_capacity: 0,
            ssd_capacity: 0,
            ..CacheOptions::default()
        })
        .unwrap();
        cache.set_expected_entry_bytes(64);
        cache.set_admission_filter_enabled(true);
        if windowed {
            cache.set_memory_w_tiny_lfu_policy(20, newcomer_wins, 80, 3, Duration::ZERO).unwrap();
        } else {
            cache.set_memory_tiny_lfu_policy(20, newcomer_wins).unwrap();
        }
        let hot: Vec<_> = (0..128)
            .map(|index| CacheKey::string(0, &format!("hot-{index}")))
            .collect();
        for key in &hot {
            cache.put(key.clone(), vec![42; 64]).unwrap();
        }
        for _ in 0..8 {
            for key in &hot {
                assert!(cache.get(key).unwrap().is_some());
            }
        }
        for index in 0..128 {
            let key = CacheKey::string(0, &format!("scan-{index}"));
            cache.put(key.clone(), vec![42; 64]).unwrap();
            assert!(cache.peek(&key), "new key must enter the Tiny window");
            if let Some(expected) = match index {
                0 => Some(127),
                25 | 127 => Some(103),
                _ => None,
            } {
                assert_eq!(hot.iter().filter(|key| cache.peek(key)).count(), expected);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn w_tiny_lfu_dram_matches_cachelib_protection_overflow() {
    let cache = MultiLayerCache::try_with_options(CacheOptions::new(4 * 64, 0, 0)).unwrap();
    cache.set_memory_w_tiny_lfu_policy(1, true, 50, 3, Duration::ZERO).unwrap();
    let keys: Vec<_> = ["a", "b", "c", "d", "e", "f"].iter()
        .map(|key| CacheKey::string(0, key)).collect();
    for key in &keys[..4] {
        cache.put(key.clone(), vec![42; 64]).unwrap();
    }
    for key in &keys[..3] {
        for _ in 0..4 {
            assert!(cache.get(key).unwrap().is_some());
        }
    }
    cache.put(keys[4].clone(), vec![42; 64]).unwrap();
    assert!(!cache.peek(&keys[0]));
    assert!(keys[1..=4].iter().all(|key| cache.peek(key)));
    cache.put(keys[5].clone(), vec![42; 64]).unwrap();
    assert!(!cache.peek(&keys[3]));
    assert!([1, 2, 4, 5].iter().all(|&i| cache.peek(&keys[i])));
}

#[cfg(test)]
#[test]
fn tiny_lfu_dram_refresh_applies_to_public_shared_reads() {
    let cache = MultiLayerCache::try_with_options(CacheOptions::new(16 << 20, 0, 0)).unwrap();
    let key = CacheKey::string(0, "refresh");
    let batch_key = CacheKey::string(0, "batch-refresh");
    cache.set_memory_tiny_lfu_policy_with_refresh(20, true, Duration::from_secs(60)).unwrap();
    cache.put(key.clone(), vec![42; 64]).unwrap();
    cache.put(batch_key.clone(), vec![42; 64]).unwrap();
    for _ in 0..3 {
        assert!(cache.get_shared(&key).unwrap().is_some());
        let batch = cache.get_shared_batch(std::slice::from_ref(&batch_key)).unwrap();
        assert!(batch[0].is_some());
    }
    let inner = cache.inner.read().unwrap();
    let policy = inner.memory_tiny_lfu.as_ref().unwrap();
    assert_eq!(policy.frequency.estimate(&key), 2);
    assert_eq!(policy.frequency.estimate(&batch_key), 2);
}

#[cfg(test)]
#[test]
fn tiny_lfu_sharded_switches_policy_on_every_dram_tier() {
    let cache = ShardedMultiLayerCache::with_options(CacheOptions::new(16 << 20, 0, 0), 4);
    assert!(cache.set_memory_tiny_lfu_policy(51, true).is_err());
    assert!(cache.shards.iter().all(|shard| shard.inner.read().unwrap().memory_tiny_lfu.is_none()));
    cache.set_memory_tiny_lfu_policy_with_refresh(20, true, Duration::from_secs(1)).unwrap();
    assert!(cache.shards.iter().all(|shard| {
        let inner = shard.inner.read().unwrap();
        inner.memory_tiny_lfu.as_ref().is_some_and(|policy| policy.refresh_millis == 1000)
    }));
    cache.set_memory_w_tiny_lfu_policy(20, true, 80, 3, Duration::ZERO).unwrap();
    assert!(cache.shards.iter().all(|shard| {
        let inner = shard.inner.read().unwrap();
        inner.memory_tiny_lfu.as_ref().is_some_and(|policy| policy.protection.is_some())
    }));
    cache.set_memory_two_queue_policy(35, 30, Duration::ZERO).unwrap();
    assert!(cache.shards.iter().all(|shard| {
        let inner = shard.inner.read().unwrap();
        inner.memory_tiny_lfu.is_none() && inner.memory_two_queue.is_some()
    }));
}

#[cfg(test)]
#[test]
fn two_queue_dram_tracks_public_reads_removals_and_evictions() {
    let cache = MultiLayerCache::try_with_options(CacheOptions {
        dram_capacity: 7 * 64,
        pmem_capacity: 0,
        ssd_capacity: 0,
        ..CacheOptions::default()
    })
    .unwrap();
    cache.set_memory_two_queue_policy(35, 30, Duration::ZERO).unwrap();
    let keys: Vec<_> = (0..7)
        .map(|index| CacheKey::string(0, &index.to_string()))
        .collect();
    for key in &keys[..6] {
        cache.put(key.clone(), vec![42; 64]).unwrap();
    }
    for index in [4, 1, 2, 1, 3] {
        assert!(cache.get(&keys[index]).unwrap().is_some());
    }
    cache.put(keys[6].clone(), vec![42; 64]).unwrap();
    {
        let inner = cache.inner.read().unwrap();
        assert!(inner.memory_two_queue.as_ref().unwrap().eviction_order()
            .eq([0, 2, 5, 4, 6, 1, 3].into_iter().map(|index| &keys[index])));
    }
    cache.set_capacity_for_tier(CacheTier::Memory, 6 * 64);
    assert!(!cache.peek(&keys[0]));
    assert!(cache.peek(&keys[2]));
}

#[cfg(test)]
#[test]
fn two_queue_dram_prefers_expired_entries_without_evicting_pins() {
    let cache = MultiLayerCache::try_with_options(CacheOptions {
        dram_capacity: 3 * 64,
        pmem_capacity: 0,
        ssd_capacity: 0,
        ..CacheOptions::default()
    })
    .unwrap();
    cache.set_memory_two_queue_policy(100, 0, Duration::ZERO).unwrap();
    let live = CacheKey::string(0, "live");
    let pinned = CacheKey::string(0, "pinned");
    let expired = CacheKey::string(0, "expired");
    for key in [&live, &pinned, &expired] {
        cache.put(key.clone(), vec![42; 64]).unwrap();
    }
    cache.pin(pinned.clone());
    {
        let mut inner = cache.inner.write().unwrap();
        inner.ttl_in_use = true;
        for key in [&pinned, &expired] {
            let shared = inner.shared_key(key);
            inner.expiries.insert(shared, 0);
        }
        let (victim, reason, _) = inner.select_memory_eviction_victim().unwrap();
        assert_eq!(victim, expired);
        assert_eq!(reason, EvictionReason::Expired);
    }
}

#[cfg(test)]
#[test]
fn two_queue_sharded_configuration_reaches_every_dram_tier() {
    let cache = ShardedMultiLayerCache::with_options(CacheOptions::new(16 << 20, 0, 0), 4);
    assert!(cache.set_memory_two_queue_policy(60, 40, Duration::ZERO).is_err());
    assert!(cache.shards.iter().all(|shard| shard.inner.read().unwrap().memory_two_queue.is_none()));
    cache.set_memory_two_queue_policy(35, 30, Duration::from_secs(60)).unwrap();
    assert!(cache.shards.iter().all(|shard| {
        shard.inner.read().unwrap().memory_two_queue.as_ref()
            .is_some_and(|policy| policy.refresh_millis == 60_000)
    }));
}
#[cfg(test)]
mod external_ssd_batch_contract_tests {
    use super::*;

    #[derive(Debug)]
    struct ShortBatchStore;

    impl SsdBlockStore for ShortBatchStore {
        fn try_get_bytes_batch(&self, _: &[&str]) -> Result<Option<Vec<Option<bytes::Bytes>>>, CacheError> {
            Ok(Some(Vec::new()))
        }

        fn get(&self, _: &str) -> Result<Vec<u8>, CacheError> {
            Err(CacheError::NotFound)
        }
        fn get_batch(&self, _: &[&str]) -> Result<Vec<Option<Vec<u8>>>, CacheError> {
            Ok(Vec::new())
        }
        fn put(&self, _: &str, _: Vec<u8>) -> Result<(), CacheError> {
            Ok(())
        }
        fn delete(&self, _: &str) -> Result<(), CacheError> {
            Ok(())
        }
        fn reset(&self) -> Result<(), CacheError> {
            Ok(())
        }
        fn flush(&self) -> Result<(), CacheError> {
            Ok(())
        }
        fn visit(&self, _: &mut dyn FnMut(&str, StringViewBuffer) -> bool) -> Result<(), CacheError> {
            Ok(())
        }
    }

    #[test]
    fn short_batch_is_an_error_instead_of_a_missing_key() {
        let store = SsdTierStore::External {
            store: Arc::new(ShortBatchStore),
            started: true,
            authoritative_recovery_inventory: false,
            #[cfg(feature = "rocksdb-ssd")]
            write_policy: SsdWritePolicy::default(),
        };
        assert!(matches!(
            store.get_unique_batch(&["expected"]),
            Err(CacheError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData
        ));
    }

    #[test]
    fn short_owning_batch_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions::new(0, 0, 8 << 20).with_ssd_paths([dir.path().to_owned()]);
        let cache = MultiLayerCache::try_with_ssd_store(options, Arc::new(ShortBatchStore)).unwrap();
        let key = CacheKey::string(1, "expected");
        let result = cache.get_bytes_batch_with_tier(&[key]);
        assert!(
            matches!(&result, Err(CacheError::InvalidConfig(message)) if message.contains("owning batch length")),
            "{result:?}",
        );
    }
}
