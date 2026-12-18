use alloc::{boxed::Box, sync::Arc};
use core::{
    fmt,
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{
    ContiguousArray, DeviceDma, DmaAccessError, DmaCoherency, DmaDeviceInfo, DmaDirection,
    DmaDomainId, DmaError, DmaSegment, check_dma_align, check_dma_range,
};

/// Reserves one owner's storage across independently mapped DMA views.
///
/// Share a single gate across all mappings of the same storage. Exclusive
/// mappings also require every CPU alias to use this gate. Shared byte
/// mappings may have CPU aliases that do not participate in it. Device reads
/// of the same real storage may hold the gate together; a write, a CPU access
/// and an exclusive mapping need the gate alone. The gate never blocks or
/// waits, and it is neither a hardware barrier nor cache maintenance.
#[derive(Debug, Default)]
pub struct DmaMemoryAccess {
    state: AtomicUsize,
}

/// No reservation: the storage is free.
const GATE_IDLE: usize = 0;

/// One exclusive reservation. It is the only value above the reader range.
const GATE_EXCLUSIVE: usize = usize::MAX;

/// Highest representable shared reader count. Incrementing a count at this
/// limit would produce a value indistinguishable from `GATE_EXCLUSIVE`, so a
/// further reader is refused instead of wrapping into the exclusive slot.
const GATE_MAX_READERS: usize = usize::MAX - 2;

impl DmaMemoryAccess {
    /// Reserves the storage for external CPU access. Hold the guard until that
    /// access has ended. This excludes only accesses that use the gate; it
    /// does not grant access to bytes, exclude ungated CPU aliases, or prove
    /// that a shared userspace mapping is unreachable.
    pub fn try_cpu_access(self: &Arc<Self>) -> Result<DmaCpuAccess, DmaAccessError> {
        Ok(DmaCpuAccess {
            _reservation: self.reserve()?,
        })
    }

    /// Takes the exclusive reservation used by CPU access, exclusive mappings
    /// and shared writes.
    pub(crate) fn reserve(self: &Arc<Self>) -> Result<MemoryReservation, DmaAccessError> {
        self.state
            .compare_exchange(
                GATE_IDLE,
                GATE_EXCLUSIVE,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .map_err(|_| DmaAccessError::Busy)?;
        Ok(MemoryReservation {
            gate: Arc::clone(self),
            kind: ReservationKind::Exclusive,
        })
    }

    /// Joins the shared readers of the same real storage, which device reads
    /// of shared bytes may do concurrently.
    pub(crate) fn reserve_shared(self: &Arc<Self>) -> Result<MemoryReservation, DmaAccessError> {
        let mut observed = self.state.load(Ordering::Relaxed);
        loop {
            // An exclusive reservation and a saturated reader count are both
            // conflicts; the guard also rules the increment out of the
            // exclusive value without overflow checking.
            if observed >= GATE_MAX_READERS {
                return Err(DmaAccessError::Busy);
            }
            match self.state.compare_exchange_weak(
                observed,
                observed + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Ok(MemoryReservation {
                        gate: Arc::clone(self),
                        kind: ReservationKind::Shared,
                    });
                }
                // A failed exchange returns the value to retry from, so the
                // loop only repeats after another acquisition made progress.
                Err(current) => observed = current,
            }
        }
    }
}

/// A CPU reservation against other users of the same DMA storage gate.
#[must_use = "dropping the guard ends the CPU reservation"]
pub struct DmaCpuAccess {
    _reservation: MemoryReservation,
}

/// Which gate slot one reservation holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReservationKind {
    /// The only user of the storage.
    Exclusive,
    /// One of several device readers of the same storage.
    Shared,
}

