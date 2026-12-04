// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

/// Shared physical slabs with separately tracked pool targets and assignments.
pub struct SlabArena {
    state: Arc<Mutex<SlabArenaState>>,
}

impl std::fmt::Debug for SlabArena {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SlabArena").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct SlabArenaState {
    unreserved: usize,
    slab_limit: usize,
    pools: Vec<SlabPoolState>,
    slabs: Vec<AllocationSlab>,
    available: BTreeMap<(usize, usize), std::collections::BTreeSet<usize>>,
}

struct SlabPoolState {
    name: String,
    classes: SlabSizeClasses,
    target_bytes: usize,
    assigned_slabs: usize,
    class_rebalance_policy: SlabClassRebalancePolicy,
}

/// How a pool selects a donor class when an allocation cannot claim a slab.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SlabClassRebalancePolicy {
    #[default]
    Disabled,
    /// Drain the least occupied slab from any sibling class.
    LeastOccupied,
    /// Drain from the class with the most free slot bytes, provided it can
    /// spare a full slab of slots and retain at least one assigned slab.
    FreeCapacity,
}

struct AllocationSlab {
    pool: usize,
    draining: bool,
    reclassify_to: Option<usize>,
    slot_bytes: usize,
    unallocated: bytes::BytesMut,
    next_slot: usize,
    free: Vec<(usize, bytes::BytesMut)>,
    requested_bytes: usize,
    payload_bytes: usize,
}

impl AllocationSlab {
    fn is_available(&self) -> bool {
        !self.draining && self.reclassify_to.is_none()
            && (!self.free.is_empty() || self.unallocated.len() >= self.slot_bytes)
    }

    fn is_empty(&self) -> bool {
        self.next_slot == self.free.len()
    }

    fn reset(&mut self, pool: usize, slot_bytes: usize) {
        debug_assert!(self.is_empty());
        debug_assert_eq!((self.requested_bytes, self.payload_bytes), (0, 0));
        if !self.free.is_empty() {
            let mut free = std::mem::take(&mut self.free);
            free.sort_unstable_by_key(|(index, _)| *index);
            let mut released = free.into_iter().map(|(_, bytes)| bytes);
            let mut whole = released.next().expect("nonempty free list");
            for slot in released {
                assert!(
                    whole.try_unsplit(slot).is_ok(),
                    "slab slots must be adjacent"
                );
            }
            assert!(
                whole
                    .try_unsplit(std::mem::take(&mut self.unallocated))
                    .is_ok(),
                "slab tail must follow its slots"
            );
            self.unallocated = whole;
        }
        self.pool = pool;
        self.draining = false;
        self.reclassify_to = None;
        self.slot_bytes = slot_bytes;
        self.next_slot = 0;
    }
}

/// Occupancy for one size class, excluding allocator metadata.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SlabClassStats {
    pub assigned_slabs: usize,
    pub live_slots: usize,
    pub live_slot_bytes: usize,
    pub requested_bytes: usize,
    pub payload_bytes: usize,
}

/// Pool target and physical occupancy at one instant.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SlabPoolStats {
    pub target_bytes: usize,
    pub assigned_bytes: usize,
    /// Class occupancy keyed by slot size, in bytes.
    pub classes: BTreeMap<usize, SlabClassStats>,
}

/// Reference-counted lifetime for an immutable payload in an allocation slot.
#[derive(Clone)]
pub struct SlabAllocation(Arc<SlabSlot>);

/// A parent and its attached slots from one slab pool.
///
/// Child views are newest-first. Borrowing a view prevents mutation until the
/// view is released, and detached child handles retain their own slots.
pub struct SlabAllocationChain {
    arena: SlabArena,
    pool: usize,
    parent: SlabAllocation,
    children: smallvec::SmallVec<[SlabAllocation; 4]>,
}

/// An unattached child allocated for a particular slab chain.
pub struct SlabChainChild {
    parent: std::sync::Weak<SlabSlot>,
    allocation: SlabAllocation,
}

const SLAB_CHAIN_CHECKPOINT_MAGIC: &[u8; 8] = b"MXCHAIN1";

fn parse_slab_chain_checkpoint(checkpoint: &[u8]) -> Result<(u64, &[u8]), CacheError> {
    let invalid = || CacheError::CorruptBlock("invalid slab chain checkpoint".into());
    let Some((body, checksum)) = checkpoint.len().checked_sub(4).and_then(|end| checkpoint.split_at_checked(end)) else {
        return Err(invalid());
    };
    if body.len() < 24 || !body.starts_with(SLAB_CHAIN_CHECKPOINT_MAGIC)
        || crc32c::crc32c(body) != u32::from_le_bytes(checksum.try_into().unwrap())
    {
        return Err(invalid());
    }
    let deadline = u64::from_le_bytes(body[8..16].try_into().unwrap());
    Ok((deadline, &body[16..]))
}

