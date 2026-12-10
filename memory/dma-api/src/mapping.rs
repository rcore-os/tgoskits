use alloc::{boxed::Box, sync::Arc};
use core::{
    fmt,
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    ContiguousArray, DeviceDma, DmaAccessError, DmaCoherency, DmaDeviceInfo, DmaDirection,
    DmaDomainId, DmaError, DmaSegment, check_dma_align, check_dma_range,
};

/// Excludes CPU and DMA access through independently mapped views of one owner.
///
/// Share a single gate across all mappings and CPU aliases of the same storage.
/// This is a non-blocking reservation, not a hardware or cache barrier. It
/// deliberately serializes distinct mappings even for device reads.
#[derive(Debug, Default)]
pub struct DmaMemoryAccess {
    reserved: AtomicBool,
}

impl DmaMemoryAccess {
    /// Reserves the storage for external CPU access. Hold the guard until all
    /// CPU access has ended. The guard grants exclusion, not access to bytes.
    pub fn try_cpu_access(self: &Arc<Self>) -> Result<DmaCpuAccess, DmaAccessError> {
        Ok(DmaCpuAccess {
            _reservation: self.reserve()?,
        })
    }

    pub(crate) fn reserve(self: &Arc<Self>) -> Result<MemoryReservation, DmaAccessError> {
        self.reserved
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| DmaAccessError::Busy)?;
        Ok(MemoryReservation(Arc::clone(self)))
    }
}

/// A CPU reservation on shared DMA storage.
#[must_use = "dropping the guard ends the CPU reservation"]
pub struct DmaCpuAccess {
    _reservation: MemoryReservation,
}

#[derive(Debug)]
pub(crate) struct MemoryReservation(Arc<DmaMemoryAccess>);

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        // Publish CPU writes or the device-to-CPU sync before the next reservation.
        self.0.reserved.store(false, Ordering::Release);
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
/// with the reported direction and cache policy. The size and constraints are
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
/// the real cache policy (or be no-ops for coherent memory), including
/// preserving unwritten bytes. They do not detect completion or substitute
/// for publication/completion barriers. CPU sync must remain valid after
/// hardware isolation has stopped all access, including translation revocation.
pub unsafe trait DmaMappingBacking: Send + Sync + 'static {
    fn domain_id(&self) -> DmaDomainId;
    fn coherency(&self) -> DmaCoherency;
    fn direction(&self) -> DmaDirection;
    fn segments(&self) -> &[DmaSegment];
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
        let domain = backing.domain_id();
        if info.domain() != domain {
            return Err(DmaError::DomainMismatch {
                requested: info.domain(),
                backend: domain,
            }
            .into());
        }
        if info.coherency() != backing.coherency() {
            return Err(DmaAccessError::CoherencyMismatch);
        }

        let constraints = info.constraints();
        let mut len = 0usize;
        for segment in backing.segments() {
            check_dma_range(segment.addr, segment.len.get(), constraints)?;
            check_dma_align(segment.addr, constraints.align)?;
            len = len
                .checked_add(segment.len.get())
                .ok_or(DmaAccessError::LengthOverflow)?;
        }
        let len = NonZeroUsize::new(len).ok_or(DmaError::ZeroSizedBuffer)?;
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

    pub fn len(&self) -> NonZeroUsize {
        self.0.len
    }

    pub const fn is_empty(&self) -> bool {
        false
    }

    pub fn direction(&self) -> DmaDirection {
        self.0.direction
    }

    pub fn info(&self) -> DmaDeviceInfo {
        self.0.scope.info()
    }

    /// Runs a CPU operation on owned memory when no DMA use can access it.
    ///
    /// Imported memory uses its provider's CPU access API and reservation gate.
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
        }
    }

    pub(crate) fn belongs_to(&self, scope: &Arc<DeviceDma>) -> bool {
        Arc::ptr_eq(&self.0.scope, scope)
    }

    pub(crate) fn same_mapping(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn reserve(&self) -> Result<MemoryReservation, DmaAccessError> {
        self.0.gate.reserve()
    }

    /// The caller must hold the reservation before any DMA is published.
    pub(crate) unsafe fn sync_for_device(&self, direction: DmaDirection) {
        match &self.0.backing {
            Backing::Owned { data, .. } => data.prepare_for_device(0..self.len().get()),
            // SAFETY: the pool acquired the storage reservation, checked
            // the direction and has not made the access visible to hardware.
            Backing::Imported(backing) => unsafe { backing.sync_for_device(direction) },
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