#[derive(Debug)]
pub(crate) struct MemoryReservation {
    gate: Arc<DmaMemoryAccess>,
    kind: ReservationKind,
}

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        // Release the software reservation after any required cache sync.
        // Only the holder of the exclusive slot clears it; readers decrement
        // their own shared count.
        match self.kind {
            ReservationKind::Exclusive => self.gate.state.store(GATE_IDLE, Ordering::Release),
            ReservationKind::Shared => {
                // Release ordering publishes this reader's accesses to
                // whichever acquirer takes the storage next.
                let previous = self.gate.state.fetch_sub(1, Ordering::Release);
                debug_assert!(
                    previous != GATE_IDLE && previous != GATE_EXCLUSIVE,
                    "unbalanced shared DMA storage gate release"
                );
            }
        }
    }
}

/// Provider of an already established, zero-copy DMA mapping.
///
/// # Safety
///
/// The provider must own the mapping and retain the real storage and backend
/// (including any IOMMU domain) through its destructor. Its segment list must
/// be immutable, ordered by logical byte offset, cover exactly the exposed
/// bytes without holes or aliases, and remain valid in the reported domain
/// with the reported direction and coherency. The size and constraints are
/// checked by `DmaAccessPool`, but address provenance and permissions are not.
///
/// All overlapping mappings and external CPU aliases must use the same
/// `DmaMemoryAccess` gate. CPU access outside a reservation, including through
/// an uncontrolled userspace alias, must be ruled out by the provider. A single
/// access epoch grants ownership of the full mapped storage, including any
/// needed cache-line exclusion. Methods may be called in task context on any
/// CPU. Releasing a mapping must not disturb access through another mapping
/// of the storage, including its translations and cache ownership. If release
/// fails, reachable resources must be retained.
///
/// Sync methods run while this mapping has exclusive ownership of the
/// reservation and other aliases cannot access the bytes. They must implement
/// the real cache behavior (or be no-ops for coherent memory), including
/// preserving unwritten bytes. They do not detect completion or substitute
/// for publication/completion barriers. CPU sync must remain valid after
/// hardware isolation has stopped all access, including translation revocation.
pub unsafe trait DmaMappingBacking: Send + Sync + 'static {
    /// Address domain the reported segments stay valid in.
    fn domain_id(&self) -> DmaDomainId;
    /// Coherency the device has with the CPU for these segments.
    fn coherency(&self) -> DmaCoherency;
    /// Directions this mapping permits; [`DmaDirection::Bidirectional`]
    /// accepts every request.
    fn direction(&self) -> DmaDirection;
    /// Device-visible segments in logical byte order.
    fn segments(&self) -> &[DmaSegment];
    /// Gate shared with every other mapping and CPU alias of this storage.
    fn access_gate(&self) -> &Arc<DmaMemoryAccess>;

    /// Makes CPU changes visible before the device accesses the mapping.
    ///
    /// # Safety
    ///
    /// The caller must own the storage reservation, use an allowed direction,
    /// and exclude CPU and device access while synchronizing.
    unsafe fn sync_for_device(&self, direction: DmaDirection);

    /// Restores CPU ownership at the end of the access epoch.
    ///
    /// # Safety
    ///
    /// The caller must retain the reservation, pass the direction of the
    /// epoch, and establish that every device access in that epoch has ended.
    unsafe fn sync_for_cpu(&self, direction: DmaDirection);
}

/// Cache attributes of the CPU mappings of shared DMA bytes.
///
/// The provider reports the attributes that every CPU alias of the bytes
/// actually uses, including any kernel direct map and userspace mappings.
/// Neither a caller flag nor a firmware coherency claim can select or weaken
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuMemoryType {
    /// Normal write-back cacheable memory.
    WriteBack,
    /// Non-cacheable memory for every CPU alias.
    NonCacheable,
}

/// Cache-ownership transitions the DMA API must run for one shared backing.
///
/// The pair of CPU memory type and device coherency decides this, so no caller
/// declares the cache policy of shared bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheMaintenance {
    /// CPU and device already observe each other: coherent write-back memory
    /// or non-cacheable aliases need no streaming maintenance.
    NoneRequired,
    /// Write-back memory behind a non-coherent device. The provider must run
    /// the real clean and invalidate transitions at each ownership change.
    Explicit,
}