/// An atomic child edit for a keyed DRAM chain.
pub enum SlabChainEdit<'a> {
    Push { required_bytes: usize, payload: &'a [u8] },
    Pop,
    /// Positions are counted from the newest child.
    Replace { position: usize, required_bytes: usize, payload: &'a [u8] },
}

impl SlabChainChild {
    pub fn into_allocation(self) -> SlabAllocation {
        self.allocation
    }
}

impl SlabAllocationChain {
    fn checkpoint(&self, deadline: Option<u64>) -> Result<Vec<u8>, CacheError> {
        let slots = std::iter::once(&self.parent).chain(&self.children);
        let bytes = slots.clone().try_fold(20usize, |size, slot| {
            size.checked_add(8)?.checked_add(slot.as_slice().len())
        }).ok_or(CacheError::CapacityExceeded)?;
        let mut output = Vec::new();
        output.try_reserve_exact(bytes).map_err(|_| CacheError::CapacityExceeded)?;
        output.extend_from_slice(SLAB_CHAIN_CHECKPOINT_MAGIC);
        output.extend_from_slice(&deadline.unwrap_or(0).to_le_bytes());
        for slot in slots {
            let requested = slot.0.allocation.requested_bytes as u32;
            let payload = slot.as_slice();
            output.extend_from_slice(&requested.to_le_bytes());
            output.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            output.extend_from_slice(payload);
        }
        output.extend_from_slice(&crc32c::crc32c(&output).to_le_bytes());
        Ok(output)
    }

    fn edited(&self, edit: SlabChainEdit<'_>) -> Result<(Self, Option<SlabAllocation>), CacheError> {
        let mut next = Self {
            arena: SlabArena { state: Arc::clone(&self.arena.state) },
            pool: self.pool,
            parent: self.parent.clone(),
            children: self.children.clone(),
        };
        let detached = match edit {
            SlabChainEdit::Push { required_bytes, payload } => {
                let child = next.allocate_child(required_bytes, payload)?;
                next.push(child)?;
                None
            }
            SlabChainEdit::Pop => Some(next.pop().ok_or(CacheError::NotFound)?),
            SlabChainEdit::Replace { position, required_bytes, payload } => {
                let child = next.allocate_child(required_bytes, payload)?;
                Some(next.replace(position, child)?)
            }
        };
        Ok((next, detached.map(SlabChainChild::into_allocation)))
    }

    pub fn parent(&self) -> &SlabAllocation {
        &self.parent
    }

    pub fn allocate_child(&self, required_bytes: usize, payload: &[u8]) -> Result<SlabChainChild, CacheError> {
        let allocation = self.arena.allocate(self.pool, required_bytes, payload)?;
        Ok(self.detached_child(allocation))
    }

    pub fn push(&mut self, child: SlabChainChild) -> Result<(), CacheError> {
        self.check_parent(&child)?;
        self.children.push(child.allocation);
        Ok(())
    }

    pub fn pop(&mut self) -> Option<SlabChainChild> {
        let allocation = self.children.pop()?;
        Some(self.detached_child(allocation))
    }

    /// Replace the child at a newest-first position without changing the chain order.
    pub fn replace(&mut self, position: usize, child: SlabChainChild) -> Result<SlabChainChild, CacheError> {
        self.check_parent(&child)?;
        let slot = self.children.iter_mut().rev().nth(position).ok_or(CacheError::NotFound)?;
        let old = std::mem::replace(slot, child.allocation);
        Ok(self.detached_child(old))
    }

    pub fn children(&self) -> impl ExactSizeIterator<Item = &SlabAllocation> + '_ {
        self.children.iter().rev()
    }

    pub fn total_slot_bytes(&self) -> usize {
        self.parent.slot_bytes() + self.children.iter().map(SlabAllocation::slot_bytes).sum::<usize>()
    }

    fn detached_child(&self, allocation: SlabAllocation) -> SlabChainChild {
        SlabChainChild { parent: Arc::downgrade(&self.parent.0), allocation }
    }

    fn check_parent(&self, child: &SlabChainChild) -> Result<(), CacheError> {
        if !std::ptr::eq(child.parent.as_ptr(), Arc::as_ptr(&self.parent.0)) {
            return Err(CacheError::InvalidConfig("child belongs to a different slab chain".into()));
        }
        Ok(())
    }
}

impl AsRef<[u8]> for SlabAllocationChain {
    fn as_ref(&self) -> &[u8] {
        self.parent.as_slice()
    }
}

struct SlabSlot {
    state: Arc<Mutex<SlabArenaState>>,
    allocation: OwnedSlabSlot,
}

struct OwnedSlabSlot {
    slab: usize,
    slot: usize,
    bytes: bytes::BytesMut,
    slot_bytes: usize,
    requested_bytes: usize,
    payload_bytes: usize,
}

impl SlabAllocation {
    fn slab_index(&self) -> usize {
        self.0.allocation.slab
    }

    fn belongs_to(&self, arena: &SlabArena) -> bool {
        Arc::ptr_eq(&self.0.state, &arena.state)
    }

    pub(crate) fn is_on_draining_slab(&self) -> bool {
        let state = self.0.state.lock().expect("slab arena lock poisoned");
        let slab = &state.slabs[self.0.allocation.slab];
        slab.draining || slab.reclassify_to.is_some()
    }

    pub fn slot_bytes(&self) -> usize {
        self.0.allocation.slot_bytes
    }

    pub fn copy_payload(&self) -> Vec<u8> {
        self.as_slice().to_vec()
    }

