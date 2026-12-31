use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    fmt,
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{
    DeviceDma, DmaDeviceInfo, DmaDirection, DmaError, DmaMapping, DmaMappingBacking, DmaSegment,
    mapping::{MemoryReservation, validate_segments},
};

mod batch;
mod dedup;
mod index;
mod slots;

pub use batch::{PreparedBatch, PublishedBatch, RetireBatchError};
#[cfg(test)]
use batch::BatchSlotState;
use batch::{BatchLink, BatchSlot, preallocate_batch_slots};
use dedup::BatchScratch;
#[cfg(test)]
use dedup::DedupBucket;
#[cfg(test)]
use slots::SlotState;
use slots::{Records, Slot, preallocate_active_index, preallocate_lease_slots};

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
    /// Total nonempty batches published to the device session.
    pub published_batches: u64,
    /// Total nonempty batches retired after stop (including drained lost batches).
    pub retired_batches: u64,
    /// Total nonempty prepared batches rolled back before publication.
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

    /// Number of leases the pool can retain without growing its allocation.
    /// For a fixed pool this is also the admission limit.
    pub const fn capacity(&self) -> usize {
        match self.lease_limit {
            Some(limit) => limit.get(),
            None => self.slots.capacity(),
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
