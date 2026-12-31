//! Batch publication, rollback, and recoverable retirement.

use alloc::vec::Vec;
use core::mem;

use super::{
    DmaAccessError, DmaAccessPool, DmaDirection, DmaError, DmaMapping, DmaSegment, PoolId,
    ReleaseKind,
};

/// Leases prepared together, with addresses indexed by the input requests.
///
/// Holds an exclusive borrow on the issuing pool, so closing or quarantining
/// the pool is statically serialized with batch preparation and publication.
#[must_use = "dropping an unpublished batch rolls back its leases"]
pub struct PreparedBatch<'a> {
    pool: &'a mut DmaAccessPool,
    identity: Option<BatchIdentity>,
    published: bool,
}

impl PreparedBatch<'_> {
    /// Returns the segments corresponding to the original request at `index`.
    ///
    /// Do not give hardware access to these addresses before the device
    /// session holds the published token.
    pub fn segments(&self, index: usize) -> Result<&[DmaSegment], DmaAccessError> {
        let unique_index = *self
            .pool
            .scratch
            .input_slots
            .get(index)
            .ok_or(DmaAccessError::InvalidArgument("batch request index"))?;
        let id = &self.pool.scratch.unique_ids[unique_index];
        self.pool.segments(id)
    }

    /// Transfers responsibility for these leases to the device session.
    ///
    /// The session must retain the returned token before any action that can
    /// start DMA. This method does not issue a barrier or start hardware.
    pub fn publish(mut self) -> Result<PublishedBatch, DmaAccessError> {
        // The exclusive pool borrow excludes local closure. Other pools may
        // still quarantine the same storage while descriptors are encoded.
        // Quarantine is monotonic, so a successful scan admits the whole
        // batch at the first load; later faults must retain all its leases.
        for id in &self.pool.scratch.unique_ids {
            self.pool.segments(id)?;
        }
        if let Some(identity) = self.identity {
            let batch = self.pool.batch_at_mut(identity.slot);
            debug_assert_eq!(batch.generation, identity.generation);
            debug_assert_eq!(batch.phase, BatchPhase::Prepared);
            batch.phase = BatchPhase::Published;
            self.pool.stats.published_batches += 1;
        }
        self.pool.scratch.clear();
        self.published = true;
        Ok(PublishedBatch {
            pool_id: self.pool.pool_id,
            identity: self.identity,
        })
    }
}

impl Drop for PreparedBatch<'_> {
    fn drop(&mut self) {
        if !self.published {
            if let Some(identity) = self.identity {
                // SAFETY: Unpublished batches have never been exposed to hardware.
                unsafe { self.pool.cancel_prepared(identity.slot) };
            } else {
                self.pool.scratch.clear();
            }
        }
    }
}

/// The retirement token for one published batch in one pool generation.
///
/// The token identifies the batch record in O(1) via `(pool_id, slot,
/// generation)` without owning a heap allocation. Dropping the token does not
/// retire anything: the pool retains the batch record, lease records, storage,
/// and reservations until there is evidence that the device stopped.
/// An empty token retains only the pool identity, has no slot or generation,
/// and neither publication nor retirement changes the batch counters.
#[derive(Debug)]
#[must_use = "retain the token to retire the batch once DMA has stopped"]
pub struct PublishedBatch {
    pool_id: PoolId,
    identity: Option<BatchIdentity>,
}

impl PublishedBatch {
    /// Monotonic identity of the issuing pool, including for an empty batch.
    pub const fn pool_id(&self) -> u64 {
        self.pool_id.get()
    }

    /// Batch slot index, or `None` for an empty batch that occupies no slot.
    pub const fn slot(&self) -> Option<usize> {
        match self.identity {
            Some(identity) => Some(identity.slot),
            None => None,
        }
    }

    /// Non-wrapping slot generation, or `None` for an empty batch.
    pub const fn generation(&self) -> Option<u64> {
        match self.identity {
            Some(identity) => Some(identity.generation),
            None => None,
        }
    }
}