    /// Borrow the immutable payload while this handle keeps the slot live.
    pub fn as_slice(&self) -> &[u8] {
        &self.0.allocation.bytes[..self.0.allocation.payload_bytes]
    }

    /// Transfer the allocation to a shareable byte buffer without copying its payload.
    /// The slot returns to the arena when the final buffer or slice is dropped.
    pub fn into_bytes(self) -> bytes::Bytes {
        bytes::Bytes::from_owner(self)
    }

    /// Copy the payload into caller-owned memory without allocating a buffer.
    pub fn copy_payload_into(&self, output: &mut [u8]) -> Result<usize, CacheError> {
        let payload = self.as_slice();
        let destination = output
            .get_mut(..payload.len())
            .ok_or(CacheError::CapacityExceeded)?;
        destination.copy_from_slice(payload);
        Ok(payload.len())
    }
}

impl AsRef<[u8]> for SlabAllocation {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl Drop for SlabSlot {
    fn drop(&mut self) {
        let mut state = self.state.lock().expect("slab arena lock poisoned");
        state.release(&mut self.allocation);
    }
}

impl SlabArena {
    fn restore_chain_checkpoint(&self, pool: usize, mut records: &[u8]) -> Result<SlabAllocationChain, CacheError> {
        fn take_record<'a>(input: &mut &'a [u8]) -> Result<(usize, &'a [u8]), CacheError> {
            let invalid = || CacheError::CorruptBlock("invalid slab chain record".into());
            let (header, rest) = input.split_at_checked(8).ok_or_else(invalid)?;
            let requested = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
            let length = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
            if requested < length || requested > SlabSizeClasses::SLAB_BYTES {
                return Err(invalid());
            }
            let (payload, tail) = rest.split_at_checked(length).ok_or_else(invalid)?;
            *input = tail;
            Ok((requested, payload))
        }
        let (requested, payload) = take_record(&mut records)?;
        let mut chain = self.allocate_chain(pool, requested, payload)?;
        // The checkpoint stores children oldest-first so each push restores the same order.
        while !records.is_empty() {
            let (requested, payload) = take_record(&mut records)?;
            let child = chain.allocate_child(requested, payload)?;
            chain.push(child)?;
        }
        Ok(chain)
    }

    fn draining_slab_indices(&self) -> Vec<usize> {
        self.state.lock().expect("slab arena lock poisoned")
            .slabs.iter().enumerate()
            .filter_map(|(index, slab)| (slab.draining || slab.reclassify_to.is_some()).then_some(index))
            .collect()
    }

    fn has_draining_slabs(&self) -> bool {
        self.state.lock().expect("slab arena lock poisoned")
            .slabs.iter().any(|slab| slab.draining || slab.reclassify_to.is_some())
    }

    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(SlabArenaState::new(capacity_bytes))),
        }
    }

    pub fn add_pool(
        &self,
        name: &str,
        target_bytes: usize,
        classes: SlabSizeClasses,
    ) -> Result<usize, CacheError> {
        self.state
            .lock()
            .expect("slab arena lock poisoned")
            .add_pool(name, target_bytes, classes)
    }

    pub fn pool_id(&self, name: &str) -> Option<usize> {
        self.state
            .lock()
            .expect("slab arena lock poisoned")
            .pools
            .iter()
            .position(|pool| pool.name == name)
    }

    /// Change both targets under one lock. Assignment can change later under pressure.
    pub fn transfer(
        &self,
        donor: usize,
        receiver: usize,
        bytes: usize,
    ) -> Result<bool, CacheError> {
        let mut state = self.state.lock().expect("slab arena lock poisoned");
        let donor_bytes = state
            .pools
            .get(donor)
            .ok_or(CacheError::NotFound)?
            .target_bytes;
        let receiver_bytes = state
            .pools
            .get(receiver)
            .ok_or(CacheError::NotFound)?
            .target_bytes;
        if bytes > donor_bytes {
            return Ok(false);
        }
        if donor != receiver && bytes != 0 {
            state.pools[donor].target_bytes = donor_bytes - bytes;
            state.pools[receiver].target_bytes = receiver_bytes + bytes;
            state.update_draining_slabs(donor);
            state.update_draining_slabs(receiver);
        }
        Ok(true)
    }

    /// Return the configured byte target and the number of physically assigned slabs.
    pub fn pool_usage(&self, pool: usize) -> Option<(usize, usize)> {
        let state = self.state.lock().expect("slab arena lock poisoned");
        state
            .pools
            .get(pool)
            .map(|pool| (pool.target_bytes, pool.assigned_slabs))
    }

    /// Snapshot slab ownership and class occupancy. Cloned handles count once.
    pub fn pool_stats(&self, pool: usize) -> Option<SlabPoolStats> {
        self.state
            .lock()
            .expect("slab arena lock poisoned")
            .pool_stats(pool)
    }

    /// On size-class exhaustion, drain a slab from another class in this pool.
    /// Each pool keeps one pending move. The failed allocation can be retried
    /// after the slab's handles are released. Disabling cancels a pending move.
    pub fn set_pool_class_rebalancing(&self, pool: usize, enabled: bool) -> Result<(), CacheError> {
        let policy = if enabled {
            SlabClassRebalancePolicy::LeastOccupied
        } else {
            SlabClassRebalancePolicy::Disabled
        };
        self.set_pool_class_rebalance_policy(pool, policy)
    }

    /// Change the donor policy and cancel a pending reassignment selected under the old policy.
    pub fn set_pool_class_rebalance_policy(
        &self,
        pool: usize,
        policy: SlabClassRebalancePolicy,
    ) -> Result<(), CacheError> {
        let mut state = self.state.lock().expect("slab arena lock poisoned");
        let pool_state = state.pools.get_mut(pool).ok_or(CacheError::NotFound)?;
        if pool_state.class_rebalance_policy != policy {
            pool_state.class_rebalance_policy = policy;
            state.cancel_class_rebalance(pool);
        }
        Ok(())
    }

    pub fn allocate(
        &self,
        pool: usize,
        required_bytes: usize,
        payload: &[u8],
    ) -> Result<SlabAllocation, CacheError> {
        let mut allocation = self
            .state
            .lock()
            .expect("slab arena lock poisoned")
            .reserve(pool, required_bytes, payload.len())?;
        allocation.bytes[..payload.len()].copy_from_slice(payload);
        Ok(SlabAllocation(Arc::new(SlabSlot {
            state: Arc::clone(&self.state),
            allocation,
        })))
    }

    /// Allocate the parent slot of a new chain.
    pub fn allocate_chain(
        &self, pool: usize, required_bytes: usize, payload: &[u8],
    ) -> Result<SlabAllocationChain, CacheError> {
        let parent = self.allocate(pool, required_bytes, payload)?;
        Ok(SlabAllocationChain {
            arena: SlabArena { state: Arc::clone(&self.state) },
            pool,
            parent,
            children: smallvec::SmallVec::new(),
        })
    }
}

