use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    fmt,
    mem::{self, ManuallyDrop},
    num::NonZeroUsize,
};

use crate::{
    DeviceDma, DmaDeviceInfo, DmaDirection, DmaError, DmaMapping, DmaMappingBacking, DmaSegment,
    mapping::{MemoryReservation, validate_segments},
};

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
    /// The fixed-capacity pool holds no free record slot for another lease.
    #[error("DMA access slots are exhausted")]
    Full,
    /// The generation no longer accepts new mappings or leases.
    #[error("device generation is closed to new DMA access")]
    Closed,
    /// The device generation has no serial number left for another lease.
    #[error("no more lease IDs in this device generation")]
    IdExhausted,
    /// This pool never issued the lease ID, or the lease already retired.
    #[error("DMA access has already retired or was never issued")]
    UnknownLease,
    /// The lease is quarantined, so its addresses must not be used again.
    #[error("DMA access is quarantined")]
    Quarantined,
}

/// Identifies one DMA access, never another access or an entire device.
/// Cloning or dropping the ID does not create or end a lease.
#[derive(Clone)]
#[must_use = "retain the ID to identify the hardware access when it stops"]
pub struct DmaAccessId {
    scope: Arc<DeviceDma>,
    serial: u64,
}

impl DmaAccessId {
    /// Serial number for diagnostics, unique only within the issuing owner.
    pub const fn serial(&self) -> u64 {
        self.serial
    }
}

impl fmt::Debug for DmaAccessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DmaAccessId").field(&self.serial).finish()
    }
}

impl PartialEq for DmaAccessId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.scope, &other.scope) && self.serial == other.serial
    }
}

impl Eq for DmaAccessId {}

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

/// Access and quarantine records for one device owner/generation.
///
/// A pool belongs to one device generation, even for direct devices sharing
/// an address domain. Own and advance it in task context. Choose fixed capacity for
/// bounded queues or growing capacity for resources without a fixed limit.
/// In either case admission ensures the lease has a slot before publishing
/// work. Failure to stop the device requires retaining the closed pool
/// (possibly outside the device object) until the leases can be retired.
/// Recreating a pool does not revoke hardware access or discharge that duty.
pub struct DmaAccessPool {
    scope: Arc<DeviceDma>,
    entries: Vec<ManuallyDrop<DmaAccessRecord>>,
    limit: Option<NonZeroUsize>,
    last_serial: u64,
    closed: bool,
}

/// Leases prepared together, with addresses indexed by the input requests.
#[must_use = "dropping an unpublished batch rolls back its leases"]
pub struct PreparedBatch<'a> {
    pool: &'a mut DmaAccessPool,
    input_slots: Vec<usize>,
    ids: Vec<DmaAccessId>,
}

/// The retirement token for one published batch in one pool generation.
///
/// Dropping the token does not retire anything. The pool retains the records,
/// storage and reservations until there is evidence that the device stopped.
#[must_use = "retain the token to retire the batch once DMA has stopped"]
pub struct PublishedBatch {
    scope: Arc<DeviceDma>,
    ids: Vec<DmaAccessId>,
}

impl PreparedBatch<'_> {
    /// Returns the segments corresponding to the original request at `index`.
    ///
    /// Do not give hardware access to these addresses before the device
    /// session holds the published token.
    pub fn segments(&self, index: usize) -> Result<&[DmaSegment], DmaAccessError> {
        let slot = *self
            .input_slots
            .get(index)
            .ok_or(DmaAccessError::InvalidArgument("batch request index"))?;
        self.pool.segments(&self.ids[slot])
    }

    /// Transfers responsibility for these leases to the device session.
    ///
    /// The session must retain the returned token before any action that can
    /// start DMA. This method does not issue a barrier or start hardware.
    pub fn publish(mut self) -> PublishedBatch {
        PublishedBatch {
            scope: Arc::clone(&self.pool.scope),
            ids: mem::take(&mut self.ids),
        }
    }
}

impl Drop for PreparedBatch<'_> {
    fn drop(&mut self) {
        for id in self.ids.iter().rev() {
            // SAFETY: Published IDs were moved to the device session's
            // token, so the IDs remaining here were not published.
            unsafe { self.pool.cancel_prepared(id) };
        }
    }
}

impl DmaAccessPool {
    /// Preallocates retention slots, so moving active leases to quarantine
    /// never needs more memory or fails because of capacity.
    pub fn new(device: DeviceDma, capacity: NonZeroUsize) -> Result<Self, DmaError> {
        let mut pool = Self::new_growing(device);
        pool.entries
            .try_reserve_exact(capacity.get())
            .map_err(|_| DmaError::NoMemory)?;
        pool.limit = Some(capacity);
        Ok(pool)
    }

