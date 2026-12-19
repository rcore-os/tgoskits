use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{fmt, mem::ManuallyDrop, num::NonZeroUsize};

use crate::{
    DeviceDma, DmaDeviceInfo, DmaDirection, DmaError, DmaMapping, DmaMappingBacking, DmaSegment,
    DmaSharedMappingBacking, mapping::MemoryReservation,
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
    /// The storage already holds a conflicting CPU or device reservation.
    #[error("DMA storage has a conflicting CPU or device reservation")]
    Busy,
    /// The mapping has no CPU byte view of its own: only owned storage can
    /// lend its bytes to the CPU.
    #[error("CPU byte access is not supported for this mapping")]
    CpuAccessUnsupported,
    /// The pool holds no free record slot for another lease.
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

/// Bounded access and quarantine records for one device owner/generation.
///
/// Create one pool per generation, even for direct devices sharing an address
/// domain. Own and advance it in task context. Reserve enough slots for all
/// pending, current and retiring uses before making addresses visible to
/// hardware. Failure to stop the device requires retaining the closed pool
/// (possibly outside the device object) until the leases can be retired.
/// Recreating a pool does not revoke hardware access or discharge that duty.
pub struct DmaAccessPool {
    scope: Arc<DeviceDma>,
    entries: Vec<ManuallyDrop<DmaAccessRecord>>,
    capacity: usize,
    last_serial: u64,
    closed: bool,
}

impl DmaAccessPool {
    /// Preallocates retention slots, so moving active leases to quarantine
    /// never needs more memory or fails because of capacity.
    pub fn new(device: DeviceDma, capacity: NonZeroUsize) -> Result<Self, DmaError> {
        let capacity = capacity.get();
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(capacity)
            .map_err(|_| DmaError::NoMemory)?;
        Ok(Self {
            scope: Arc::new(device),
            entries,
            capacity,
            last_serial: 0,
            closed: false,
        })
    }

    /// Device metadata the pool was created for.
    pub fn info(&self) -> DmaDeviceInfo {
        self.scope.info()
    }

    /// Number of leases the pool can retain at the same time.
    pub const fn capacity(&self) -> usize {
        self.capacity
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

    /// Adopts a persistent, shared byte mapping for this device generation.
    ///
    /// Hardware access uses the same leases and quarantine as exclusive
    /// mappings. Device reads of the same real storage can hold leases at the
    /// same time, even through another pool; writes and CPU access still need
    /// the storage alone. The pool runs the cache maintenance the provider
    /// reports, but the gate neither fences nor excludes independently mapped
    /// CPU access.
    ///
    /// # Safety
    ///
    /// The segments must be accessible by this exact device generation with
    /// the reported CPU memory type, coherency and permissions. The backing must
    /// report this generation's own capability: an equal address domain,
    /// coherency and constraint set describe another capability as well, so
    /// metadata alone does not prove accessibility and such an import is
    /// refused. The caller must not import a mapping already exposed to
    /// hardware without tracking that access.
    pub unsafe fn import_shared_mapping(
        &self,
        backing: Box<dyn DmaSharedMappingBacking>,
    ) -> Result<DmaMapping, DmaAccessError> {
        self.check_open()?;
        DmaMapping::import_shared(&self.scope, backing)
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
        Ok(())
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
        if self.entries.len() == self.capacity {
            return Err(DmaAccessError::Full);
        }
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
            // provider's contract covers. No address has been issued for this
            // epoch, and the direction was checked.
            unsafe { mapping.sync_for_device(direction) };
            Some(reservation)
        };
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

    /// Blocks new publication/admission. Does not imply that DMA has stopped.
    pub fn close(&mut self) {
        self.closed = true;
    }

    /// Closes this generation and marks all outstanding leases for isolation.
    /// No reservation, address mapping or backing owner is released.
    pub fn quarantine(&mut self) {
        self.close();
        for entry in &mut self.entries {
            entry.state = DmaAccessState::Quarantined;
        }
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
        } else {
            // Keep the record pinned until cache ownership has transferred,
            // including if the provider panics during sync.
            // SAFETY: this is the last record and still holds the
            // reservation; the caller proved this lease can no longer run.
            unsafe { entry.mapping.sync_for_cpu(entry.direction) };
        }
        drop(ManuallyDrop::into_inner(self.entries.swap_remove(index)));
        Ok(())
    }

    fn check_open(&self) -> Result<(), DmaAccessError> {
        if self.closed {
            Err(DmaAccessError::Closed)
        } else {
            Ok(())
        }
    }

    fn entry_index(&self, id: &DmaAccessId) -> Result<usize, DmaAccessError> {
        if !Arc::ptr_eq(&self.scope, &id.scope) {
            return Err(DmaAccessError::WrongOwner);
        }
        self.records()
            .position(|entry| entry.id.serial == id.serial)
            .ok_or(DmaAccessError::UnknownLease)
    }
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