impl SlabArenaState {
    fn refresh_available(&mut self, index: usize) {
        let slab = &self.slabs[index];
        let key = (slab.pool, slab.slot_bytes);
        if slab.is_available() {
            self.available.entry(key).or_default().insert(index);
        } else {
            self.remove_available(key, index);
        }
    }

    fn remove_available(&mut self, key: (usize, usize), index: usize) {
        if let std::collections::btree_map::Entry::Occupied(mut entry) = self.available.entry(key) {
            entry.get_mut().remove(&index);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }

    fn cancel_class_rebalance(&mut self, pool: usize) {
        for index in 0..self.slabs.len() {
            let slab = &mut self.slabs[index];
            if slab.pool == pool && slab.reclassify_to.take().is_some() {
                self.refresh_available(index);
            }
        }
    }

    fn request_class_rebalance(&mut self, pool: usize, slot_bytes: usize) {
        let owner = &self.pools[pool];
        if owner.class_rebalance_policy == SlabClassRebalancePolicy::Disabled
            || owner.assigned_slabs > owner.target_bytes / SlabSizeClasses::SLAB_BYTES
            || self.slabs.iter().any(|slab| slab.pool == pool && slab.reclassify_to.is_some())
        {
            return;
        }
        let candidates = self.slabs.iter().enumerate()
            .filter(|(_, slab)| slab.pool == pool && slab.slot_bytes != slot_bytes && !slab.draining);
        let donor_class = if owner.class_rebalance_policy == SlabClassRebalancePolicy::FreeCapacity {
            let mut classes = SmallVec::<[(usize, usize, usize); 8]>::new();
            for (_, slab) in candidates.clone() {
                let index = match classes.binary_search_by_key(&slab.slot_bytes, |class| class.0) {
                    Ok(index) => index,
                    Err(index) => {
                        classes.insert(index, (slab.slot_bytes, 0, 0));
                        index
                    }
                };
                let (_, assigned, free_slots) = &mut classes[index];
                *assigned += 1;
                let slots = SlabSizeClasses::SLAB_BYTES / slab.slot_bytes;
                *free_slots += slots - slab.next_slot + slab.free.len();
            }
            let Some((size, _, _)) = classes.into_iter()
                .filter(|(size, assigned, free_slots)| {
                    *assigned > 1 && *free_slots >= SlabSizeClasses::SLAB_BYTES / size
                })
                .max_by_key(|(size, _, free_slots)| size * free_slots)
            else {
                return;
            };
            Some(size)
        } else {
            None
        };
        if let Some((index, _)) = candidates
            .filter(|(_, slab)| donor_class.is_none_or(|size| slab.slot_bytes == size))
            .min_by_key(|(_, slab)| (slab.next_slot - slab.free.len()) * slab.slot_bytes)
        {
            self.slabs[index].reclassify_to = Some(slot_bytes);
            self.refresh_available(index);
        }
    }

    fn update_draining_slabs(&mut self, pool: usize) {
        let owner = &self.pools[pool];
        let to_drain = owner.assigned_slabs
            .saturating_sub(owner.target_bytes / SlabSizeClasses::SLAB_BYTES);
        if to_drain != 0 {
            self.cancel_class_rebalance(pool);
        }
        let mut candidates = self.slabs.iter().enumerate()
            .filter(|(_, slab)| slab.pool == pool)
            .map(|(index, slab)| {
                let live_bytes = (slab.next_slot - slab.free.len()) * slab.slot_bytes;
                (live_bytes != 0, !slab.draining, live_bytes, index)
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable();
        for (rank, (_, _, _, index)) in candidates.into_iter().enumerate() {
            let draining = rank < to_drain;
            if self.slabs[index].draining != draining {
                self.slabs[index].draining = draining;
                self.refresh_available(index);
            }
        }
    }

    fn pool_stats(&self, pool: usize) -> Option<SlabPoolStats> {
        let target = self.pools.get(pool)?;
        let mut stats = SlabPoolStats {
            target_bytes: target.target_bytes,
            assigned_bytes: target.assigned_slabs * SlabSizeClasses::SLAB_BYTES,
            ..SlabPoolStats::default()
        };
        for slab in self.slabs.iter().filter(|slab| slab.pool == pool) {
            let class = stats.classes.entry(slab.slot_bytes).or_default();
            let slots = slab.next_slot - slab.free.len();
            class.assigned_slabs += 1;
            class.live_slots += slots;
            class.live_slot_bytes += slots * slab.slot_bytes;
            class.requested_bytes += slab.requested_bytes;
            class.payload_bytes += slab.payload_bytes;
        }
        Some(stats)
    }

    fn new(capacity_bytes: usize) -> Self {
        let slab_limit = capacity_bytes / SlabSizeClasses::SLAB_BYTES;
        Self {
            unreserved: slab_limit * SlabSizeClasses::SLAB_BYTES,
            slab_limit,
            ..Self::default()
        }
    }

    fn add_pool(
        &mut self,
        name: &str,
        target_bytes: usize,
        classes: SlabSizeClasses,
    ) -> Result<usize, CacheError> {
        if name.is_empty() || self.pools.iter().any(|pool| pool.name == name) {
            return Err(CacheError::InvalidConfig(
                "slab pool name must be nonempty and unique".into(),
            ));
        }
        self.unreserved = self
            .unreserved
            .checked_sub(target_bytes)
            .ok_or(CacheError::CapacityExceeded)?;
        let pool = self.pools.len();
        self.pools.push(SlabPoolState {
            name: name.to_owned(),
            classes,
            target_bytes,
            assigned_slabs: 0,
            class_rebalance_policy: SlabClassRebalancePolicy::Disabled,
        });
        Ok(pool)
    }

    fn reserve(
        &mut self,
        pool: usize,
        required_bytes: usize,
        payload_bytes: usize,
    ) -> Result<OwnedSlabSlot, CacheError> {
        let target = self.pools.get(pool).ok_or(CacheError::NotFound)?;
        let requested_bytes = required_bytes.max(payload_bytes);
        let slot_bytes = target
            .classes
            .slot_size(requested_bytes)
            .ok_or(CacheError::CapacityExceeded)?;
        let reusable = self.available.get(&(pool, slot_bytes))
            .and_then(|slabs| slabs.first().copied());
        let slab_id = if let Some(slab) = reusable {
            slab
        } else if let Some(empty) = self
            .slabs
            .iter()
            .position(|slab| slab.pool == pool && !slab.draining && slab.is_empty()
                && slab.reclassify_to.is_none_or(|target| target == slot_bytes))
        {
            self.remove_available((pool, self.slabs[empty].slot_bytes), empty);
            self.slabs[empty].reset(pool, slot_bytes);
            empty
        } else {
            if target.assigned_slabs >= target.target_bytes / SlabSizeClasses::SLAB_BYTES {
                self.request_class_rebalance(pool, slot_bytes);
                return Err(CacheError::CapacityExceeded);
            }
            let slab_id = match self.claim_slab(pool, slot_bytes) {
                Ok(slab) => slab,
                Err(error) => {
                    self.request_class_rebalance(pool, slot_bytes);
                    return Err(error);
                }
            };
            self.pools[pool].assigned_slabs += 1;
            slab_id
        };
        let slab = &mut self.slabs[slab_id];
        let (slot, bytes) = slab.free.pop().unwrap_or_else(|| {
            let slot = slab.next_slot;
            slab.next_slot += 1;
            (slot, slab.unallocated.split_to(slot_bytes))
        });
        slab.requested_bytes += requested_bytes;
        slab.payload_bytes += payload_bytes;
        if reusable.is_some() != slab.is_available() {
            self.refresh_available(slab_id);
        }
        Ok(OwnedSlabSlot {
            slab: slab_id,
            slot,
            bytes,
            slot_bytes,
            requested_bytes,
            payload_bytes,
        })
    }

    fn release(&mut self, slot: &mut OwnedSlabSlot) {
        let bytes = std::mem::take(&mut slot.bytes);
        let slab = &mut self.slabs[slot.slab];
        let was_available = slab.is_available();
        slab.requested_bytes -= slot.requested_bytes;
        slab.payload_bytes -= slot.payload_bytes;
        slab.free.push((slot.slot, bytes));
        if !was_available && slab.is_available() {
            self.refresh_available(slot.slab);
        }
    }

    fn set_payload_len(&mut self, slot: &mut OwnedSlabSlot, payload_len: usize) {
        let slab = &mut self.slabs[slot.slab];
        slab.payload_bytes = slab.payload_bytes - slot.payload_bytes + payload_len;
        slot.payload_bytes = payload_len;
    }

    fn claim_slab(&mut self, pool: usize, slot_bytes: usize) -> Result<usize, CacheError> {
        if self.slabs.len() < self.slab_limit {
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(SlabSizeClasses::SLAB_BYTES)
                .map_err(|_| CacheError::CapacityExceeded)?;
            bytes.resize(SlabSizeClasses::SLAB_BYTES, 0);
            let unallocated = bytes::Bytes::from(bytes)
                .try_into_mut()
                .expect("new slab backing is uniquely owned");
            let slab = self.slabs.len();
            self.slabs.push(AllocationSlab {
                pool,
                draining: false,
                reclassify_to: None,
                slot_bytes,
                unallocated,
                next_slot: 0,
                free: Vec::new(),
                requested_bytes: 0,
                payload_bytes: 0,
            });
            return Ok(slab);
        }
        let slab = self.slabs.iter().position(|slab| slab.draining && slab.is_empty())
            .ok_or(CacheError::CapacityExceeded)?;
        let released = &mut self.slabs[slab];
        self.pools[released.pool].assigned_slabs -= 1;
        released.reset(pool, slot_bytes);
        Ok(slab)
    }
}

#[cfg(test)]
#[test]
fn slab_chain_retains_order_and_detached_slots() {
    let capacity = SlabSizeClasses::SLAB_BYTES;
    let arena = SlabArena::new(capacity);
    let classes = SlabSizeClasses::from_sizes([72]).unwrap();
    let pool = arena.add_pool("chains", capacity, classes).unwrap();
    let mut chain = arena.allocate_chain(pool, 64, b"parent").unwrap();
    for marker in 1..=5 {
        let child = chain.allocate_child(64 + usize::from(marker), &[marker]).unwrap();
        chain.push(child).unwrap();
    }
    let contents = |chain: &SlabAllocationChain| {
        chain.children().map(|child| child.as_slice()[0]).collect::<Vec<_>>()
    };
    assert_eq!(chain.parent().as_slice(), b"parent");
    assert_eq!(contents(&chain), [5, 4, 3, 2, 1]);
    assert_eq!(chain.total_slot_bytes(), 6 * 72);
    let replacement = chain.allocate_child(72, &[9]).unwrap();
    let displaced = chain.replace(1, replacement).unwrap().into_allocation();
    assert_eq!(displaced.as_slice(), &[4]);
    assert_eq!(contents(&chain), [5, 9, 3, 2, 1]);
    drop(displaced);

    let pointer = chain.children().next().unwrap().as_slice().as_ptr();
    let detached = chain.pop().unwrap().into_allocation().into_bytes();
    assert_eq!(detached.as_ptr(), pointer);
    assert_eq!(contents(&chain), [9, 3, 2, 1]);
    drop(chain);
    assert_eq!(&detached[..], &[5]);
    assert_eq!(arena.pool_stats(pool).unwrap().classes[&72].live_slots, 1);
    drop(detached);
    assert_eq!(arena.pool_stats(pool).unwrap().classes[&72].live_slots, 0);
}

#[cfg(test)]
#[test]
fn slab_chain_rejects_children_allocated_for_another_parent() {
    let capacity = SlabSizeClasses::SLAB_BYTES;
    let arena = SlabArena::new(capacity);
    let classes = SlabSizeClasses::from_sizes([72]).unwrap();
    let pool = arena.add_pool("chains", capacity, classes).unwrap();
    let mut first = arena.allocate_chain(pool, 64, b"first").unwrap();
    let second = arena.allocate_chain(pool, 64, b"second").unwrap();
    let child = second.allocate_child(64, b"child").unwrap();
    assert!(matches!(first.push(child), Err(CacheError::InvalidConfig(_))));
    assert!(first.pop().is_none());
    assert_eq!(arena.pool_stats(pool).unwrap().classes[&72].live_slots, 2);
}

#[cfg(test)]
#[test]
fn slab_arena_shared_byte_slice_keeps_its_slot_until_final_release() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let arena = SlabArena::new(bytes);
    let donor = arena.add_pool("donor", bytes, classes.clone()).unwrap();
    let receiver = arena.add_pool("receiver", 0, classes).unwrap();
    let allocation = arena.allocate(donor, bytes, b"payload").unwrap();
    let pointer = allocation.as_slice().as_ptr();
    let buffer = allocation.into_bytes();
    assert_eq!(buffer.as_ptr(), pointer);
    let tail = buffer.slice(1..);
    drop(buffer);
    assert!(arena.transfer(donor, receiver, bytes).unwrap());
    assert!(matches!(
        arena.allocate(receiver, bytes, b"blocked"),
        Err(CacheError::CapacityExceeded)
    ));
    assert_eq!(tail.as_ref(), b"ayload");
    drop(tail);
    let reassigned = arena.allocate(receiver, bytes, b"available").unwrap();
    assert_eq!(reassigned.as_slice().as_ptr(), pointer);
}

#[cfg(test)]
#[test]
fn free_capacity_rebalance_preserves_last_slab_and_can_use_spare_slots() {
    let slab = SlabSizeClasses::SLAB_BYTES;
    let small = slab / 2;
    let classes = SlabSizeClasses::from_sizes([small, slab]).unwrap();
    let one = SlabArena::new(slab);
    let pool = one.add_pool("one", slab, classes.clone()).unwrap();
    one.set_pool_class_rebalance_policy(pool, SlabClassRebalancePolicy::FreeCapacity).unwrap();
    let held = one.allocate(pool, small, b"held").unwrap();
    assert!(matches!(one.allocate(pool, slab, b"large"), Err(CacheError::CapacityExceeded)));
    assert!(!held.is_on_draining_slab());
    assert!(one.allocate(pool, small, b"same class").is_ok());

    let two = SlabArena::new(2 * slab);
    let pool = two.add_pool("two", 2 * slab, classes).unwrap();
    two.set_pool_class_rebalance_policy(pool, SlabClassRebalancePolicy::FreeCapacity).unwrap();
    let first = two.allocate(pool, small, b"first").unwrap();
    let filler = two.allocate(pool, small, b"filler").unwrap();
    let second = two.allocate(pool, small, b"second").unwrap();
    assert!(matches!(two.allocate(pool, slab, b"large"), Err(CacheError::CapacityExceeded)));
    assert!(!two.has_draining_slabs());
    drop(filler);
    assert!(matches!(two.allocate(pool, slab, b"large"), Err(CacheError::CapacityExceeded)));
    assert!(first.is_on_draining_slab());
    assert!(!second.is_on_draining_slab());
    drop(first);
    assert_eq!(two.allocate(pool, slab, b"large").unwrap().slot_bytes(), slab);
    assert_eq!(second.as_slice(), b"second");
}

#[cfg(test)]
#[test]
fn slab_pool_stats_track_classes_until_the_final_handle_drops() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let arena = SlabArena::new(2 * bytes);
    let donor = arena.add_pool("donor", 2 * bytes, classes.clone()).unwrap();
    let receiver = arena.add_pool("receiver", 0, classes).unwrap();
    let small = arena.allocate(donor, 104, b"small").unwrap();
    let large = arena.allocate(donor, 4136, b"large").unwrap();
    let held = small.clone();
    let stats = arena.pool_stats(donor).unwrap();
    assert_eq!(stats.assigned_bytes, 2 * bytes);
    assert_eq!(
        stats.classes[&small.slot_bytes()],
        SlabClassStats {
            assigned_slabs: 1,
            live_slots: 1,
            live_slot_bytes: 120,
            requested_bytes: 104,
            payload_bytes: 5,
        }
    );
    assert_eq!(stats.classes[&large.slot_bytes()].requested_bytes, 4136);
    assert!(arena.transfer(donor, receiver, bytes).unwrap());
    drop(small);
    assert_eq!(arena.pool_stats(donor).unwrap().classes[&120].live_slots, 1);
    drop(held);
    let replacement = arena.allocate(receiver, bytes, b"replacement").unwrap();
    assert_eq!(replacement.slot_bytes(), bytes);
    assert!(!arena.pool_stats(donor).unwrap().classes.contains_key(&120));
    assert_eq!(arena.pool_stats(receiver).unwrap().assigned_bytes, bytes);
}

#[cfg(test)]
#[test]
fn slab_arena_reassembles_owned_slots_without_reallocating_the_slab() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let arena = SlabArena::new(bytes);
    let pool = arena.add_pool("borrowed", bytes, classes).unwrap();
    let first = arena.allocate(pool, 72, b"first").unwrap();
    let origin = first.as_slice().as_ptr();
    let held = first.clone();
    let payload = held.as_slice();
    let second = arena.allocate(pool, 72, payload).unwrap();
    drop(first);
    assert_eq!(payload, b"first");
    assert_eq!(second.as_slice(), b"first");
    drop(held);
    drop(second);
    let whole = arena.allocate(pool, bytes, b"whole").unwrap();
    assert_eq!(whole.as_slice().as_ptr(), origin);
    assert_eq!(whole.as_slice(), b"whole");
}