impl CacheMaintenance {
    const fn derive(cpu_memory_type: CpuMemoryType, coherency: DmaCoherency) -> Self {
        match (cpu_memory_type, coherency) {
            (CpuMemoryType::WriteBack, DmaCoherency::NonCoherent) => Self::Explicit,
            (CpuMemoryType::WriteBack, DmaCoherency::Coherent)
            | (CpuMemoryType::NonCacheable, DmaCoherency::Coherent)
            | (CpuMemoryType::NonCacheable, DmaCoherency::NonCoherent) => Self::NoneRequired,
        }
    }
}

/// Provider of an already established, zero-copy mapping of shared bytes.
///
/// Unlike [`DmaMappingBacking`], this grants no exclusive CPU ownership between
/// leases and supplies no CPU byte access. Device reads of the same real
/// storage may be active together, and a CPU alias outside the gate may write
/// while they run, so the streaming hooks below must stay memory-safe beside
/// both. Device publication and completion still require the usual driver
/// barriers.
///
/// # Safety
///
/// The provider must own the mapping and retain the real storage, translations
/// and backend (including any IOMMU domain) through its destructor. Its
/// metadata must be stable. Segments must expose exactly the mapped bytes in
/// logical order without holes or aliases and remain valid in the reported
/// device scope with the reported permissions. No bounce copy is allowed.
///
/// The reported [`CpuMemoryType`] must describe every CPU alias of the whole
/// mapped range for the mapping's lifetime, including the kernel direct map,
/// userspace mappings and any executable alias. A firmware coherency flag or
/// one uncached userspace mapping alone does not prove it.
///
/// All overlapping DMA views of the storage must use the same
/// [`DmaMemoryAccess`] gate and track hardware uses with leases. Do not use
/// an exclusive mapping to expose these shared bytes. Releasing one mapping
/// must not disturb another mapping's access, and a failed release must
/// retain any resources still reachable by hardware.
///
/// CPU aliases, including userspace mappings, need not acquire the gate. The
/// exposed bytes must not back Rust references, slices or other Rust values
/// whose validity depends on exclusive access. CPU access paths must remain
/// memory-safe even if userspace does not honor the ABI's data synchronization
/// protocol. Methods may be called in task context on any CPU.
///
/// The provider must report through `DmaSharedMappingBacking::device` the exact
/// capability whose verified translation produced the segment addresses. Device
/// identity is not metadata: another capability built from the same backend
/// with an identical domain, coherency and constraints is a different device,
/// and an import that reports one is refused instead of sharing bytes nobody
/// proved accessible to that device.
pub unsafe trait DmaSharedMappingBacking: Send + Sync + 'static {
    /// The verified device capability this mapping was established for.
    ///
    /// A generation pool imports only a backing that reports the same
    /// capability instance it was built from. A clone of that capability,
    /// including a view with narrower constraints, names the same device; a
    /// rebuilt capability with equal metadata does not.
    fn device(&self) -> &DeviceDma;
    /// Cache attributes every CPU alias of the mapped bytes actually uses.
    fn cpu_memory_type(&self) -> CpuMemoryType;
    /// Directions this mapping permits; [`DmaDirection::Bidirectional`]
    /// accepts every request.
    fn direction(&self) -> DmaDirection;
    /// Device-visible segments in logical byte order.
    fn segments(&self) -> &[DmaSegment];
    /// Gate shared with every other DMA view of the same storage.
    fn access_gate(&self) -> &Arc<DmaMemoryAccess>;

    /// Gives write-back shared bytes to the device before one device request.
    ///
    /// Called before any address of that request is published, when the CPU
    /// memory is write-back and the device is non-coherent. It runs for the
    /// first lease of an epoch and again for every new device read that joins
    /// live reads of the same reservation, because a CPU alias may have written
    /// meanwhile. It must run the real clean for the whole mapped range at the
    /// architecture's point of coherency, never a plain fence.
    ///
    /// A device-write epoch needs the same clean for a different reason: a dirty
    /// CPU line evicted after the device wrote would overwrite device data, so
    /// those bytes have to reach memory before the device owns them. Cleaning
    /// serves both cases; invalidating would discard CPU data the epoch has not
    /// handed over yet, and no transition here promises that a CPU write racing
    /// the device transfer keeps its bytes.
    ///
    /// # Safety
    ///
    /// The caller holds the storage reservation of this epoch, passes an
    /// allowed direction, and has published no address of this request. A
    /// device read epoch may run beside compatible device reads, and ungated
    /// CPU aliases, including a legitimate userspace mapping, may still write
    /// these bytes, so the provider must keep them memory-safe and clean only
    /// CPU-written data: an invalidate here would drop CPU dirty lines that
    /// have not reached the memory the device reads instead of publishing them.
    /// Every cache line touched by the range, including lines shared with
    /// neighbouring bytes, must be handled without losing data outside the
    /// mapping, and any CPU that can cache the storage must keep a consistent
    /// view rather than a stale or dirty copy.
    unsafe fn sync_for_device(&self, direction: DmaDirection);

    /// Returns write-back shared bytes to the CPU at the end of an epoch.
    ///
    /// Called before the last reservation of an epoch that may contain device
    /// writes is released, when the CPU memory is write-back and the device is
    /// non-coherent. It must run the real invalidate for the whole mapped range
    /// at the architecture's point of coherency, never a plain fence.
    ///
    /// The transition invalidates without writing back: a line the device
    /// updated no longer holds only CPU data, so cleaning it here would publish
    /// stale bytes over the device's.
    ///
    /// # Safety
    ///
    /// The caller holds the ending reservation, passes the direction of the
    /// epoch, and has proved every device access of that epoch ended. Bytes the
    /// device did not update, including the untouched part of a partial write,
    /// must survive the invalidation, and any CPU that can cache the storage
    /// must not keep a stale copy afterwards.
    unsafe fn sync_for_cpu(&self, direction: DmaDirection);
}

