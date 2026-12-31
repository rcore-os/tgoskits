use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    fmt,
    mem::{self, ManuallyDrop},
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{
    DeviceDma, DmaDeviceInfo, DmaDirection, DmaError, DmaMapping, DmaMappingBacking, DmaSegment,
    mapping::{MemoryReservation, validate_segments},
};

#[cfg(test)]
mod tests;

/// Failure to establish or manage a persistent DMA access.
#[derive(Debug, thiserror::Error)]
pub enum DmaAccessError {
    /// An error reported by the underlying DMA mapping layer.
    #[error(transparent)]
    Dma(#[from] DmaError),
    /// The mapping coherency differs from that of the pool device.
    #[error("mapping coherency does not match the device")]
    CoherencyMismatch,
    /// The sum of all segment lengths does not fit in `usize`.
    #[error("total DMA mapping length overflows")]
    LengthOverflow,
    /// The mapping has more segments than the device accepts.
    #[error("DMA mapping has {actual} segments, but the device supports at most {max}")]
    TooManySegments {
        /// Segment count the mapping actually has.
        actual: usize,
        /// Largest segment count the device accepts.
        max: usize,
    },
    /// The mapping, lease or backing belongs to another owner or generation.
    #[error("lease or mapping belongs to a different owner or generation")]
    WrongOwner,
    /// The mapping does not permit the requested direction.
    #[error("mapping does not allow {requested:?} access (permits {allowed:?})")]
    Direction {
        /// Direction the mapping was created for.
        allowed: DmaDirection,
        /// Direction the caller requested.
        requested: DmaDirection,
    },
    /// The requested operation is not supported by this platform or backing.
    #[error("DMA operation is not supported: {0}")]
    Unsupported(&'static str),
    /// The caller supplied an invalid mapping or synchronization argument.
    #[error("invalid DMA argument: {0}")]
    InvalidArgument(&'static str),
    /// The mapping could not be retired and must remain quarantined.
    #[error("DMA retirement failed")]
    RetirementFailed,
    /// The storage already holds a conflicting CPU or device reservation.
    #[error("DMA storage has a conflicting CPU or device reservation")]
    Busy,
    /// The mapping has no CPU byte view of its own: only owned storage can
    /// lend its bytes to the CPU.
    #[error("CPU byte access is not supported for this mapping")]
    CpuAccessUnsupported,
    /// The fixed-capacity pool holds no free slot for another lease or batch.
    #[error("DMA access slots are exhausted")]
    Full,
    /// The generation no longer accepts new mappings or leases.
    #[error("device generation is closed to new DMA access")]
    Closed,
    /// A slot or batch slot reached its terminal generation and cannot be reused.
    #[error("no more non-wrapping generations remain in this pool")]
    IdExhausted,
    /// This pool never issued the lease or batch ID, or it already retired.
    #[error("DMA access has already retired or was never issued")]
    UnknownLease,
    /// The lease is quarantined, so its addresses must not be used again.
    #[error("DMA access is quarantined")]
    Quarantined,
}

/// Identifies one DMA access inside one [`DmaAccessPool`].
///
/// The identity combines the monotonic pool ID, the slot index, and the
/// non-wrapping generation assigned to that slot. Cloning or dropping the ID
/// does not create or end a lease.
#[derive(Clone, PartialEq, Eq)]
#[must_use = "retain the ID to identify the hardware access when it stops"]
pub struct DmaAccessId {
    pool_id: PoolId,
    slot: usize,
    generation: u64,
}

impl DmaAccessId {
    /// Monotonic identity of the issuing pool, never reused across pools.
    pub const fn pool_id(&self) -> u64 {
        self.pool_id.get()
    }

    /// Slot index inside the issuing pool.
    pub const fn slot(&self) -> usize {
        self.slot
    }

    /// Non-wrapping generation assigned to this slot occupancy.
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

impl fmt::Debug for DmaAccessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaAccessId")
            .field("pool", &self.pool_id.get())
            .field("slot", &self.slot)
            .field("generation", &self.generation)
            .finish()
    }
}

/// Lease lifecycle as tracked by the device owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmaAccessState {
    /// The lease is live, so its addresses may be published to the device.
    Active,
    /// The device may still be able to reach this mapping.
    Quarantined,
}

/// One lease retained by the device owner.
#[derive(Debug)]
pub struct DmaAccessRecord {
    id: DmaAccessId,
    mapping: DmaMapping,
    direction: DmaDirection,
    state: DmaAccessState,
    // Present in one record per mapping with outstanding leases. Transferred
    // to a sibling if this record retires before the last read lease.
    reservation: Option<MemoryReservation>,
    active_prev: Option<usize>,
    active_next: Option<usize>,
    mapping_prev: Option<usize>,
    mapping_next: Option<usize>,
    batch: Option<BatchLink>,
}

impl DmaAccessRecord {
    /// Lease ID this record was issued for.
    pub fn id(&self) -> &DmaAccessId {
        &self.id
    }

    /// Mapping the lease is granted on.
    pub fn mapping(&self) -> &DmaMapping {
        &self.mapping
    }

    /// Direction the lease was issued for.
    pub const fn direction(&self) -> DmaDirection {
        self.direction
    }

    /// Current lifecycle state of the lease.
    pub const fn state(&self) -> DmaAccessState {
        self.state
    }
}

/// Snapshot of authoritative lease, batch, and rejection counters for one
/// [`DmaAccessPool`].
///
/// For a fixed pool, `active_leases + free_leases + exhausted_slots ==
/// lease_capacity` and `active_batches + free_batches + exhausted_batches ==
/// batch_capacity`. For a growing pool, those sums equal the slots currently
/// materialized, which never exceeds the reported capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaAccessStats {
    /// Monotonic identity of the pool.
    pub pool_id: u64,
    /// Maximum leases without growing (also the fixed-pool admission limit).
    pub lease_capacity: usize,
    /// Number of occupied lease slots currently retained.
    pub active_leases: usize,
    /// Number of materialized lease slots available on the free list.
    pub free_leases: usize,
    /// Number of lease slots permanently retired after reaching `u64::MAX`.
    pub exhausted_slots: usize,
    /// Number of occupied lease slots currently in [`DmaAccessState::Quarantined`].
    pub quarantined_leases: usize,
    /// Number of occupied batch slots currently retained.
    pub active_batches: usize,
    /// Maximum batches without growing (also the fixed-pool batch limit).
    pub batch_capacity: usize,
    /// Number of materialized batch slots available on the free list.
    pub free_batches: usize,
    /// Number of batch slots permanently retired after reaching `u64::MAX`.
    pub exhausted_batches: usize,
    /// Maximum input requests per batch without growing (fixed-pool input limit).
    pub batch_input_capacity: usize,
    /// Total leases issued since pool creation.
    pub issued_leases: u64,
    /// Total leases retired with stop proof.
    pub retired_leases: u64,
    /// Total leases rolled back before publication.
    pub cancelled_leases: u64,
    /// Total batches published to the device session.
    pub published_batches: u64,
    /// Total batches retired after stop (including drained lost batches).
    pub retired_batches: u64,
    /// Total prepared batches rolled back before publication.
    pub cancelled_batches: u64,
    /// Number of mutating admissions rejected because the pool is closed.
    pub rejected_closed: u64,
    /// Number of admissions rejected because free lease or batch slots were full.
    pub rejected_full: u64,
    /// Number of batches rejected because input count exceeded the input limit.
    pub rejected_input_limit: u64,
    /// Number of admissions rejected because slots exhausted their generations.
    pub rejected_exhausted: u64,
    /// Number of retire attempts rejected for stale, partial, or unknown IDs.
    pub rejected_stale_or_unknown: u64,
    /// Number of retire attempts rejected for belonging to another pool.
    pub rejected_wrong_owner: u64,
    /// Whether the pool has stopped accepting new mappings and leases.
    pub closed: bool,
}