#[cfg(test)]
#[test]
fn slab_arena_transfers_physical_capacity_after_retained_handles_drop() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let arena = SlabArena::new(2 * bytes);
    let donor = arena.add_pool("donor", bytes, classes.clone()).unwrap();
    let receiver = arena.add_pool("receiver", bytes, classes).unwrap();
    let source = arena.allocate(donor, bytes, b"donor").unwrap();
    let held = source.clone();
    let receiver_first = arena.allocate(receiver, bytes, b"first").unwrap();
    assert!(arena.transfer(donor, receiver, 0).unwrap());
    assert!(!arena.transfer(donor, receiver, bytes + 1).unwrap());
    assert!(matches!(
        arena.transfer(donor, usize::MAX, 0),
        Err(CacheError::NotFound)
    ));
    assert_eq!(arena.pool_usage(donor), Some((bytes, 1)));
    assert_eq!(arena.pool_usage(receiver), Some((bytes, 1)));
    assert!(arena.transfer(donor, receiver, bytes).unwrap());
    assert_eq!(arena.pool_usage(donor), Some((0, 1)));
    assert_eq!(arena.pool_usage(receiver), Some((2 * bytes, 1)));
    drop(source);
    assert!(matches!(
        arena.allocate(receiver, bytes, b"next"),
        Err(CacheError::CapacityExceeded)
    ));
    assert_eq!(held.copy_payload(), b"donor");
    let mut output = [0; 6];
    assert!(matches!(
        held.copy_payload_into(&mut output[..4]),
        Err(CacheError::CapacityExceeded)
    ));
    assert_eq!(held.copy_payload_into(&mut output).unwrap(), 5);
    assert_eq!(&output, b"donor\0");
    drop(held);
    let receiver_second = arena.allocate(receiver, bytes, b"next").unwrap();
    assert_eq!(arena.pool_usage(donor), Some((0, 0)));
    assert_eq!(arena.pool_usage(receiver), Some((2 * bytes, 2)));
    assert_eq!(receiver_first.copy_payload(), b"first");
    assert_eq!(receiver_second.copy_payload(), b"next");
}