/// Shared ownership of a persistent device mapping, not permission to use it.
///
/// Ordinary drop releases the mapping only after all software references and
/// access records are gone. An address by itself never proves device access
/// ended. Each hardware use needs a lease from the creating device owner.
#[derive(Clone)]
pub struct DmaMapping(Arc<Mapping>);

struct Mapping {
    scope: Arc<DeviceDma>,
    backing: Backing,
    gate: Arc<DmaMemoryAccess>,
    len: NonZeroUsize,
    direction: DmaDirection,
}

enum Backing {
    Owned {
        data: ContiguousArray<u8>,
        segment: DmaSegment,
    },
    Imported(Box<dyn DmaMappingBacking>),
    Shared {
        backing: Box<dyn DmaSharedMappingBacking>,
        cache: CacheMaintenance,
    },
}

impl DmaMapping {
    pub(crate) fn allocate(
        scope: &Arc<DeviceDma>,
        len: NonZeroUsize,
        align: usize,
        direction: DmaDirection,
    ) -> Result<Self, DmaError> {
        // Write-capable transitions must preserve CPU data even when the
        // device only updates part of the mapping. Clean before device use
        // and invalidate after device writes.
        let data = scope.contiguous_array_zero_with_align(
            len.get(),
            align,
            DmaDirection::Bidirectional,
        )?;
        let segment = DmaSegment::new(data.dma_addr(), len);
        Ok(Self(Arc::new(Mapping {
            scope: Arc::clone(scope),
            backing: Backing::Owned { data, segment },
            gate: Arc::default(),
            len,
            direction,
        })))
    }

    pub(crate) fn import(
        scope: &Arc<DeviceDma>,
        backing: Box<dyn DmaMappingBacking>,
    ) -> Result<Self, DmaAccessError> {
        let info = scope.info();
        if info.coherency() != backing.coherency() {
            return Err(DmaAccessError::CoherencyMismatch);
        }
        let len = Self::validate_import(info, backing.domain_id(), backing.segments())?;
        let gate = Arc::clone(backing.access_gate());
        let direction = backing.direction();
        Ok(Self(Arc::new(Mapping {
            scope: Arc::clone(scope),
            backing: Backing::Imported(backing),
            gate,
            len,
            direction,
        })))
    }