/// Access and quarantine records for one device owner/generation.
///
/// A pool belongs to one device generation, even for direct devices sharing
/// an address domain. Own and advance it in task context. Fixed pools
/// preallocate lease slots, active mapping index, batch records, open-addressing
/// deduplication table, and batch scratch buffers up front, so warmed-up
/// admission, publication, rollback, retirement, and quarantine allocate no
/// memory.
///
/// Failure to stop the device requires retaining the closed pool (possibly
/// outside the device object) until all leases can be retired. Recreating a
/// pool never revokes hardware access or reuses the old pool identity.
pub struct DmaAccessPool {
    pool_id: PoolId,
    scope: Arc<DeviceDma>,
    slots: Vec<Slot>,
    free_head: Option<usize>,
    active_head: Option<usize>,
    active_tail: Option<usize>,
    // Open-addressing index of mapping-group head slots keyed by
    // `DmaMapping::access_gate_key()` (always verified with `same_mapping`).
    active_index: Vec<Option<NonZeroUsize>>,
    lease_limit: Option<NonZeroUsize>,
    batches: Vec<BatchSlot>,
    batch_free_head: Option<usize>,
    batch_limit: Option<NonZeroUsize>,
    batch_input_limit: Option<NonZeroUsize>,
    scratch: BatchScratch,
    stats: PoolCounters,
    closed: bool,
}

/// Leases prepared together, with addresses indexed by the input requests.
///
/// Holds an exclusive borrow on the issuing pool, so closing or quarantining
/// the pool is statically serialized with batch preparation and publication.
#[must_use = "dropping an unpublished batch rolls back its leases"]
pub struct PreparedBatch<'a> {
    pool: &'a mut DmaAccessPool,
    batch_slot: usize,
    batch_generation: u64,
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
        let batch = self.pool.batch_at_mut(self.batch_slot);
        debug_assert_eq!(batch.generation, self.batch_generation);
        debug_assert_eq!(batch.phase, BatchPhase::Prepared);
        batch.phase = BatchPhase::Published;
        self.pool.stats.published_batches += 1;
        self.pool.scratch.clear();
        self.published = true;
        Ok(PublishedBatch {
            pool_id: self.pool.pool_id,
            slot: self.batch_slot,
            generation: self.batch_generation,
        })
    }
}

impl Drop for PreparedBatch<'_> {
    fn drop(&mut self) {
        if !self.published {
            // SAFETY: Unpublished batches have never been exposed to hardware.
            unsafe { self.pool.cancel_prepared(self.batch_slot) };
        }
    }
}

/// The retirement token for one published batch in one pool generation.
///
/// The token identifies the batch record in O(1) via `(pool_id, slot,
/// generation)` without owning a heap allocation. Dropping the token does not
/// retire anything: the pool retains the batch record, lease records, storage,
/// and reservations until there is evidence that the device stopped.
#[derive(Debug)]
#[must_use = "retain the token to retire the batch once DMA has stopped"]
pub struct PublishedBatch {
    pool_id: PoolId,
    slot: usize,
    generation: u64,
}

impl PublishedBatch {
    /// Monotonic identity of the issuing pool, never reused across pools.
    pub const fn pool_id(&self) -> u64 {
        self.pool_id.get()
    }

    /// Batch slot index inside the issuing pool.
    pub const fn slot(&self) -> usize {
        self.slot
    }

    /// Non-wrapping generation assigned to this batch slot occupancy.
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

impl DmaAccessPool {
    /// Preallocates fixed lease slots, active index, batch records, and batch
    /// scratch space.
    ///
    /// Defaults `max_batch_inputs` to `2 * capacity` (saturating to `capacity`
    /// on overflow) so repeated handles to the same mappings fit without
    /// expanding the unique lease limit, and `max_batches` to `capacity`.
    pub fn new(device: DeviceDma, capacity: NonZeroUsize) -> Result<Self, DmaError> {
        let default_inputs = capacity
            .get()
            .checked_mul(2)
            .and_then(NonZeroUsize::new)
            .unwrap_or(capacity);
        Self::new_with_limits(device, capacity, default_inputs, capacity)
    }

    /// Preallocates a fixed pool with separate bounds on unique leases, input
    /// requests per batch, and concurrent active batches.
    pub fn new_with_limits(
        device: DeviceDma,
        capacity: NonZeroUsize,
        max_batch_inputs: NonZeroUsize,
        max_batches: NonZeroUsize,
    ) -> Result<Self, DmaError> {
        let slots = preallocate_lease_slots(capacity.get())?;
        let active_index = preallocate_active_index(capacity.get())?;
        let batches = preallocate_batch_slots(max_batches.get())?;
        let max_unique = capacity.get().min(max_batch_inputs.get());
        let scratch = BatchScratch::with_capacity(max_batch_inputs.get(), max_unique)?;
        Ok(Self {
            pool_id: PoolId::reserve(),
            scope: Arc::new(device),
            slots,
            free_head: Some(0),
            active_head: None,
            active_tail: None,
            active_index,
            lease_limit: Some(capacity),
            batches,
            batch_free_head: Some(0),
            batch_limit: Some(max_batches),
            batch_input_limit: Some(max_batch_inputs),
            scratch,
            stats: PoolCounters {
                free_leases: capacity.get(),
                free_batches: max_batches.get(),
                ..PoolCounters::default()
            },
            closed: false,
        })
    }

    /// Creates a pool with no fixed lease, batch, or input limit.
    ///
    /// Admission reserves space on demand and returns `DmaError::NoMemory` on
    /// allocation failure. Once warmed up to the peak size, freed slots and
    /// scratch buffers are reused without allocating. Retirement and quarantine
    /// never require additional allocations.
    pub fn new_growing(device: DeviceDma) -> Self {
        Self {
            pool_id: PoolId::reserve(),
            scope: Arc::new(device),
            slots: Vec::new(),
            free_head: None,
            active_head: None,
            active_tail: None,
            active_index: Vec::new(),
            lease_limit: None,
            batches: Vec::new(),
            batch_free_head: None,
            batch_limit: None,
            batch_input_limit: None,
            scratch: BatchScratch::empty(),
            stats: PoolCounters::default(),
            closed: false,
        }
    }