#[cfg(test)]
#[test]
fn slab_donor_stops_refilling_transferred_capacity() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let arena = SlabArena::new(bytes);
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let donor = arena.add_pool("donor", bytes, classes.clone()).unwrap();
    let receiver = arena.add_pool("receiver", 0, classes).unwrap();
    let held = arena.allocate(donor, 72, b"held").unwrap();
    let slab_pointer = held.as_slice().as_ptr();

    assert!(arena.transfer(donor, receiver, bytes).unwrap());
    assert!(matches!(arena.allocate(donor, 72, b"new"), Err(CacheError::CapacityExceeded)));
    assert!(matches!(arena.allocate(receiver, 72, b"new"), Err(CacheError::CapacityExceeded)));
    assert_eq!(held.as_slice(), b"held");

    assert!(arena.transfer(receiver, donor, bytes).unwrap());
    let donor_value = arena.allocate(donor, 72, b"resumed").unwrap();
    assert!(arena.transfer(donor, receiver, bytes).unwrap());
    drop(donor_value);
    drop(held);
    let received = arena.allocate(receiver, 72, b"received").unwrap();
    assert_eq!(received.as_slice().as_ptr(), slab_pointer);
    assert_eq!(arena.pool_usage(donor), Some((0, 0)));
    assert_eq!(arena.pool_usage(receiver), Some((bytes, 1)));
}