/// A rejected batch retirement, retaining the original token for recovery.
///
/// Rejection leaves all lease and batch records intact. Dropping this error
/// drops only the token; any nonempty batch remains pinned in its issuing pool.
#[derive(Debug, thiserror::Error)]
#[error("DMA batch retirement rejected: {error}")]
pub struct RetireBatchError {
    error: DmaAccessError,
    batch: PublishedBatch,
}

impl RetireBatchError {
    /// Reason the retirement was rejected.
    pub fn error(&self) -> &DmaAccessError {
        &self.error
    }

    /// Recovers the reason and original, move-only token for a later retry.
    pub fn into_parts(self) -> (DmaAccessError, PublishedBatch) {
        (self.error, self.batch)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct BatchIdentity {
    pub(super) slot: usize,
    pub(super) generation: u64,
}

impl DmaAccessPool {
    /// Validates and prepares a set of accesses before any can be published.
    ///
    /// Input count and unique lease count are bounded separately. Repeated
    /// handles to the same mapping share one lease with the union of their
    /// requested directions. Distinct views of the same backing are rejected.
    /// If any entry fails, previously prepared leases are rolled back without
    /// invalidating CPU caches.
    pub fn prepare_batch(
        &mut self,
        requests: &[(&DmaMapping, DmaDirection)],
    ) -> Result<PreparedBatch<'_>, DmaAccessError> {
        self.prepare_batch_iter(requests.iter().copied())
    }

    /// Validates and prepares a batch by consuming `requests` exactly once.
    ///
    /// The iterator's reported `len()` is never trusted for bounds or safety.
    /// Deduplication uses a preallocated open-addressing table keyed by
    /// `access_gate_key()` and always verifies `shares_access_gate()` and
    /// `same_mapping()`. Temporary mapping clones held during preparation are
    /// always cleared before this method returns (on success, error, or panic),
    /// and fixed pools perform zero heap allocations after creation.
    pub fn prepare_batch_iter<'m>(
        &mut self,
        requests: impl ExactSizeIterator<Item = (&'m DmaMapping, DmaDirection)>,
    ) -> Result<PreparedBatch<'_>, DmaAccessError> {
        self.check_open_mut()?;
        let unique_count = self.plan_batch_iter(requests)?;
        if let Err(error) = self.reserve_lease_slots(unique_count) {
            self.scratch.clear();
            return Err(error);
        }
        let identity = if unique_count == 0 {
            None
        } else {
            if let Err(error) = self.reserve_batch_slot() {
                self.scratch.clear();
                return Err(error);
            }
            let (slot, generation) = self.allocate_batch_slot();
            Some(BatchIdentity { slot, generation })
        };
        let prepared = PreparedBatch {
            pool: self,
            identity,
            published: false,
        };
        for unique_index in 0..unique_count {
            let mapping = prepared.pool.scratch.unique_mappings[unique_index].clone();
            let direction = prepared.pool.scratch.unique_directions[unique_index];
            let id =
                prepared
                    .pool
                    .begin_validated(&mapping, direction, identity.map(|id| id.slot))?;
            prepared.pool.scratch.unique_ids.push(id);
        }
        // Release temporary mapping references before returning `PreparedBatch`;
        // the live lease records own the retained references from here on.
        prepared.pool.scratch.unique_mappings.clear();
        Ok(prepared)
    }

    /// Retires all accesses in the published batch after confirmed stop.
    ///
    /// Tokens from another pool, stale tokens, or batches whose leases were
    /// already partially retired individually are rejected without modifying
    /// any remaining records. Rejection returns the original token in
    /// [`RetireBatchError`] so it can be retried with the correct pool.
    /// Empty tokens retain pool identity but consume no slots or generations
    /// and do not contribute to batch lifecycle counters.
    ///
    /// # Safety
    ///
    /// The caller must prove that every hardware access covered by the exact
    /// batch has ended and cannot restart, with the device's required ordering
    /// and in-flight DMA drained. Closing or quarantining the pool, a timeout,
    /// or a pending reset is not stop evidence.
    pub unsafe fn retire_batch_after_stop(
        &mut self,
        batch: PublishedBatch,
    ) -> Result<(), RetireBatchError> {
        let batch_slot = match self.batch_slot_for_retire(&batch) {
            Ok(Some(slot)) => slot,
            Ok(None) => return Ok(()),
            Err(error) => return Err(RetireBatchError { error, batch }),
        };
        while let Some(lease_slot) = self.batch_at(batch_slot).first_lease {
            // SAFETY: The caller proved stop for every lease in this exact
            // batch, and the batch token matched an intact published batch.
            unsafe { self.release_record(lease_slot, ReleaseKind::Stopped, false) };
        }
        self.release_batch_slot(batch_slot, ReleaseKind::Stopped);
        Ok(())
    }