    /// Device metadata the pool was created for.
    pub fn info(&self) -> DmaDeviceInfo {
        self.scope.info()
    }

    /// Number of leases the pool can retain without growing its allocation.
    /// For a fixed pool this is also the admission limit.
    pub const fn capacity(&self) -> usize {
        match self.lease_limit {
            Some(limit) => limit.get(),
            None => self.slots.capacity(),
        }
    }

    /// Whether the pool has stopped accepting new mappings and leases.
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns a snapshot of authoritative lease, batch, and rejection counters.
    pub const fn stats(&self) -> DmaAccessStats {
        DmaAccessStats {
            pool_id: self.pool_id.get(),
            lease_capacity: self.capacity(),
            active_leases: self.stats.active_leases,
            free_leases: self.stats.free_leases,
            exhausted_slots: self.stats.exhausted_slots,
            quarantined_leases: self.stats.quarantined_leases,
            active_batches: self.stats.active_batches,
            batch_capacity: match self.batch_limit {
                Some(limit) => limit.get(),
                None => self.batches.capacity(),
            },
            free_batches: self.stats.free_batches,
            exhausted_batches: self.stats.exhausted_batches,
            batch_input_capacity: match self.batch_input_limit {
                Some(limit) => limit.get(),
                None => self.scratch.input_slots.capacity(),
            },
            issued_leases: self.stats.issued_leases,
            retired_leases: self.stats.retired_leases,
            cancelled_leases: self.stats.cancelled_leases,
            published_batches: self.stats.published_batches,
            retired_batches: self.stats.retired_batches,
            cancelled_batches: self.stats.cancelled_batches,
            rejected_closed: self.stats.rejected_closed,
            rejected_full: self.stats.rejected_full,
            rejected_input_limit: self.stats.rejected_input_limit,
            rejected_exhausted: self.stats.rejected_exhausted,
            rejected_stale_or_unknown: self.stats.rejected_stale_or_unknown,
            rejected_wrong_owner: self.stats.rejected_wrong_owner,
            closed: self.closed,
        }
    }

    /// Iterates over the leases this pool still retains in insertion order.
    pub fn records(&self) -> impl ExactSizeIterator<Item = &DmaAccessRecord> {
        Records {
            slots: &self.slots,
            next: self.active_head,
            remaining: self.stats.active_leases,
        }
    }

    /// Establishes a device-address-contiguous mapping of new, zeroed storage.
    pub fn allocate_mapping(
        &self,
        len: NonZeroUsize,
        align: usize,
        direction: DmaDirection,
    ) -> Result<DmaMapping, DmaAccessError> {
        self.check_open()?;
        Ok(DmaMapping::allocate(&self.scope, len, align, direction)?)
    }

    /// Adopts a mapping provided by a real mapping/attachment backend.
    ///
    /// # Safety
    ///
    /// The segments must be accessible by this exact device generation with
    /// the stated coherency and permissions; address-domain equality alone
    /// does not prove accessibility. The caller must not import a mapping
    /// already exposed to hardware without tracking that access.
    pub unsafe fn import_mapping(
        &self,
        backing: Box<dyn DmaMappingBacking>,
    ) -> Result<DmaMapping, DmaAccessError> {
        self.check_open()?;
        DmaMapping::import(&self.scope, backing)
    }

    /// Checks whether this generation may accept a mapping with the requested
    /// direction. Does not acquire a lease, publish DMA addresses, reserve
    /// capacity, or establish that access is currently conflict-free.
    pub fn validate_mapping(
        &self,
        mapping: &DmaMapping,
        direction: DmaDirection,
    ) -> Result<(), DmaAccessError> {
        validate_mapping_against(self.closed, &self.scope, mapping, direction)
    }