    pub(crate) fn import_shared(
        scope: &Arc<DeviceDma>,
        backing: Box<dyn DmaSharedMappingBacking>,
    ) -> Result<Self, DmaAccessError> {
        // Provenance decides first. Domain, coherency and constraints cannot
        // recognise a device, so a backing that names another capability with
        // an identical description is refused before any cache policy or shape
        // is accepted from it.
        if !scope.same_scope(backing.device()) {
            return Err(DmaAccessError::WrongOwner);
        }
        let info = scope.info();
        // Both CPU memory types are usable on either device coherency: the
        // derived maintenance covers write-back bytes behind a non-coherent
        // device, and the provider's safety contract covers the attributes it
        // reports. A caller flag cannot choose the cache policy.
        let cache = CacheMaintenance::derive(backing.cpu_memory_type(), info.coherency());
        // The capability above is this exact device, so the reported domain is
        // the generation's own; the remaining checks keep validating the real
        // translation domain, segment shape and device limits.
        let len =
            Self::validate_import(info, backing.device().info().domain(), backing.segments())?;
        let gate = Arc::clone(backing.access_gate());
        let direction = backing.direction();
        Ok(Self(Arc::new(Mapping {
            scope: Arc::clone(scope),
            backing: Backing::Shared { backing, cache },
            gate,
            len,
            direction,
        })))
    }

    fn validate_import(
        info: DmaDeviceInfo,
        domain: DmaDomainId,
        segments: &[DmaSegment],
    ) -> Result<NonZeroUsize, DmaAccessError> {
        if info.domain() != domain {
            return Err(DmaError::DomainMismatch {
                requested: info.domain(),
                backend: domain,
            }
            .into());
        }

        let constraints = info.constraints();
        if let Some(max) = constraints.max_segments
            && segments.len() > max.get()
        {
            return Err(DmaAccessError::TooManySegments {
                actual: segments.len(),
                max: max.get(),
            });
        }

        let mut len = 0usize;
        for segment in segments {
            check_dma_range(segment.addr, segment.len.get(), constraints)?;
            check_dma_align(segment.addr, constraints.align)?;
            len = len
                .checked_add(segment.len.get())
                .ok_or(DmaAccessError::LengthOverflow)?;
        }
        NonZeroUsize::new(len).ok_or_else(|| DmaError::ZeroSizedBuffer.into())
    }

    /// Logical byte length of the mapping.
    pub fn len(&self) -> NonZeroUsize {
        self.0.len
    }

    /// Always `false`: a mapping covers at least one byte.
    pub const fn is_empty(&self) -> bool {
        false
    }

    /// Direction the mapping was created for.
    pub fn direction(&self) -> DmaDirection {
        self.0.direction
    }

    /// Device metadata of the generation that created the mapping.
    pub fn info(&self) -> DmaDeviceInfo {
        self.0.scope.info()
    }