#[cfg(test)]
#[test]
fn slab_class_pressure_drains_a_sibling_without_invalidating_handles() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let arena = SlabArena::new(bytes);
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let pool = arena.add_pool("pool", bytes, classes).unwrap();
    let held = arena.allocate(pool, 72, b"retained").unwrap();
    let pointer = held.as_slice().as_ptr();

    assert!(matches!(arena.allocate(pool, 4096, b"large"), Err(CacheError::CapacityExceeded)));
    drop(arena.allocate(pool, 72, b"still available").unwrap());
    arena.set_pool_class_rebalancing(pool, true).unwrap();
    assert!(matches!(arena.allocate(pool, 4096, b"large"), Err(CacheError::CapacityExceeded)));
    assert!(matches!(arena.allocate(pool, 72, b"blocked"), Err(CacheError::CapacityExceeded)));
    assert_eq!(held.as_slice(), b"retained");

    arena.set_pool_class_rebalancing(pool, false).unwrap();
    drop(arena.allocate(pool, 72, b"cancelled").unwrap());
    arena.set_pool_class_rebalancing(pool, true).unwrap();
    assert!(matches!(arena.allocate(pool, 4096, b"large"), Err(CacheError::CapacityExceeded)));
    drop(held);
    let large = arena.allocate(pool, 4096, b"large").unwrap();
    assert_eq!(large.as_slice().as_ptr(), pointer);
    assert_eq!(arena.pool_usage(pool), Some((bytes, 1)));
}