    /// Returns addresses for a retained mapping whose address registration is
    /// separate from each operation that can access its memory.
    ///
    /// # Safety
    ///
    /// Before publishing these addresses, the caller must establish that
    /// registration itself cannot access the mapped bytes. The caller must
    /// retain the mapping until the device can no longer reach its addresses,
    /// and hold an appropriate lease for every operation that may access
    /// them, from before submission through confirmed completion or stop.
    pub unsafe fn registration_segments<'a>(
        &self,
        mapping: &'a DmaMapping,
        direction: DmaDirection,
    ) -> Result<&'a [DmaSegment], DmaAccessError> {
        self.validate_mapping(mapping, direction)?;
        Ok(mapping.segments())
    }

    /// Takes a lease covering the entire mapping and performs any required
    /// cache-ownership transition before the first lease of an epoch.
    ///
    /// Additional reads of this same mapping can coexist. Byte-exclusive
    /// storage reuses the epoch transition, while a write-back shared read
    /// behind a non-coherent device cleans again for every new request because
    /// an ungated userspace alias may write while an earlier read lease is live.
    pub fn begin_access(
        &mut self,
        mapping: &DmaMapping,
        direction: DmaDirection,
    ) -> Result<DmaAccessId, DmaAccessError> {
        self.check_open_mut()?;
        self.validate_mapping(mapping, direction)?;
        self.reserve_lease_slots(1)?;
        self.begin_validated(mapping, direction, None)
    }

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
        if let Err(error) = self.reserve_batch_slot() {
            self.scratch.clear();
            return Err(error);
        }
        let (batch_slot, batch_generation) = self.allocate_batch_slot();
        let mut prepared = PreparedBatch {
            pool: self,
            batch_slot,
            batch_generation,
            published: false,
        };
        for unique_index in 0..unique_count {
            let mapping = prepared.pool.scratch.unique_mappings[unique_index].clone();
            let direction = prepared.pool.scratch.unique_directions[unique_index];
            let id = prepared
                .pool
                .begin_validated(&mapping, direction, Some(batch_slot))?;
            prepared.pool.scratch.unique_ids.push(id);
        }
        // Release temporary mapping references before returning `PreparedBatch`;
        // the live lease records own the retained references from here on.
        prepared.pool.scratch.unique_mappings.clear();
        Ok(prepared)
    }

    /// Returns the live lease's device-visible segments in logical byte order.
    ///
    /// A driver must use these segments only for this lease, respect its
    /// direction, bounds and ordering barriers, and associate any publication
    /// with real access-specific completion or retirement evidence.
    pub fn segments(&self, id: &DmaAccessId) -> Result<&[DmaSegment], DmaAccessError> {
        let slot = self.entry_slot(id)?;
        let record = self.record_at(slot);
        if record.state == DmaAccessState::Quarantined || record.mapping.is_quarantined() {
            return Err(DmaAccessError::Quarantined);
        }
        self.check_open()?;
        Ok(record.mapping.segments())
    }

    /// Retires all accesses in the published batch after confirmed stop.
    ///
    /// Tokens from another pool, stale tokens, or batches whose leases were
    /// already partially retired individually are rejected without modifying
    /// any remaining records.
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
    ) -> Result<(), DmaAccessError> {
        let batch_slot = self.batch_slot_for_retire(&batch)?;
        while let Some(lease_slot) = self.batch_at(batch_slot).first_lease {
            // SAFETY: The caller proved stop for every lease in this exact
            // batch, and the batch token matched an intact published batch.
            unsafe { self.release_record(lease_slot, ReleaseKind::Stopped, false) };
        }
        self.release_batch_slot(batch_slot, ReleaseKind::Stopped);
        Ok(())
    }

    /// Retires one active or quarantined lease after confirmed stop.
    ///
    /// Any required synchronization for CPU ownership happens before releasing
    /// the last reservation. If this lease was the last remaining member of a
    /// lost [`PublishedBatch`], the batch slot is released as well.
    ///
    /// # Safety
    ///
    /// The caller must prove that every hardware access covered by this exact
    /// lease has ended and cannot restart, with the device's required
    /// completion ordering. Timeout, lost device state, a submitted reset, or
    /// revocation that has not stopped previously issued DMA is insufficient.
    pub unsafe fn retire_after_stop(&mut self, id: &DmaAccessId) -> Result<(), DmaAccessError> {
        let slot = self.entry_slot_mut(id)?;
        // SAFETY: The checked ID names the exact live lease proved stopped.
        unsafe { self.release_record(slot, ReleaseKind::Stopped, true) };
        Ok(())
    }

    /// Closes this generation and marks all outstanding leases for isolation.
    /// No reservation, address mapping, or backing owner is released.
    ///
    /// This pool-local quarantine stays recoverable after confirmed hardware
    /// stop. Call [`Self::quarantine_backings`] for terminal device faults that
    /// must also block every other device view and CPU access sharing the gate.
    pub fn quarantine(&mut self) {
        self.close();
        let mut cursor = self.active_head;
        while let Some(slot) = cursor {
            let record = self.record_at_mut(slot);
            cursor = record.active_next;
            if record.state != DmaAccessState::Quarantined {
                record.state = DmaAccessState::Quarantined;
                self.stats.quarantined_leases += 1;
            }
        }
    }

    /// Closes this generation, marks all outstanding leases for isolation, and
    /// terminally quarantines every record's backing access gate.
    ///
    /// Idempotent. No reservation, address mapping, or backing owner is
    /// released, and existing leases remain intact until retired.
    pub fn quarantine_backings(&mut self) {
        self.quarantine();
        let mut cursor = self.active_head;
        while let Some(slot) = cursor {
            let record = self.record_at(slot);
            record.mapping.quarantine_backing();
            cursor = record.active_next;
        }
    }

    /// Blocks new publication/admission. Does not imply that DMA has stopped.
    pub fn close(&mut self) {
        self.closed = true;
    }

    fn check_open(&self) -> Result<(), DmaAccessError> {
        if self.closed {
            Err(DmaAccessError::Closed)
        } else {
            Ok(())
        }
    }

    fn check_open_mut(&mut self) -> Result<(), DmaAccessError> {
        if self.closed {
            self.stats.rejected_closed += 1;
            Err(DmaAccessError::Closed)
        } else {
            Ok(())
        }
    }

    fn plan_batch_iter<'m>(
        &mut self,
        requests: impl ExactSizeIterator<Item = (&'m DmaMapping, DmaDirection)>,
    ) -> Result<usize, DmaAccessError> {
        self.scratch.clear();
        self.scratch.reset_dedup();
        let closed = self.closed;
        let scope = &self.scope;
        let batch_input_limit = self.batch_input_limit;
        let lease_limit = self.lease_limit;
        let mut guard = UniqueMappingsGuard {
            mappings: &mut self.scratch.unique_mappings,
            clear_on_drop: true,
        };
        for (input_count, (mapping, direction)) in requests.enumerate() {
            if let Some(limit) = batch_input_limit
                && input_count >= limit.get()
            {
                self.stats.rejected_input_limit += 1;
                return Err(DmaAccessError::InvalidArgument(
                    "batch request count exceeds pool input limit",
                ));
            }
            validate_mapping_against(closed, scope, mapping, direction)?;
            if batch_input_limit.is_none()
                && self.scratch.input_slots.len() == self.scratch.input_slots.capacity()
            {
                self.scratch
                    .input_slots
                    .try_reserve(1)
                    .map_err(|_| DmaError::NoMemory)?;
            }
            let key = mapping.access_gate_key();
            if let Some(unique_index) = find_dedup_entry(
                &self.scratch.dedup_table,
                self.scratch.dedup_epoch,
                guard.mappings,
                key,
                mapping,
            )? {
                let merged = &mut self.scratch.unique_directions[unique_index];
                if *merged != direction {
                    *merged = DmaDirection::Bidirectional;
                }
                self.scratch.input_slots.push(unique_index);
            } else {
                let unique_index = guard.mappings.len();
                if let Some(limit) = lease_limit
                    && unique_index >= limit.get()
                {
                    drop(guard);
                    return Err(self.lease_capacity_error(unique_index + 1));
                }
                if lease_limit.is_none() {
                    reserve_growing_unique(
                        guard.mappings,
                        &mut self.scratch.unique_directions,
                        &mut self.scratch.unique_ids,
                        &mut self.scratch.dedup_table,
                        &mut self.scratch.dedup_epoch,
                    )?;
                }
                guard.mappings.push(mapping.clone());
                self.scratch.unique_directions.push(direction);
                self.scratch.input_slots.push(unique_index);
                insert_dedup_entry(
                    &mut self.scratch.dedup_table,
                    self.scratch.dedup_epoch,
                    key,
                    unique_index,
                );
            }
        }
        guard.clear_on_drop = false;
        Ok(guard.mappings.len())
    }

    fn reserve_lease_slots(&mut self, needed: usize) -> Result<(), DmaAccessError> {
        if self.lease_limit.is_some() {
            if needed <= self.stats.free_leases {
                return Ok(());
            }
            return Err(self.lease_capacity_error(needed));
        }
        let projected = self
            .stats
            .active_leases
            .checked_add(needed)
            .ok_or(DmaError::NoMemory)?;
        let required_index_len = open_table_len(projected)?;
        if self.active_index.len() < required_index_len {
            self.rebuild_active_index(required_index_len)?;
        }
        if needed > self.stats.free_leases {
            let extra = needed - self.stats.free_leases;
            self.slots
                .try_reserve(extra)
                .map_err(|_| DmaError::NoMemory)?;
        }
        Ok(())
    }

    fn rebuild_active_index(&mut self, new_len: usize) -> Result<(), DmaError> {
        let mut table = Vec::new();
        table
            .try_reserve_exact(new_len)
            .map_err(|_| DmaError::NoMemory)?;
        table.resize(new_len, None);
        if new_len != 0 {
            let mask = new_len - 1;
            let mut cursor = self.active_head;
            while let Some(slot) = cursor {
                let record = self.record_at(slot);
                if record.mapping_prev.is_none() {
                    let key = record.mapping.access_gate_key();
                    let mut bucket = mix_key(key) & mask;
                    while table[bucket].is_some() {
                        bucket = (bucket + 1) & mask;
                    }
                    table[bucket] = Some(encode_slot(slot));
                }
                cursor = record.active_next;
            }
        }
        self.active_index = table;
        Ok(())
    }

    fn lease_capacity_error(&mut self, needed: usize) -> DmaAccessError {
        if self.stats.exhausted_slots > 0
            && needed <= self.slots.len().saturating_sub(self.stats.active_leases)
        {
            self.stats.rejected_exhausted += 1;
            DmaAccessError::IdExhausted
        } else {
            self.stats.rejected_full += 1;
            DmaAccessError::Full
        }
    }

    fn reserve_batch_slot(&mut self) -> Result<(), DmaAccessError> {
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

    fn begin_validated(
        &mut self,
        mapping: &DmaMapping,
        direction: DmaDirection,
        batch_slot: Option<usize>,
    ) -> Result<DmaAccessId, DmaAccessError> {
        mapping.check_not_quarantined()?;
        let (sibling_slot, reservation) = if let Some(existing_slot) =
            self.find_same_mapping_slot(mapping)
        {
            let existing = self.record_at(existing_slot);
            if existing.direction != DmaDirection::ToDevice || direction != DmaDirection::ToDevice {
                return Err(DmaAccessError::Busy);
            }
            // Join the epoch reservation without increasing reader count;
            // write-back shared reads still clean writes from ungated aliases.
            if mapping.shared_read_requires_clean() {
                // SAFETY: the epoch reservation is still held by the sibling
                // record, direction is a device read, no address of this
                // request has been published, and the provider preserves safety
                // alongside ungated CPU aliases.
                unsafe { mapping.sync_for_device(DmaDirection::ToDevice) };
            }
            (Some(existing_slot), None)
        } else {
            let reservation = mapping.reserve_access(direction)?;
            // SAFETY: the new reservation excludes coordinated device writers
            // and CPU sessions and admits only compatible device reads. No
            // device work using this lease has been published.
            unsafe { mapping.sync_for_device(direction) };
            (None, Some(reservation))
        };
        // Recheck after maintenance so a concurrent quarantine cannot admit a
        // new lease in the reader-epoch reuse branch.
        mapping.check_not_quarantined()?;
        let (slot, generation) = self.next_slot_identity();
        let id = DmaAccessId {
            pool_id: self.pool_id,
            slot,
            generation,
        };
        let record = DmaAccessRecord {
            id: id.clone(),
            mapping: mapping.clone(),
            direction,
            state: DmaAccessState::Active,
            reservation,
            active_prev: None,
            active_next: None,
            mapping_prev: None,
            mapping_next: None,
            batch: None,
        };
        let allocated_slot = self.allocate_slot(record);
        debug_assert_eq!(allocated_slot, slot);
        self.link_active_tail(allocated_slot);
        if let Some(existing_slot) = sibling_slot {
            self.link_mapping_sibling(existing_slot, allocated_slot);
        } else {
            self.active_index_insert(allocated_slot);
        }
        if let Some(batch_slot) = batch_slot {
            self.attach_to_batch(batch_slot, allocated_slot);
        }
        self.stats.active_leases += 1;
        self.stats.issued_leases += 1;
        Ok(id)
    }

    fn find_same_mapping_slot(&self, mapping: &DmaMapping) -> Option<usize> {
        let len = self.active_index.len();
        if len == 0 {
            return None;
        }
        let key = mapping.access_gate_key();
        let mask = len - 1;
        let mut bucket = mix_key(key) & mask;
        while let Some(encoded) = self.active_index[bucket] {
            let slot = encoded.get() - 1;
            let record = self.record_at(slot);
            if record.mapping.access_gate_key() == key && record.mapping.same_mapping(mapping) {
                return Some(slot);
            }
            bucket = (bucket + 1) & mask;
        }
        None
    }

    fn active_index_insert(&mut self, slot: usize) {
        let len = self.active_index.len();
        debug_assert!(len.is_power_of_two());
        let mask = len - 1;
        let key = self.record_at(slot).mapping.access_gate_key();
        let mut bucket = mix_key(key) & mask;
        while self.active_index[bucket].is_some() {
            bucket = (bucket + 1) & mask;
        }
        self.active_index[bucket] = Some(encode_slot(slot));
    }

    fn active_index_replace(&mut self, old_slot: usize, new_slot: usize) {
        let key = self.record_at(old_slot).mapping.access_gate_key();
        let mask = self.active_index.len() - 1;
        let target = encode_slot(old_slot);
        let replacement = encode_slot(new_slot);
        let mut bucket = mix_key(key) & mask;
        while let Some(encoded) = self.active_index[bucket] {
            if encoded == target {
                self.active_index[bucket] = Some(replacement);
                return;
            }
            bucket = (bucket + 1) & mask;
        }
        unreachable!("active mapping group head missing from index");
    }

    fn active_index_remove(&mut self, slot: usize) {
        let key = self.record_at(slot).mapping.access_gate_key();
        let mask = self.active_index.len() - 1;
        let target = encode_slot(slot);
        let mut bucket = mix_key(key) & mask;
        while let Some(encoded) = self.active_index[bucket] {
            if encoded == target {
                // Backward-shift deletion preserves probe chains without
                // accumulating tombstones across long-lived pools.
                let mut hole = bucket;
                let mut probe = (hole + 1) & mask;
                while let Some(candidate) = self.active_index[probe] {
                    let candidate_slot = candidate.get() - 1;
                    let candidate_key = self.record_at(candidate_slot).mapping.access_gate_key();
                    let ideal = mix_key(candidate_key) & mask;
                    let dist_probe = probe.wrapping_sub(ideal) & mask;
                    let dist_hole = hole.wrapping_sub(ideal) & mask;
                    if dist_hole < dist_probe {
                        self.active_index[hole] = Some(candidate);
                        self.active_index[probe] = None;
                        hole = probe;
                    }
                    probe = (probe + 1) & mask;
                }
                self.active_index[hole] = None;
                return;
            }
            bucket = (bucket + 1) & mask;
        }
        unreachable!("active mapping group head missing from index");
    }

    fn next_slot_identity(&self) -> (usize, u64) {
        match self.free_head {
            Some(slot) => (slot, self.slots[slot].next_generation),
            None => (self.slots.len(), 1),
        }
    }

    fn allocate_slot(&mut self, record: DmaAccessRecord) -> usize {
        match self.free_head {
            Some(slot) => {
                let entry = &mut self.slots[slot];
                debug_assert_eq!(record.id.slot, slot);
                debug_assert_eq!(record.id.generation, entry.next_generation);
                let SlotState::Free { next_free } = mem::replace(
                    &mut entry.state,
                    SlotState::Occupied(ManuallyDrop::new(record)),
                ) else {
                    unreachable!("free list must reference only free slots");
                };
                self.free_head = next_free;
                self.stats.free_leases -= 1;
                slot
            }
            None => {
                debug_assert!(
                    self.lease_limit.is_none(),
                    "fixed pool must reserve a free slot before allocating"
                );
                let slot = self.slots.len();
                debug_assert_eq!(record.id.slot, slot);
                debug_assert_eq!(record.id.generation, 1);
                self.slots.push(Slot {
                    next_generation: 1,
                    state: SlotState::Occupied(ManuallyDrop::new(record)),
                });
                slot
            }
        }
    }

    fn allocate_batch_slot(&mut self) -> (usize, u64) {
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

    fn link_active_tail(&mut self, slot: usize) {
        let old_tail = self.active_tail;
        let record = self.record_at_mut(slot);
        record.active_prev = old_tail;
        record.active_next = None;
        match old_tail {
            Some(tail) => self.record_at_mut(tail).active_next = Some(slot),
            None => self.active_head = Some(slot),
        }
        self.active_tail = Some(slot);
    }

    fn unlink_active(&mut self, slot: usize) {
        let (prev, next) = {
            let record = self.record_at(slot);
            (record.active_prev, record.active_next)
        };
        match prev {
            Some(prev_slot) => self.record_at_mut(prev_slot).active_next = next,
            None => self.active_head = next,
        }
        match next {
            Some(next_slot) => self.record_at_mut(next_slot).active_prev = prev,
            None => self.active_tail = prev,
        }
        let record = self.record_at_mut(slot);
        record.active_prev = None;
        record.active_next = None;
    }

    fn link_mapping_sibling(&mut self, existing_slot: usize, new_slot: usize) {
        let old_next = self.record_at(existing_slot).mapping_next;
        {
            let record = self.record_at_mut(new_slot);
            record.mapping_prev = Some(existing_slot);
            record.mapping_next = old_next;
        }
        self.record_at_mut(existing_slot).mapping_next = Some(new_slot);
        if let Some(next_slot) = old_next {
            self.record_at_mut(next_slot).mapping_prev = Some(new_slot);
        }
    }

    fn attach_to_batch(&mut self, batch_slot: usize, lease_slot: usize) {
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

    fn detach_from_batch(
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
    unsafe fn cancel_prepared(&mut self, batch_slot: usize) {
        debug_assert_eq!(self.batch_at(batch_slot).phase, BatchPhase::Prepared);
        while let Some(lease_slot) = self.batch_at(batch_slot).first_lease {
            // SAFETY: Unpublished leases have never been exposed to hardware,
            // so no device writes need invalidation back to CPU caches.
            unsafe { self.release_record(lease_slot, ReleaseKind::Unpublished, false) };
        }
        self.release_batch_slot(batch_slot, ReleaseKind::Unpublished);
        self.scratch.clear();
    }

    /// The indexed lease must have stopped, or never have been published.
    unsafe fn release_record(&mut self, slot: usize, kind: ReleaseKind, release_empty_batch: bool) {
        let (prev, next) = {
            let record = self.record_at(slot);
            (record.mapping_prev, record.mapping_next)
        };
        if let Some(sibling_slot) = prev.or(next) {
            // Only reader leases may coexist. Keep their reservation in the
            // pool until the last retires, regardless of retirement order.
            if let Some(reservation) = self.record_at_mut(slot).reservation.take() {
                debug_assert!(self.record_at(sibling_slot).reservation.is_none());
                self.record_at_mut(sibling_slot).reservation = Some(reservation);
            }
            if let Some(prev_slot) = prev {
                self.record_at_mut(prev_slot).mapping_next = next;
            }
            if let Some(next_slot) = next {
                self.record_at_mut(next_slot).mapping_prev = prev;
            }
            let record = self.record_at_mut(slot);
            record.mapping_prev = None;
            record.mapping_next = None;
            if prev.is_none() {
                self.active_index_replace(slot, sibling_slot);
            }
        } else {
            if kind == ReleaseKind::Stopped {
                // Keep the record pinned until cache ownership has transferred,
                // including if the provider panics during sync.
                let record = self.record_at(slot);
                // SAFETY: this is the last record holding the reservation, and
                // the caller proved this lease can no longer execute.
                unsafe { record.mapping.sync_for_cpu(record.direction) };
            }
            self.active_index_remove(slot);
        }
        self.unlink_active(slot);
        self.detach_from_batch(slot, release_empty_batch, kind);
        let record = self.release_slot(slot, kind);
        drop(ManuallyDrop::into_inner(record));
    }

    fn release_slot(&mut self, slot: usize, kind: ReleaseKind) -> ManuallyDrop<DmaAccessRecord> {
        let entry = &mut self.slots[slot];
        let next_state = match entry.next_generation.checked_add(1) {
            Some(next_gen) => {
                entry.next_generation = next_gen;
                let next_free = self.free_head;
                self.free_head = Some(slot);
                self.stats.free_leases += 1;
                SlotState::Free { next_free }
            }
            None => {
                self.stats.exhausted_slots += 1;
                SlotState::Exhausted
            }
        };
        let old = mem::replace(&mut entry.state, next_state);
        self.stats.active_leases -= 1;
        match kind {
            ReleaseKind::Stopped => self.stats.retired_leases += 1,
            ReleaseKind::Unpublished => self.stats.cancelled_leases += 1,
        }
        match old {
            SlotState::Occupied(record) => {
                if record.state == DmaAccessState::Quarantined {
                    self.stats.quarantined_leases -= 1;
                }
                record
            }
            SlotState::Free { .. } | SlotState::Exhausted => {
                unreachable!("releasing an unoccupied DMA access slot")
            }
        }
    }

    fn release_batch_slot(&mut self, slot: usize, kind: ReleaseKind) {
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

    fn entry_slot(&self, id: &DmaAccessId) -> Result<usize, DmaAccessError> {
        if id.pool_id != self.pool_id {
            return Err(DmaAccessError::WrongOwner);
        }
        let Some(slot) = self.slots.get(id.slot) else {
            return Err(DmaAccessError::UnknownLease);
        };
        match &slot.state {
            SlotState::Occupied(record) if record.id.generation == id.generation => Ok(id.slot),
            SlotState::Occupied(_) | SlotState::Free { .. } | SlotState::Exhausted => {
                Err(DmaAccessError::UnknownLease)
            }
        }
    }

    fn entry_slot_mut(&mut self, id: &DmaAccessId) -> Result<usize, DmaAccessError> {
        match self.entry_slot(id) {
            Ok(slot) => Ok(slot),
            Err(error @ DmaAccessError::WrongOwner) => {
                self.stats.rejected_wrong_owner += 1;
                Err(error)
            }
            Err(error) => {
                self.stats.rejected_stale_or_unknown += 1;
                Err(error)
            }
        }
    }

    fn batch_slot_for_retire(&mut self, batch: &PublishedBatch) -> Result<usize, DmaAccessError> {
        if batch.pool_id != self.pool_id {
            self.stats.rejected_wrong_owner += 1;
            return Err(DmaAccessError::WrongOwner);
        }
        let valid = self.batches.get(batch.slot).is_some_and(|slot| {
            matches!(
                &slot.state,
                BatchSlotState::Occupied(record)
                    if record.generation == batch.generation
                        && record.phase == BatchPhase::Published
                        && record.remaining_leases == record.initial_leases
            )
        });
        if valid {
            Ok(batch.slot)
        } else {
            self.stats.rejected_stale_or_unknown += 1;
            Err(DmaAccessError::UnknownLease)
        }
    }

    fn record_at(&self, slot: usize) -> &DmaAccessRecord {
        match &self.slots[slot].state {
            SlotState::Occupied(record) => record,
            SlotState::Free { .. } | SlotState::Exhausted => {
                unreachable!("expected occupied DMA access slot")
            }
        }
    }

    fn record_at_mut(&mut self, slot: usize) -> &mut DmaAccessRecord {
        match &mut self.slots[slot].state {
            SlotState::Occupied(record) => record,
            SlotState::Free { .. } | SlotState::Exhausted => {
                unreachable!("expected occupied DMA access slot")
            }
        }
    }

    fn batch_at(&self, slot: usize) -> &BatchRecord {
        match &self.batches[slot].state {
            BatchSlotState::Occupied(record) => record,
            BatchSlotState::Free { .. } | BatchSlotState::Exhausted => {
                unreachable!("expected occupied DMA batch slot")
            }
        }
    }

    fn batch_at_mut(&mut self, slot: usize) -> &mut BatchRecord {
        match &mut self.batches[slot].state {
            BatchSlotState::Occupied(record) => record,
            BatchSlotState::Free { .. } | BatchSlotState::Exhausted => {
                unreachable!("expected occupied DMA batch slot")
            }
        }
    }
}

impl Drop for DmaAccessPool {
    fn drop(&mut self) {
        if self.stats.active_leases != 0 || self.stats.active_batches != 0 {
            // Fail closed if the caller abandons the pool. In normal shutdown
            // this pool is retained and drained using real stop evidence.
            // ManuallyDrop retains both the mapping and its reservation.
            log::error!(
                "abandoned DMA access pool {} for {:?}: retaining {} unretired leases and {} \
                 active batches",
                self.pool_id.get(),
                self.info().domain(),
                self.stats.active_leases,
                self.stats.active_batches,
            );
        }
    }
}

/// Monotonic pool identity that is never reused across pool instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PoolId(NonZeroUsize);

impl PoolId {
    fn reserve() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .expect("DMA access pool identifiers are exhausted");
        Self(NonZeroUsize::new(id).expect("pool identity starts at one"))
    }

    const fn get(self) -> u64 {
        self.0.get() as u64
    }
}

struct Slot {
    next_generation: u64,
    state: SlotState,
}

enum SlotState {
    Free { next_free: Option<usize> },
    Occupied(ManuallyDrop<DmaAccessRecord>),
    Exhausted,
}

struct BatchSlot {
    next_generation: u64,
    state: BatchSlotState,
}

enum BatchSlotState {
    Free { next_free: Option<usize> },
    Occupied(BatchRecord),
    Exhausted,
}

#[derive(Debug)]
struct BatchRecord {
    generation: u64,
    phase: BatchPhase,
    first_lease: Option<usize>,
    initial_leases: usize,
    remaining_leases: usize,
}

impl BatchRecord {
    const fn new_prepared(generation: u64) -> Self {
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
enum BatchPhase {
    Prepared,
    Published,
}

#[derive(Debug, Clone, Copy)]
struct BatchLink {
    batch_slot: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

#[derive(Clone, Copy)]
struct DedupBucket {
    epoch: u64,
    key: usize,
    unique_index: usize,
}

impl DedupBucket {
    const EMPTY: Self = Self {
        epoch: 0,
        key: 0,
        unique_index: 0,
    };
}

struct BatchScratch {
    input_slots: Vec<usize>,
    unique_mappings: Vec<DmaMapping>,
    unique_directions: Vec<DmaDirection>,
    unique_ids: Vec<DmaAccessId>,
    dedup_table: Vec<DedupBucket>,
    dedup_epoch: u64,
}

impl BatchScratch {
    const fn empty() -> Self {
        Self {
            input_slots: Vec::new(),
            unique_mappings: Vec::new(),
            unique_directions: Vec::new(),
            unique_ids: Vec::new(),
            dedup_table: Vec::new(),
            dedup_epoch: 0,
        }
    }

    fn with_capacity(max_inputs: usize, max_unique: usize) -> Result<Self, DmaError> {
        let mut scratch = Self::empty();
        scratch
            .input_slots
            .try_reserve_exact(max_inputs)
            .map_err(|_| DmaError::NoMemory)?;
        scratch
            .unique_mappings
            .try_reserve_exact(max_unique)
            .map_err(|_| DmaError::NoMemory)?;
        scratch
            .unique_directions
            .try_reserve_exact(max_unique)
            .map_err(|_| DmaError::NoMemory)?;
        scratch
            .unique_ids
            .try_reserve_exact(max_unique)
            .map_err(|_| DmaError::NoMemory)?;
        let table_len = open_table_len(max_unique)?;
        scratch
            .dedup_table
            .try_reserve_exact(table_len)
            .map_err(|_| DmaError::NoMemory)?;
        scratch.dedup_table.resize(table_len, DedupBucket::EMPTY);
        Ok(scratch)
    }

    fn clear(&mut self) {
        self.input_slots.clear();
        self.unique_mappings.clear();
        self.unique_directions.clear();
        self.unique_ids.clear();
    }

    fn reset_dedup(&mut self) {
        match self.dedup_epoch.checked_add(1) {
            Some(next) => self.dedup_epoch = next,
            None => {
                for bucket in &mut self.dedup_table {
                    bucket.epoch = 0;
                }
                self.dedup_epoch = 1;
            }
        }
    }
}

struct UniqueMappingsGuard<'a> {
    mappings: &'a mut Vec<DmaMapping>,
    clear_on_drop: bool,
}

impl Drop for UniqueMappingsGuard<'_> {
    fn drop(&mut self) {
        if self.clear_on_drop {
            self.mappings.clear();
        }
    }
}

#[derive(Default)]
struct PoolCounters {
    active_leases: usize,
    free_leases: usize,
    exhausted_slots: usize,
    quarantined_leases: usize,
    active_batches: usize,
    free_batches: usize,
    exhausted_batches: usize,
    issued_leases: u64,
    retired_leases: u64,
    cancelled_leases: u64,
    published_batches: u64,
    retired_batches: u64,
    cancelled_batches: u64,
    rejected_closed: u64,
    rejected_full: u64,
    rejected_input_limit: u64,
    rejected_exhausted: u64,
    rejected_stale_or_unknown: u64,
    rejected_wrong_owner: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReleaseKind {
    /// No device writes need synchronization; invalidation could discard CPU writes.
    Unpublished,
    Stopped,
}

struct Records<'a> {
    slots: &'a [Slot],
    next: Option<usize>,
    remaining: usize,
}

impl<'a> Iterator for Records<'a> {
    type Item = &'a DmaAccessRecord;

    fn next(&mut self) -> Option<Self::Item> {
        let slot = self.next?;
        let SlotState::Occupied(record) = &self.slots[slot].state else {
            unreachable!("active list must reference only occupied slots");
        };
        self.next = record.active_next;
        self.remaining -= 1;
        Some(record)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for Records<'_> {}

fn validate_mapping_against(
    closed: bool,
    scope: &Arc<DeviceDma>,
    mapping: &DmaMapping,
    direction: DmaDirection,
) -> Result<(), DmaAccessError> {
    if closed {
        return Err(DmaAccessError::Closed);
    }
    mapping.check_not_quarantined()?;
    if !mapping.belongs_to(scope) {
        return Err(DmaAccessError::WrongOwner);
    }
    let allowed = mapping.direction();
    if allowed != direction && allowed != DmaDirection::Bidirectional {
        return Err(DmaAccessError::Direction {
            allowed,
            requested: direction,
        });
    }
    validate_segments(scope.info().constraints(), mapping.segments())?;
    Ok(())
}

fn find_dedup_entry(
    table: &[DedupBucket],
    epoch: u64,
    unique_mappings: &[DmaMapping],
    key: usize,
    mapping: &DmaMapping,
) -> Result<Option<usize>, DmaAccessError> {
    if table.is_empty() {
        return Ok(None);
    }
    let mask = table.len() - 1;
    let mut bucket_index = mix_key(key) & mask;
    loop {
        let bucket = table[bucket_index];
        if bucket.epoch != epoch {
            return Ok(None);
        }
        if bucket.key == key {
            let existing = &unique_mappings[bucket.unique_index];
            if existing.shares_access_gate(mapping) {
                if !existing.same_mapping(mapping) {
                    return Err(DmaAccessError::InvalidArgument(
                        "batch contains distinct views of one backing",
                    ));
                }
                return Ok(Some(bucket.unique_index));
            }
        }
        bucket_index = (bucket_index + 1) & mask;
    }
}

fn insert_dedup_entry(table: &mut [DedupBucket], epoch: u64, key: usize, unique_index: usize) {
    debug_assert!(table.len().is_power_of_two());
    let mask = table.len() - 1;
    let mut bucket_index = mix_key(key) & mask;
    while table[bucket_index].epoch == epoch {
        bucket_index = (bucket_index + 1) & mask;
    }
    table[bucket_index] = DedupBucket {
        epoch,
        key,
        unique_index,
    };
}

fn reserve_growing_unique(
    unique_mappings: &mut Vec<DmaMapping>,
    unique_directions: &mut Vec<DmaDirection>,
    unique_ids: &mut Vec<DmaAccessId>,
    dedup_table: &mut Vec<DedupBucket>,
    dedup_epoch: &mut u64,
) -> Result<(), DmaError> {
    if unique_mappings.len() == unique_mappings.capacity() {
        unique_mappings
            .try_reserve(1)
            .map_err(|_| DmaError::NoMemory)?;
    }
    if unique_directions.len() == unique_directions.capacity() {
        unique_directions
            .try_reserve(1)
            .map_err(|_| DmaError::NoMemory)?;
    }
    let next_unique = unique_mappings
        .len()
        .checked_add(1)
        .ok_or(DmaError::NoMemory)?;
    // IDs are pushed only in the second pass, after reservations start.
    unique_ids
        .try_reserve(next_unique)
        .map_err(|_| DmaError::NoMemory)?;
    let required = next_unique.checked_mul(2).ok_or(DmaError::NoMemory)?;
    if dedup_table.len() < required {
        let new_len = if dedup_table.is_empty() {
            open_table_len(next_unique)?.max(4)
        } else {
            dedup_table.len().checked_mul(2).ok_or(DmaError::NoMemory)?
        };
        let mut rebuilt = Vec::new();
        rebuilt
            .try_reserve_exact(new_len)
            .map_err(|_| DmaError::NoMemory)?;
        rebuilt.resize(new_len, DedupBucket::EMPTY);
        for (index, mapping) in unique_mappings.iter().enumerate() {
            insert_dedup_entry(&mut rebuilt, 1, mapping.access_gate_key(), index);
        }
        *dedup_table = rebuilt;
        *dedup_epoch = 1;
    }
    Ok(())
}

fn preallocate_lease_slots(count: usize) -> Result<Vec<Slot>, DmaError> {
    let mut slots = Vec::new();
    slots
        .try_reserve_exact(count)
        .map_err(|_| DmaError::NoMemory)?;
    for index in 0..count {
        slots.push(Slot {
            next_generation: 1,
            state: SlotState::Free {
                next_free: (index + 1 < count).then_some(index + 1),
            },
        });
    }
    Ok(slots)
}

fn preallocate_active_index(count: usize) -> Result<Vec<Option<NonZeroUsize>>, DmaError> {
    let table_len = open_table_len(count)?;
    let mut table = Vec::new();
    table
        .try_reserve_exact(table_len)
        .map_err(|_| DmaError::NoMemory)?;
    table.resize(table_len, None);
    Ok(table)
}

fn preallocate_batch_slots(count: usize) -> Result<Vec<BatchSlot>, DmaError> {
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

fn open_table_len(entries: usize) -> Result<usize, DmaError> {
    if entries == 0 {
        return Ok(0);
    }
    entries
        .checked_mul(2)
        .and_then(usize::checked_next_power_of_two)
        .ok_or(DmaError::NoMemory)
}

fn encode_slot(slot: usize) -> NonZeroUsize {
    NonZeroUsize::new(slot + 1).expect("DMA access slot index overflow")
}

const fn mix_key(key: usize) -> usize {
    // Arc pointers are aligned, so mix high bits into low bits before masking.
    #[cfg(target_pointer_width = "64")]
    {
        let mut x = key as u64;
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        x as usize
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        let mut x = key as u32;
        x ^= x >> 16;
        x = x.wrapping_mul(0x7feb_352d);
        x ^= x >> 15;
        x = x.wrapping_mul(0x846c_a68b);
        x ^= x >> 16;
        x as usize
    }
}
