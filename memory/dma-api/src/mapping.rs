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

/// Reserves one owner's storage across independently mapped DMA views.
///
/// Share a single gate across all mappings of the same storage. Exclusive
/// mappings also require every CPU alias to use this gate. Shared byte
/// mappings may have CPU aliases that do not participate in it. The gate is
/// non-blocking, deliberately serializes distinct mappings even for device
/// reads, and is not a hardware or cache barrier.
#[derive(Debug, Default)]
pub struct DmaMemoryAccess {
    reserved: AtomicBool,
}

impl DmaMemoryAccess {
    /// Reserves the storage for external CPU access. Hold the guard until that
    /// access has ended. This excludes only accesses that use the gate; it
    /// does not grant access to bytes or exclude ungated CPU aliases.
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

/// A CPU reservation against other users of the same DMA storage gate.
#[must_use = "dropping the guard ends the CPU reservation"]
pub struct DmaCpuAccess {
    _reservation: MemoryReservation,
}

#[derive(Debug)]
pub(crate) struct MemoryReservation(Arc<DmaMemoryAccess>);

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        // Release the software reservation after any required cache sync.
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

/// How a shared byte mapping avoids streaming cache-ownership transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmaSharedCachePolicy {
    /// This device snoops the actual storage, and all CPU aliases have
    /// compatible memory attributes. Requires a coherent device.
    HardwareSnooping,
    /// The platform approves compatible uncached attributes for all CPU
    /// aliases, including any kernel direct map and userspace mappings.
    /// Does not require a snooping device.
    Uncached,
}

/// Provider of an already established, zero-copy mapping of shared bytes.
///
/// Unlike [`DmaMappingBacking`], this does not grant exclusive CPU ownership
/// between leases. It supplies no CPU byte access and has no streaming sync
/// hooks. Device publication and completion still require the usual barriers.
///
/// # Safety
///
/// The provider must own the mapping and retain the real storage, translations
/// and backend (including any IOMMU domain) through its destructor. Its
/// metadata must be stable. Segments must expose exactly the mapped bytes in
/// logical order without holes or aliases and remain valid in the reported
/// domain with the reported permissions. No bounce copy is allowed.
///
/// The actual storage, device and all CPU aliases must remain compatible with
/// the reported cache policy for the mapping's lifetime: independent access
/// must not require a cache-ownership transition. A firmware coherency flag
/// or an uncached userspace mapping alone does not prove this.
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
pub unsafe trait DmaSharedMappingBacking: Send + Sync + 'static {
    fn domain_id(&self) -> DmaDomainId;
    fn cache_policy(&self) -> DmaSharedCachePolicy;
    fn direction(&self) -> DmaDirection;
    fn segments(&self) -> &[DmaSegment];
    fn access_gate(&self) -> &Arc<DmaMemoryAccess>;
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
    Shared(Box<dyn DmaSharedMappingBacking>),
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
        let len = Self::validate_import(
            info,
            backing.domain_id(),
            info.coherency() == backing.coherency(),
            backing.segments(),
        )?;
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
        let info = scope.info();
        let cache_compatible = match backing.cache_policy() {
            DmaSharedCachePolicy::HardwareSnooping => info.coherency() == DmaCoherency::Coherent,
            DmaSharedCachePolicy::Uncached => true,
        };
        let len = Self::validate_import(
            info,
            backing.domain_id(),
            cache_compatible,
            backing.segments(),
        )?;
        let gate = Arc::clone(backing.access_gate());
        let direction = backing.direction();
        Ok(Self(Arc::new(Mapping {
            scope: Arc::clone(scope),
            backing: Backing::Shared(backing),
            gate,
            len,
            direction,
        })))
    }

    fn validate_import(
        info: DmaDeviceInfo,
        domain: DmaDomainId,
        cache_compatible: bool,
        segments: &[DmaSegment],
    ) -> Result<NonZeroUsize, DmaAccessError> {
        if info.domain() != domain {
            return Err(DmaError::DomainMismatch {
                requested: info.domain(),
                backend: domain,
            }
            .into());
        }
        if !cache_compatible {
            return Err(DmaAccessError::CoherencyMismatch);
        }

        let constraints = info.constraints();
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
            Backing::Shared(backing) => backing.segments(),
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
            // Shared backings require no streaming cache-ownership transition.
            Backing::Shared(_) => {}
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
            Backing::Shared(_) => {}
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
