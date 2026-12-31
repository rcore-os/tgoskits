use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};
use core::{
    fmt,
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{
    ContiguousArray, DeviceDma, DmaAccessError, DmaCoherency, DmaConstraints, DmaDeviceInfo,
    DmaDirection, DmaError, DmaSegment, check_dma_align, check_dma_range, dma_alignment,
};

/// Reserves one owner's storage across independently mapped DMA views.
///
/// Share a single gate across all mappings of the same storage. Exclusive
/// mappings also require every CPU alias to use this gate. Shared byte
/// mappings may have CPU aliases that do not participate in it. Device reads
/// of the same real storage may hold the gate together; a write, a CPU access
/// and an exclusive mapping need the gate alone. The gate never blocks or
/// waits, and it is neither a hardware barrier nor cache maintenance. Once
/// quarantined after an unconfirmed backend rollback or invalidation, every
/// subsequent reservation attempt fails with [`DmaAccessError::Quarantined`],
/// while already-held reservations are left undisturbed until retired.
#[derive(Debug, Default)]
pub struct DmaMemoryAccess {
    state: AtomicUsize,
}

/// No reservation: the storage is free.
const GATE_IDLE: usize = 0;

/// Highest representable shared reader count. Incrementing a count at this
/// limit would collide with the sentinel values above it, so a further reader
/// is refused instead of wrapping into the exclusive or quarantined slot.
const GATE_MAX_READERS: usize = usize::MAX - 2;

/// One exclusive reservation.
const GATE_EXCLUSIVE: usize = usize::MAX - 1;

/// Terminal quarantine state set when rollback or invalidation fails.
const GATE_QUARANTINED: usize = usize::MAX;

/// Weak, quarantine-only handle to a backing's [`DmaMemoryAccess`] gate.
///
/// Holding this handle never retains the underlying mapping, pages, or
/// exporter, and grants no permission to reserve CPU or device access.
#[derive(Clone, Debug)]
pub struct BackingQuarantine(Weak<DmaMemoryAccess>);

impl BackingQuarantine {
    /// Terminally quarantines the gate if it is still reachable.
    pub fn quarantine(&self) {
        if let Some(gate) = self.0.upgrade() {
            gate.quarantine();
        }
    }

    /// Whether the gate is still reachable and terminally quarantined.
    pub fn is_quarantined(&self) -> bool {
        self.0.upgrade().is_some_and(|gate| gate.is_quarantined())
    }
}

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

    /// Transitions the gate into terminal quarantine.
    ///
    /// Existing reservations are not disturbed, and releasing them must not
    /// clear this state.
    pub(crate) fn quarantine(&self) {
        self.state.store(GATE_QUARANTINED, Ordering::Release);
    }

    /// Whether the backend has permanently quarantined this storage gate.
    pub fn is_quarantined(&self) -> bool {
        self.state.load(Ordering::Acquire) == GATE_QUARANTINED
    }

    pub(crate) fn check_not_quarantined(&self) -> Result<(), DmaAccessError> {
        if self.is_quarantined() {
            return Err(DmaAccessError::Quarantined);
        }
        Ok(())
    }

    /// Takes the exclusive reservation used by CPU access, exclusive mappings
    /// and shared writes.
    pub(crate) fn reserve(self: &Arc<Self>) -> Result<MemoryReservation, DmaAccessError> {
        self.state
            .compare_exchange(
                GATE_IDLE,
                GATE_EXCLUSIVE,
                Ordering::Acquire,
                Ordering::Acquire,
            )
            .map_err(|current| {
                if current == GATE_QUARANTINED {
                    DmaAccessError::Quarantined
                } else {
                    DmaAccessError::Busy
                }
            })?;
        Ok(MemoryReservation {
            gate: Arc::clone(self),
            kind: ReservationKind::Exclusive,
        })
    }

    /// Joins the shared readers of the same real storage, which device reads
    /// of shared bytes may do concurrently.
    pub(crate) fn reserve_shared(self: &Arc<Self>) -> Result<MemoryReservation, DmaAccessError> {
        let mut observed = self.state.load(Ordering::Acquire);
        loop {
            if observed == GATE_QUARANTINED {
                return Err(DmaAccessError::Quarantined);
            }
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
                Ordering::Acquire,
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

impl DmaCpuAccess {
    /// Whether this CPU reservation guards the exact provided storage gate.
    pub fn belongs_to(&self, gate: &Arc<DmaMemoryAccess>) -> bool {
        Arc::ptr_eq(&self._reservation.gate, gate)
    }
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
        // their own shared count. Terminal quarantine is never cleared.
        match self.kind {
            ReservationKind::Exclusive => {
                if let Err(current) = self.gate.state.compare_exchange(
                    GATE_EXCLUSIVE,
                    GATE_IDLE,
                    Ordering::Release,
                    Ordering::Relaxed,
                ) {
                    debug_assert_eq!(
                        current, GATE_QUARANTINED,
                        "unbalanced exclusive DMA storage gate release"
                    );
                }
            }
            ReservationKind::Shared => {
                let mut observed = self.gate.state.load(Ordering::Relaxed);
                loop {
                    if observed == GATE_QUARANTINED {
                        return;
                    }
                    debug_assert!(
                        observed != GATE_IDLE && observed != GATE_EXCLUSIVE,
                        "unbalanced shared DMA storage gate release"
                    );
                    // Release ordering publishes this reader's accesses to
                    // whichever acquirer takes the storage next.
                    match self.gate.state.compare_exchange_weak(
                        observed,
                        observed - 1,
                        Ordering::Release,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => return,
                        Err(current) => observed = current,
                    }
                }
            }
        }
    }
}

/// CPU ownership model for a provider-backed DMA mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuAccessModel {
    /// The provider coordinates all CPU access through the DMA access gate.
    Exclusive,
    /// The backing is shared with raw/userspace byte aliases; no Rust slice may
    /// be exposed by the DMA API.
    SharedBytes,
}

/// Provider of an already established DMA mapping.
///
/// # Safety
///
/// The provider must retain the real storage, translation backend and device
/// capability for the complete lifetime of the mapping. `device()` must be
/// the exact capability that produced `segments()`; equal metadata or a Direct
/// domain value is not sufficient. Segments must be stable, ordered, cover the
/// exposed bytes exactly, and satisfy the device constraints. All overlapping
/// views of the storage must share `access_gate()`. Shared-byte providers must
/// never expose those bytes as Rust references or slices. Synchronization hooks
/// implement real cache maintenance and are called only while the pool owns the
/// corresponding access epoch.
pub unsafe trait DmaMappingBacking: Send + Sync + 'static {
    /// Exact device capability whose translation produced the segments.
    fn device(&self) -> &DeviceDma;
    /// CPU memory attributes of every alias of the backing.
    fn cpu_memory_type(&self) -> CpuMemoryType;
    /// Whether the backing is exclusively coordinated or shared raw bytes.
    fn access_model(&self) -> CpuAccessModel;
    /// Directions this mapping permits.
    fn direction(&self) -> DmaDirection;
    /// Device-visible segments in logical byte order.
    fn segments(&self) -> &[DmaSegment];
    /// Gate shared with every other view of the same real storage.
    fn access_gate(&self) -> &Arc<DmaMemoryAccess>;

    /// Makes CPU changes visible before the device accesses the mapping.
    ///
    /// # Safety
    ///
    /// The caller must own the storage reservation, use an allowed direction,
    /// and have published no address for the request.
    unsafe fn sync_for_device(&self, direction: DmaDirection);

    /// Restores CPU visibility after the device access epoch ended.
    ///
    /// # Safety
    ///
    /// The caller must retain the ending reservation and prove that every
    /// device access in that epoch has completed.
    unsafe fn sync_for_cpu(&self, direction: DmaDirection);
}