#[cfg(test)]
#[test]
fn slab_arena_reuses_an_empty_slab_for_a_different_size_class() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let arena = SlabArena::new(bytes);
    let pool = arena
        .add_pool(
            "pool",
            bytes,
            SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap(),
        )
        .unwrap();
    let small = arena.allocate(pool, 128, b"small").unwrap();
    assert!(matches!(
        arena.allocate(pool, 4096, b"large"),
        Err(CacheError::CapacityExceeded)
    ));
    drop(small);
    let large = arena.allocate(pool, 4096, b"large").unwrap();
    assert_eq!(large.copy_payload(), b"large");
    assert_eq!(arena.pool_usage(pool), Some((bytes, 1)));
}

#[cfg(test)]
#[test]
fn slab_arena_keeps_size_classes_and_names_per_pool() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let arena = SlabArena::new(2 * bytes);
    let small = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let large = SlabSizeClasses::generate(256, bytes, 1.25, false).unwrap();
    let first = arena.add_pool("small", bytes, small.clone()).unwrap();
    assert!(arena.add_pool("small", bytes, small).is_err());
    let second = arena.add_pool("large", bytes, large).unwrap();
    assert_eq!(arena.pool_id("small"), Some(first));
    assert_eq!(arena.pool_id("large"), Some(second));
    assert_eq!(
        arena.allocate(first, 104, b"item").unwrap().slot_bytes(),
        120
    );
    assert_eq!(
        arena.allocate(second, 104, b"item").unwrap().slot_bytes(),
        256
    );
}