    pub(super) fn reserve_batch_slot(&mut self) -> Result<(), DmaAccessError> {
        if self.stats.free_batches > 0 {
            return Ok(());
        }
        if self.batch_limit.is_some() {
            if self.stats.exhausted_batches > 0 && self.stats.active_batches < self.batches.len() {
                self.stats.rejected_exhausted += 1;
                return Err(DmaAccessError::IdExhausted);
            }
            self.stats.rejected_full += 1;
            return Err(DmaAccessError::Full);
        }
        self.batches
            .try_reserve(1)
            .map_err(|_| DmaError::NoMemory)?;
        Ok(())
    }

    pub(super) fn allocate_batch_slot(&mut self) -> (usize, u64) {
        let (slot, generation) = match self.batch_free_head {
            Some(slot) => {
                let entry = &mut self.batches[slot];
                let generation = entry.next_generation;
                let record = BatchRecord::new_prepared(generation);
                let BatchSlotState::Free { next_free } =
                    mem::replace(&mut entry.state, BatchSlotState::Occupied(record))
                else {
                    unreachable!("batch free list must reference only free slots");
                };
                self.batch_free_head = next_free;
                self.stats.free_batches -= 1;
                (slot, generation)
            }
            None => {
                debug_assert!(
                    self.batch_limit.is_none(),
                    "fixed pool must reserve a batch slot before allocating"
                );
                let slot = self.batches.len();
                let record = BatchRecord::new_prepared(1);
                self.batches.push(BatchSlot {
                    next_generation: 1,
                    state: BatchSlotState::Occupied(record),
                });
                (slot, 1)
            }
        };
        self.stats.active_batches += 1;
        (slot, generation)
    }

    pub(super) fn attach_to_batch(&mut self, batch_slot: usize, lease_slot: usize) {
        let old_head = self.batch_at(batch_slot).first_lease;
        self.record_at_mut(lease_slot).batch = Some(BatchLink {
            batch_slot,
            prev: None,
            next: old_head,
        });
        if let Some(head) = old_head
            && let Some(link) = self.record_at_mut(head).batch.as_mut()
        {
            link.prev = Some(lease_slot);
        }
        let batch = self.batch_at_mut(batch_slot);
        batch.first_lease = Some(lease_slot);
        batch.initial_leases += 1;
        batch.remaining_leases += 1;
    }

    pub(super) fn detach_from_batch(
        &mut self,
        lease_slot: usize,
        release_empty_batch: bool,
        kind: ReleaseKind,
    ) {
        let Some(link) = self.record_at_mut(lease_slot).batch.take() else {
            return;
        };
        match link.prev {
            Some(prev_slot) => {
                if let Some(prev_link) = self.record_at_mut(prev_slot).batch.as_mut() {
                    prev_link.next = link.next;
                }
            }
            None => self.batch_at_mut(link.batch_slot).first_lease = link.next,
        }
        if let Some(next_slot) = link.next
            && let Some(next_link) = self.record_at_mut(next_slot).batch.as_mut()
        {
            next_link.prev = link.prev;
        }
        let remaining = {
            let batch = self.batch_at_mut(link.batch_slot);
            batch.remaining_leases -= 1;
            batch.remaining_leases
        };
        if remaining == 0 && release_empty_batch {
            self.release_batch_slot(link.batch_slot, kind);
        }
    }

    /// Rolls back every lease still linked to an unpublished batch in LIFO order.
    pub(super) unsafe fn cancel_prepared(&mut self, batch_slot: usize) {
        debug_assert_eq!(self.batch_at(batch_slot).phase, BatchPhase::Prepared);
        while let Some(lease_slot) = self.batch_at(batch_slot).first_lease {
            // SAFETY: Unpublished leases have never been exposed to hardware,
            // so no device writes need invalidation back to CPU caches.
            unsafe { self.release_record(lease_slot, ReleaseKind::Unpublished, false) };
        }
        self.release_batch_slot(batch_slot, ReleaseKind::Unpublished);
        self.scratch.clear();
    }