    /// Creates a pool with no fixed lease limit. Admission reserves space as
    /// needed and returns `DmaError::NoMemory` on allocation failure.
    /// Retirement and quarantine do not require more slots.
    pub fn new_growing(device: DeviceDma) -> Self {
        Self {
            scope: Arc::new(device),
            entries: Vec::new(),
            limit: None,
            last_serial: 0,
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
        match self.limit {
            Some(limit) => limit.get(),
            None => self.entries.capacity(),
        }
    }

    /// Whether the pool has stopped accepting new mappings and leases.
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Iterates over the leases this pool still retains.
    pub fn records(&self) -> impl ExactSizeIterator<Item = &DmaAccessRecord> {
        self.entries.iter().map(|entry| &**entry)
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

    /// Check whether this generation may accept a mapping with the requested
    /// direction. Does not acquire a lease, publish DMA addresses, reserve
    /// capacity, or establish that access is currently conflict-free.
    pub fn validate_mapping(
        &self,
        mapping: &DmaMapping,
        direction: DmaDirection,
    ) -> Result<(), DmaAccessError> {
        self.check_open()?;
        mapping.check_not_quarantined()?;
        if !mapping.belongs_to(&self.scope) {
            return Err(DmaAccessError::WrongOwner);
        }
        let allowed = mapping.direction();
        if allowed != direction && allowed != DmaDirection::Bidirectional {
            return Err(DmaAccessError::Direction {
                allowed,
                requested: direction,
            });
        }
        validate_segments(self.scope.info().constraints(), mapping.segments())?;
        Ok(())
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
    /// Additional reads of this same mapping can coexist. Byte-exclusive
    /// storage reuses the epoch transition, because its reservation keeps CPU
    /// writers out, while a write-back shared read behind a non-coherent device
    /// cleans again for every new request: an ungated userspace alias may write
    /// while the earlier read lease is still live, so the new request cannot
    /// rely on the user having synchronized. Writes and every other mapping of
    /// the same storage are excluded until the epoch's last lease retires,
    /// except that device reads of shared bytes may run beside reads of the
    /// same storage in other mappings and pools that share the gate. The lease
    /// does not exclude ungated CPU aliases of shared byte mappings.
    ///
    /// Once issued, the lease retains the mapping independently of the
    /// caller's handles. If publication is abandoned, retire it with proof
    /// that no device has seen (or can see) the abandoned work.
    pub fn begin_access(
        &mut self,
        mapping: &DmaMapping,
        direction: DmaDirection,
    ) -> Result<DmaAccessId, DmaAccessError> {
        self.validate_mapping(mapping, direction)?;
        self.reserve_slots(1)?;
        self.begin_validated(mapping, direction)
    }

    /// Validates and prepares a set of accesses before any can be published.
    ///
    /// Repeated handles to the same mapping share one lease with the union of
    /// their requested directions. Distinct views of the same backing are
    /// rejected, even when their addresses look equal.
    pub fn prepare_batch(
        &mut self,
        requests: &[(&DmaMapping, DmaDirection)],
    ) -> Result<PreparedBatch<'_>, DmaAccessError> {
        self.check_open()?;
        let plan = self.plan_batch(requests)?;
        self.reserve_slots(plan.unique.len())?;
        let mut ids = Vec::new();
        ids.try_reserve_exact(plan.unique.len())
            .map_err(|_| DmaError::NoMemory)?;
        let mut prepared = PreparedBatch {
            pool: self,
            input_slots: plan.input_slots,
            ids,
        };
        for (mapping, direction) in plan.unique {
            let id = prepared.pool.begin_validated(mapping, direction)?;
            prepared.ids.push(id);
        }
        Ok(prepared)
    }

    /// Returns the live lease's device-visible segments in logical byte order.
    ///
    /// A driver must use these segments only for this lease, respect its
    /// direction, bounds and ordering barriers, and associate any publication
    /// with real access-specific completion or retirement evidence. A copied
    /// address cannot be used for new work after the owner closes.
    pub fn segments(&self, id: &DmaAccessId) -> Result<&[DmaSegment], DmaAccessError> {
        let entry = &self.entries[self.entry_index(id)?];
        if entry.state == DmaAccessState::Quarantined {
            return Err(DmaAccessError::Quarantined);
        }
        self.check_open()?;
        Ok(entry.mapping.segments())
    }

    /// Retires all accesses in the published batch after confirmed stop.
    ///
    /// A token from another generation cannot retire this pool's accesses.
    /// The issuing pool continues to retain any unretired records, even if
    /// the token is consumed by an unsuccessful retirement attempt.
    ///
    /// # Safety
    ///
    /// The caller must prove that every hardware access covered by the exact
    /// batch has ended and cannot restart, with the device's required ordering
    /// and in-flight DMA drained. Closing or quarantining the pool, a timeout
    /// or a pending reset is not stop evidence.
    pub unsafe fn retire_batch_after_stop(
        &mut self,
        batch: PublishedBatch,
    ) -> Result<(), DmaAccessError> {
        if !Arc::ptr_eq(&self.scope, &batch.scope) {
            return Err(DmaAccessError::WrongOwner);
        }
        for id in &batch.ids {
            self.entry_index(id)?;
        }
        for id in &batch.ids {
            // SAFETY: The caller proved stop for every lease in this exact
            // batch. All the IDs were checked before changing any records.
            unsafe { self.retire_after_stop(id)? };
        }
        Ok(())
    }

    /// Retires one active or quarantined lease. Any required synchronization
    /// for CPU ownership happens before releasing the last reservation. No
    /// byte contents or operation success are implied by recovering a
    /// quarantined mapping.
    ///
    /// # Safety
    ///
    /// The caller must prove that every hardware access covered by this exact
    /// lease has ended and cannot restart, with the device's required
    /// completion ordering. For example, use validated command completion,
    /// actual scanout retirement, proof of non-publication, or confirmed
    /// device stop/bus isolation including draining in-flight DMA.
    /// In particular, timeout, lost device state, a submitted reset, or
    /// revocation that has not stopped previously issued DMA is insufficient.
    pub unsafe fn retire_after_stop(&mut self, id: &DmaAccessId) -> Result<(), DmaAccessError> {
        let index = self.entry_index(id)?;
        // SAFETY: The checked ID names the lease this caller proved stopped.
        unsafe { self.release_record(index, ReleaseKind::Stopped) };
        Ok(())
    }

    fn check_open(&self) -> Result<(), DmaAccessError> {
        if self.closed {
            Err(DmaAccessError::Closed)
        } else {
            Ok(())
        }
    }

    fn reserve_slots(&mut self, count: usize) -> Result<(), DmaAccessError> {
        if self
            .limit
            .is_some_and(|limit| count > limit.get() - self.entries.len())
        {
            return Err(DmaAccessError::Full);
        }
        let serials = u64::try_from(count).map_err(|_| DmaAccessError::IdExhausted)?;
        self.last_serial
            .checked_add(serials)
            .ok_or(DmaAccessError::IdExhausted)?;
        self.entries
            .try_reserve(count)
            .map_err(|_| DmaError::NoMemory)?;
        Ok(())
    }

    fn begin_validated(
        &mut self,
        mapping: &DmaMapping,
        direction: DmaDirection,
    ) -> Result<DmaAccessId, DmaAccessError> {
        mapping.check_not_quarantined()?;
        let serial = self
            .last_serial
            .checked_add(1)
            .ok_or(DmaAccessError::IdExhausted)?;
        let reservation = if let Some(entry) =
            self.records().find(|e| e.mapping.same_mapping(mapping))
        {
            if entry.direction != DmaDirection::ToDevice || direction != DmaDirection::ToDevice {
                return Err(DmaAccessError::Busy);
            }
            // This request joins the epoch's reservation instead of taking a
            // new one, so shared bytes keep the same reader count and the
            // leases already running are untouched.
            if mapping.shared_read_requires_clean() {
                // SAFETY: the epoch reservation is still held by the sibling
                // record, the direction is a device read, no address of this
                // request has been published, and the provider keeps the bytes
                // safe while an ungated CPU alias writes.
                unsafe { mapping.sync_for_device(DmaDirection::ToDevice) };
            }
            None
        } else {
            let reservation = mapping.reserve_access(direction)?;
            // SAFETY: the new reservation excludes every coordinated device
            // writer and CPU session and admits only compatible device reads.
            // Ungated CPU aliases of shared bytes may still write, which the
            // provider's contract covers. No device work using this lease has
            // been published, and the direction was checked.
            unsafe { mapping.sync_for_device(direction) };
            Some(reservation)
        };
        // Recheck after maintenance so a concurrent quarantine cannot admit a
        // new lease in the reader-epoch reuse branch.
        mapping.check_not_quarantined()?;
        let id = DmaAccessId {
            scope: Arc::clone(&self.scope),
            serial,
        };
        self.entries.push(ManuallyDrop::new(DmaAccessRecord {
            id: id.clone(),
            mapping: mapping.clone(),
            direction,
            state: DmaAccessState::Active,
            reservation,
        }));
        self.last_serial = serial;
        Ok(id)
    }

    fn plan_batch<'a>(
        &self,
        requests: &[(&'a DmaMapping, DmaDirection)],
    ) -> Result<BatchPlan<'a>, DmaAccessError> {
        let mut plan = BatchPlan {
            unique: Vec::new(),
            input_slots: Vec::new(),
        };
        plan.unique
            .try_reserve_exact(requests.len())
            .map_err(|_| DmaError::NoMemory)?;
        plan.input_slots
            .try_reserve_exact(requests.len())
            .map_err(|_| DmaError::NoMemory)?;
        for &(mapping, direction) in requests {
            self.validate_mapping(mapping, direction)?;
            if let Some(index) = plan
                .unique
                .iter()
                .position(|(other, _)| other.shares_access_gate(mapping))
            {
                let (other, merged) = &mut plan.unique[index];
                if !other.same_mapping(mapping) {
                    return Err(DmaAccessError::InvalidArgument(
                        "batch contains distinct views of one backing",
                    ));
                }
                if *merged != direction {
                    *merged = DmaDirection::Bidirectional;
                }
                plan.input_slots.push(index);
            } else {
                plan.input_slots.push(plan.unique.len());
                plan.unique.push((mapping, direction));
            }
        }
        Ok(plan)
    }

    /// The caller must still own this lease in an unpublished batch.
    unsafe fn cancel_prepared(&mut self, id: &DmaAccessId) {
        match self.entry_index(id) {
            // SAFETY: The caller still holds the work unpublished. There are
            // no device writes to make visible on behalf of this lease.
            Ok(index) => unsafe { self.release_record(index, ReleaseKind::Unpublished) },
            Err(error) => {
                self.quarantine();
                log::error!("could not roll back prepared DMA access: {error}");
            }
        }
    }

    /// Closes this generation and marks all outstanding leases for isolation.
    /// No reservation, address mapping or backing owner is released.
    ///
    /// This pool-local quarantine stays recoverable after confirmed hardware
    /// stop. Call [`Self::quarantine_backings`] for terminal device faults that
    /// must also block every other device view and CPU access sharing the gate.
    pub fn quarantine(&mut self) {
        self.close();
        for entry in &mut self.entries {
            entry.state = DmaAccessState::Quarantined;
        }
    }

    /// Closes this generation, marks all outstanding leases for isolation, and
    /// terminally quarantines every record's backing access gate.
    ///
    /// Idempotent. No reservation, address mapping, or backing owner is
    /// released, and existing leases remain intact until retired.
    pub fn quarantine_backings(&mut self) {
        self.quarantine();
        for entry in &self.entries {
            entry.mapping.quarantine_backing();
        }
    }

    /// Blocks new publication/admission. Does not imply that DMA has stopped.
    pub fn close(&mut self) {
        self.closed = true;
    }

    fn entry_index(&self, id: &DmaAccessId) -> Result<usize, DmaAccessError> {
        if !Arc::ptr_eq(&self.scope, &id.scope) {
            return Err(DmaAccessError::WrongOwner);
        }
        self.records()
            .position(|entry| entry.id.serial == id.serial)
            .ok_or(DmaAccessError::UnknownLease)
    }

    /// The indexed lease must have stopped, or never have been published.
    unsafe fn release_record(&mut self, index: usize, kind: ReleaseKind) {
        let entry = &self.entries[index];
        let sibling = self.entries.iter().enumerate().find_map(|(i, other)| {
            (i != index && entry.mapping.same_mapping(&other.mapping)).then_some(i)
        });
        if let Some(sibling) = sibling {
            // Only reader leases may coexist. Keep their reservation in the
            // pool until the last retires, regardless of retirement order.
            if let Some(reservation) = self.entries[index].reservation.take() {
                self.entries[sibling].reservation = Some(reservation);
            }
        } else if kind == ReleaseKind::Stopped {
            // Keep the record pinned until cache ownership has transferred,
            // including if the provider panics during sync.
            // SAFETY: this is the last record and still holds the
            // reservation; the caller proved this lease can no longer run.
            unsafe { entry.mapping.sync_for_cpu(entry.direction) };
        }
        drop(ManuallyDrop::into_inner(self.entries.swap_remove(index)));
    }
}

struct BatchPlan<'a> {
    unique: Vec<(&'a DmaMapping, DmaDirection)>,
    input_slots: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReleaseKind {
    /// No device writes need synchronization; invalidation could discard CPU writes.
    Unpublished,
    Stopped,
}

impl Drop for DmaAccessPool {
    fn drop(&mut self) {
        if !self.entries.is_empty() {
            // Fail closed if the caller abandons the pool. In normal shutdown
            // this pool is retained and drained using real stop evidence.
            // ManuallyDrop retains both the mapping and its reservation.
            log::error!(
                "abandoned DMA access pool for {:?}: retaining {} unretired leases",
                self.info().domain(),
                self.entries.len(),
            );
        }
    }
}