/// Cache attributes of CPU mappings of shared DMA bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuMemoryType {
    /// Normal write-back cacheable memory.
    WriteBack,
    /// Non-cacheable memory for every CPU alias.
    NonCacheable,
}

/// Cache-ownership transitions for a provider-backed mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheMaintenance {
    NoneRequired,
    Explicit,
}

impl CacheMaintenance {
    const fn derive(cpu_memory_type: CpuMemoryType, coherency: DmaCoherency) -> Self {
        match (cpu_memory_type, coherency) {
            (CpuMemoryType::WriteBack, DmaCoherency::NonCoherent) => Self::Explicit,
            _ => Self::NoneRequired,
        }
    }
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
    Imported {
        backing: Box<dyn DmaMappingBacking>,
        cache: CacheMaintenance,
        access_model: CpuAccessModel,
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

    /// Constructs a mapping from a provider authorized for `device`.
    ///
    /// # Safety
    ///
    /// The provider must retain the real owner and must not already be exposed
    /// to hardware without a corresponding access lease.
    pub unsafe fn from_backing(
        device: &DeviceDma,
        backing: Box<dyn DmaMappingBacking>,
    ) -> Result<Self, DmaAccessError> {
        let scope = Arc::new(device.clone());
        Self::import(&scope, backing)
    }

    pub(crate) fn import(
        scope: &Arc<DeviceDma>,
        backing: Box<dyn DmaMappingBacking>,
    ) -> Result<Self, DmaAccessError> {
        if !scope.same_scope(backing.device()) {
            return Err(DmaAccessError::WrongOwner);
        }
        backing.access_gate().check_not_quarantined()?;
        let info = scope.info();
        let cache = CacheMaintenance::derive(backing.cpu_memory_type(), info.coherency());
        let len = validate_segments(info.constraints(), backing.segments())?;
        let backing_constraints = backing.device().info().constraints();
        if backing_constraints != info.constraints() {
            validate_segments(backing_constraints, backing.segments())?;
        }
        let gate = Arc::clone(backing.access_gate());
        let direction = backing.direction();
        let access_model = backing.access_model();
        Ok(Self(Arc::new(Mapping {
            scope: Arc::clone(scope),
            backing: Backing::Imported {
                backing,
                cache,
                access_model,
            },
            gate,
            len,
            direction,
        })))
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

    /// Runs a CPU operation on newly allocated, exclusive memory when no DMA
    /// use can access it. Provider-backed mappings, especially `SharedBytes`,
    /// never grant a Rust slice to an ordinary consumer.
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
            Backing::Imported { backing, .. } => backing.segments(),
        }
    }