    pub(super) fn release_batch_slot(&mut self, slot: usize, kind: ReleaseKind) {
        let entry = &mut self.batches[slot];
        let next_state = match entry.next_generation.checked_add(1) {
            Some(next_gen) => {
                entry.next_generation = next_gen;
                let next_free = self.batch_free_head;
                self.batch_free_head = Some(slot);
                self.stats.free_batches += 1;
                BatchSlotState::Free { next_free }
            }
            None => {
                self.stats.exhausted_batches += 1;
                BatchSlotState::Exhausted
            }
        };
        let old = mem::replace(&mut entry.state, next_state);
        debug_assert!(matches!(old, BatchSlotState::Occupied(_)));
        self.stats.active_batches -= 1;
        match kind {
            ReleaseKind::Stopped => self.stats.retired_batches += 1,
            ReleaseKind::Unpublished => self.stats.cancelled_batches += 1,
        }
    }

    pub(super) fn batch_slot_for_retire(
        &mut self,
        batch: &PublishedBatch,
    ) -> Result<Option<usize>, DmaAccessError> {
        if batch.pool_id != self.pool_id {
            self.stats.rejected_wrong_owner += 1;
            return Err(DmaAccessError::WrongOwner);
        }
        let Some(identity) = batch.identity else {
            return Ok(None);
        };
        let valid = self.batches.get(identity.slot).is_some_and(|slot| {
            matches!(
                &slot.state,
                BatchSlotState::Occupied(record)
                    if record.generation == identity.generation
                        && record.phase == BatchPhase::Published
                        && record.remaining_leases == record.initial_leases
            )
        });
        if valid {
            Ok(Some(identity.slot))
        } else {
            self.stats.rejected_stale_or_unknown += 1;
            Err(DmaAccessError::UnknownLease)
        }
    }

    pub(super) fn batch_at(&self, slot: usize) -> &BatchRecord {
        match &self.batches[slot].state {
            BatchSlotState::Occupied(record) => record,
            BatchSlotState::Free { .. } | BatchSlotState::Exhausted => {
                unreachable!("expected occupied DMA batch slot")
            }
        }
    }

    pub(super) fn batch_at_mut(&mut self, slot: usize) -> &mut BatchRecord {
        match &mut self.batches[slot].state {
            BatchSlotState::Occupied(record) => record,
            BatchSlotState::Free { .. } | BatchSlotState::Exhausted => {
                unreachable!("expected occupied DMA batch slot")
            }
        }
    }
}

pub(super) struct BatchSlot {
    pub(super) next_generation: u64,
    pub(super) state: BatchSlotState,
}

pub(super) enum BatchSlotState {
    Free { next_free: Option<usize> },
    Occupied(BatchRecord),
    Exhausted,
}

#[derive(Debug)]
pub(super) struct BatchRecord {
    pub(super) generation: u64,
    pub(super) phase: BatchPhase,
    pub(super) first_lease: Option<usize>,
    pub(super) initial_leases: usize,
    pub(super) remaining_leases: usize,
}

impl BatchRecord {
    pub(super) const fn new_prepared(generation: u64) -> Self {
        Self {
            generation,
            phase: BatchPhase::Prepared,
            first_lease: None,
            initial_leases: 0,
            remaining_leases: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BatchPhase {
    Prepared,
    Published,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct BatchLink {
    pub(super) batch_slot: usize,
    pub(super) prev: Option<usize>,
    pub(super) next: Option<usize>,
}

pub(super) fn preallocate_batch_slots(count: usize) -> Result<Vec<BatchSlot>, DmaError> {
    let mut batches = Vec::new();
    batches
        .try_reserve_exact(count)
        .map_err(|_| DmaError::NoMemory)?;
    for index in 0..count {
        batches.push(BatchSlot {
            next_generation: 1,
            state: BatchSlotState::Free {
                next_free: (index + 1 < count).then_some(index + 1),
            },
        });
    }
    Ok(batches)
}
