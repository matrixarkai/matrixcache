// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

/// Slot sizes for a 4 MiB slab arena with 8-byte alignment.
#[derive(Debug, Clone)]
pub struct SlabSizeClasses {
    sizes: Vec<usize>,
}

impl SlabSizeClasses {
    pub const SLAB_BYTES: usize = 4 * 1024 * 1024;
    const ALIGNMENT: usize = 8;

    /// Generate increasing slot sizes. When `reduce_fragmentation` is enabled,
    /// maximize each slot without reducing the slab's slot count.
    pub fn generate(
        min: usize,
        max: usize,
        growth: f64,
        reduce_fragmentation: bool,
    ) -> Result<Self, CacheError> {
        if min < 64
            || min > max
            || max > Self::SLAB_BYTES
            || !min.is_multiple_of(Self::ALIGNMENT)
            || !growth.is_finite()
            || growth <= 1.0
        {
            return Err(CacheError::InvalidConfig(
                "invalid slab size classes".into(),
            ));
        }
        let mut sizes = Vec::new();
        let mut size = min;
        while size < max && Self::SLAB_BYTES / size > 1 {
            sizes.push(size);
            let slots = Self::SLAB_BYTES / size;
            loop {
                let grown = ((size as f64 * growth) as usize).min(Self::SLAB_BYTES);
                let next = Self::align_up(grown);
                if next <= size {
                    return Err(CacheError::InvalidConfig(
                        "slab class growth does not advance".into(),
                    ));
                }
                size = next;
                let next_slots = Self::SLAB_BYTES / size;
                if !reduce_fragmentation || next_slots != slots {
                    if reduce_fragmentation {
                        let largest = Self::SLAB_BYTES / next_slots;
                        size = largest - largest % Self::ALIGNMENT;
                    }
                    break;
                }
            }
        }
        sizes.push(Self::align_up(max));
        Ok(Self { sizes })
    }

    fn align_up(bytes: usize) -> usize {
        bytes.div_ceil(Self::ALIGNMENT) * Self::ALIGNMENT
    }

    /// Select the smallest slot that holds the complete item allocation.
    pub fn slot_size(&self, required_bytes: usize) -> Option<usize> {
        if required_bytes == 0 {
            return None;
        }
        self.sizes
            .get(self.sizes.partition_point(|&size| size < required_bytes))
            .copied()
    }
}

#[cfg(test)]
#[test]
fn slab_size_classes_match_reference_slots_and_reject_stalled_growth() {
    let classes = SlabSizeClasses::generate(72, SlabSizeClasses::SLAB_BYTES, 1.25, false).unwrap();
    // Complete tables emitted by the pinned C++ allocator for these settings.
    assert_eq!(
        classes.sizes,
        [
            72, 96, 120, 152, 192, 240, 304, 384, 480, 600, 752, 944, 1184, 1480, 1856, 2320, 2904,
            3632, 4544, 5680, 7104, 8880, 11104, 13880, 17352, 21696, 27120, 33904, 42384, 52984,
            66232, 82792, 103496, 129376, 161720, 202152, 252696, 315872, 394840, 493552, 616944,
            771184, 963984, 1204984, 1506232, 1882792, 4194304,
        ]
    );
    let reduced = SlabSizeClasses::generate(72, SlabSizeClasses::SLAB_BYTES, 1.25, true).unwrap();
    assert_eq!(
        reduced.sizes,
        [
            72, 96, 120, 152, 192, 240, 304, 384, 480, 600, 752, 944, 1184, 1480, 1856, 2320, 2904,
            3632, 4544, 5680, 7104, 8880, 11120, 13928, 17472, 21840, 27408, 34376, 43240, 54464,
            68752, 87376, 110376, 139808, 174760, 220752, 279616, 349520, 466032, 599184, 838856,
            1048576, 1398096, 2097152, 4194304,
        ]
    );
    for (required, expected) in [(104, 120), (128, 152), (224, 240), (4160, 4544)] {
        assert_eq!(classes.slot_size(required), Some(expected));
    }
    assert_eq!(classes.slot_size(SlabSizeClasses::SLAB_BYTES + 1), None);
    assert!(SlabSizeClasses::generate(72, 1024, 1.001, false).is_err());
}