    pub(crate) fn belongs_to(&self, scope: &Arc<DeviceDma>) -> bool {
        self.0.scope.same_scope(scope)
    }

    pub(crate) fn same_mapping(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Whether these mappings coordinate access through the same storage
    /// gate. This does not compare device addresses, extent, or permissions,
    /// and does not grant access.
    pub fn shares_access_gate(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0.gate, &other.0.gate)
    }

    /// A transient index key while the mapping is retained, never a lease ID.
    pub(crate) fn access_gate_key(&self) -> usize {
        Arc::as_ptr(&self.0.gate).addr()
    }

    /// Whether this handle holds the sole strong reference to the mapping.
    pub fn is_unique(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }

    /// Terminally quarantines the backing's shared access gate.
    ///
    /// Existing reservations are undisturbed, and releasing them never clears
    /// the quarantine state. This method releases no pages or translations.
    pub fn quarantine_backing(&self) {
        self.0.gate.quarantine();
    }

    /// Returns a weak handle capable only of inspecting or quarantining this
    /// mapping's access gate without retaining the mapping or its backing.
    pub fn quarantine_handle(&self) -> BackingQuarantine {
        BackingQuarantine(Arc::downgrade(&self.0.gate))
    }

    /// Whether the mapping's shared access gate has been quarantined.
    pub fn is_quarantined(&self) -> bool {
        self.0.gate.is_quarantined()
    }

    pub(crate) fn check_not_quarantined(&self) -> Result<(), DmaAccessError> {
        self.0.gate.check_not_quarantined()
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
            Backing::Imported {
                access_model: CpuAccessModel::SharedBytes,
                ..
            } if direction == DmaDirection::ToDevice => self.0.gate.reserve_shared(),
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
    pub fn shared_read_requires_clean(&self) -> bool {
        match &self.0.backing {
            Backing::Imported {
                cache,
                access_model: CpuAccessModel::SharedBytes,
                ..
            } => *cache == CacheMaintenance::Explicit,
            Backing::Owned { .. } | Backing::Imported { .. } => false,
        }
    }

    /// The caller must hold the reservation before any DMA is published.
    pub(crate) unsafe fn sync_for_device(&self, direction: DmaDirection) {
        match &self.0.backing {
            Backing::Owned { data, .. } => data.prepare_for_device(0..self.len().get()),
            // SAFETY: the pool acquired the storage reservation, checked
            // the direction and has not made the access visible to hardware.
            Backing::Imported {
                backing,
                cache,
                access_model,
            } => {
                if *access_model == CpuAccessModel::Exclusive
                    || *cache == CacheMaintenance::Explicit
                {
                    // SAFETY: the caller owns the checked access epoch.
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
            Backing::Imported {
                backing,
                cache,
                access_model,
            } => {
                if *access_model == CpuAccessModel::Exclusive
                    || (*cache == CacheMaintenance::Explicit && direction != DmaDirection::ToDevice)
                {
                    // SAFETY: the pool proves the ending epoch has completed.
                    unsafe { backing.sync_for_cpu(direction) };
                }
            }
        }
    }
}

impl DeviceDma {
    /// Checks a device-visible layout in logical transfer order, without copying it.
    ///
    /// Both the queue and the device must accept the segment count. The layout
    /// must cover exactly `bytes`; addresses need not increase across segments.
    /// This checks geometry only. The caller must retain the mappings and verify
    /// their device scope and access direction before publishing descriptors.
    pub fn validate_segments(
        &self,
        segments: &[DmaSegment],
        bytes: NonZeroUsize,
        max_segments: NonZeroUsize,
    ) -> Result<(), DmaAccessError> {
        let mut constraints = self.info().constraints();
        constraints.max_segments =
            crate::narrower_limit(constraints.max_segments, Some(max_segments));
        if validate_segments(constraints, segments)? != bytes {
            return Err(DmaAccessError::InvalidArgument(
                "DMA segments do not exactly cover the transfer",
            ));
        }
        Ok(())
    }
}

pub(crate) fn validate_segments(
    constraints: DmaConstraints,
    segments: &[DmaSegment],
) -> Result<NonZeroUsize, DmaAccessError> {
    if let Some(max) = constraints.max_segments
        && segments.len() > max.get()
    {
        return Err(DmaAccessError::TooManySegments {
            actual: segments.len(),
            max: max.get(),
        });
    }

    let align = dma_alignment(constraints.align, 1)?;
    let mut len = 0usize;
    for segment in segments {
        check_dma_range(segment.addr, segment.len.get(), constraints)?;
        check_dma_align(segment.addr, align)?;
        len = len
            .checked_add(segment.len.get())
            .ok_or(DmaAccessError::LengthOverflow)?;
    }
    NonZeroUsize::new(len).ok_or_else(|| DmaError::ZeroSizedBuffer.into())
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