    /// Runs a CPU operation on owned memory when no DMA use can access it.
    ///
    /// Exclusive imported memory uses its provider's CPU access API and gate.
    /// Shared byte mappings cannot grant Rust access to the bytes.
    pub fn with_cpu_bytes<R>(&self, f: impl FnOnce(&mut [u8]) -> R) -> Result<R, DmaAccessError> {
        let Backing::Owned { data, .. } = &self.0.backing else {
            return Err(DmaAccessError::CpuAccessUnsupported);
        };
        let _reservation = self.0.gate.reserve()?;
        // SAFETY: `data` owns an initialized byte allocation covering `len`.
        // No references to its bytes escape this API, and the reservation
        // excludes DMA and every other CPU borrow for the entire callback.
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(data.as_ptr().as_ptr(), self.len().get()) };
        Ok(f(bytes))
    }

    pub(crate) fn segments(&self) -> &[DmaSegment] {
        match &self.0.backing {
            Backing::Owned { segment, .. } => core::slice::from_ref(segment),
            Backing::Imported(backing) => backing.segments(),
            Backing::Shared { backing, .. } => backing.segments(),
        }
    }

    pub(crate) fn belongs_to(&self, scope: &Arc<DeviceDma>) -> bool {
        Arc::ptr_eq(&self.0.scope, scope)
    }

    pub(crate) fn same_mapping(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Reserves the gate for one new access epoch in `direction`.
    pub(crate) fn reserve_access(
        &self,
        direction: DmaDirection,
    ) -> Result<MemoryReservation, DmaAccessError> {
        match &self.0.backing {
            // A device read of shared bytes may run beside another read of the
            // same real storage, so it joins the reader count instead of the
            // exclusive slot. Writes and byte-exclusive mappings never share.
            Backing::Shared { .. } if direction == DmaDirection::ToDevice => {
                self.0.gate.reserve_shared()
            }
            _ => self.0.gate.reserve(),
        }
    }

    /// Whether one more device read of this mapping must clean CPU-written
    /// bytes even though its epoch already holds the reservation.
    ///
    /// Only write-back shared bytes behind a non-coherent device qualify. An
    /// ungated CPU alias, including a legitimate userspace mapping, may write
    /// while an earlier read lease is still live, so each new device request
    /// needs its own clean. Byte-exclusive storage keeps one transition per
    /// epoch because its reservation excludes CPU writing, and coherent or
    /// non-cacheable bytes never entered an explicit transition.
    pub(crate) fn shared_read_requires_clean(&self) -> bool {
        match &self.0.backing {
            Backing::Shared { cache, .. } => *cache == CacheMaintenance::Explicit,
            Backing::Owned { .. } | Backing::Imported(_) => false,
        }
    }

    /// The caller must hold the reservation before any DMA is published.
    pub(crate) unsafe fn sync_for_device(&self, direction: DmaDirection) {
        match &self.0.backing {
            Backing::Owned { data, .. } => data.prepare_for_device(0..self.len().get()),
            // SAFETY: the pool acquired the storage reservation, checked
            // the direction and has not made the access visible to hardware.
            Backing::Imported(backing) => unsafe { backing.sync_for_device(direction) },
            Backing::Shared { backing, cache } => {
                // Coherent write-back bytes and non-cacheable aliases need no
                // streaming maintenance. Only write-back bytes behind a
                // non-coherent device hand ownership over explicitly.
                if *cache == CacheMaintenance::Explicit {
                    // SAFETY: the caller holds a reservation that no writer
                    // shares, checked the direction and published no address
                    // of this epoch. The provider cleans CPU-written bytes of
                    // the whole mapping and preserves what another compatible
                    // device read still needs.
                    unsafe { backing.sync_for_device(direction) };
                }
            }
        }
    }

    /// The caller must hold the reservation and have proved the last access ended.
    pub(crate) unsafe fn sync_for_cpu(&self, direction: DmaDirection) {
        match &self.0.backing {
            Backing::Owned { data, .. } => {
                if direction != DmaDirection::ToDevice {
                    data.complete_for_cpu(0..self.len().get());
                }
            }
            // SAFETY: the pool holds the same reservation and the caller of
            // `retire_after_stop` proved this last device access has ended.
            Backing::Imported(backing) => unsafe { backing.sync_for_cpu(direction) },
            Backing::Shared { backing, cache } => {
                // A device read epoch has nothing to read back, and the other
                // coherency combinations never entered an explicit transition.
                if *cache == CacheMaintenance::Explicit && direction != DmaDirection::ToDevice {
                    // SAFETY: this is the last reservation of the epoch,
                    // `retire_after_stop` proved the device stopped, and the
                    // direction of the epoch is passed through so the provider
                    // preserves bytes the device did not update.
                    unsafe { backing.sync_for_cpu(direction) };
                }
            }
        }
    }
}

impl fmt::Debug for DmaMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaMapping")
            .field("info", &self.info())
            .field("len", &self.len())
            .field("direction", &self.direction())
            .finish_non_exhaustive()
    }
}
