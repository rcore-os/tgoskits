use alloc::boxed::Box;
use core::{
    alloc::Layout,
    any::Any,
    cmp::PartialOrd,
    fmt,
    mem::ManuallyDrop,
    num::{NonZeroU64, NonZeroUsize},
    ptr::NonNull,
};

use derive_more::{
    Add, AddAssign, Debug, Display, Div, From, Into, Mul, MulAssign, Sub, SubAssign,
};

use crate::address::{DirectWindow, DmaPhysAddr};

#[derive(
    Debug,
    Display,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Hash,
    From,
    Into,
    Add,
    AddAssign,
    Mul,
    MulAssign,
    Sub,
    SubAssign,
    Div,
)]
#[debug("{}", format_args!("{_0:#X}"))]
#[display("{}", format_args!("{_0:#X}"))]
/// Device-visible DMA address.
///
/// The numeric value is interpreted by the device's [`DmaDomainId`]: it is a
/// physical address for direct devices and an I/O virtual address for
/// translated devices.
pub struct DmaAddr(u64);

impl DmaAddr {
    /// Returns the raw numeric device address.
    pub fn as_u64(&self) -> u64 {
        self.0
    }

    /// Adds `rhs` to this address, returning `None` on overflow.
    pub fn checked_add(&self, rhs: u64) -> Option<Self> {
        self.0.checked_add(rhs).map(DmaAddr)
    }
}

impl PartialEq<u64> for DmaAddr {
    fn eq(&self, other: &u64) -> bool {
        self.0 == *other
    }
}

impl PartialOrd<u64> for DmaAddr {
    fn partial_cmp(&self, other: &u64) -> Option<core::cmp::Ordering> {
        self.0.partial_cmp(other)
    }
}

/// Identity of the address domain used by one DMA device.
///
/// Drivers use this to reject already-prepared DMA buffers that were prepared
/// for a different device/IOMMU domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DmaDomainId {
    /// Device addresses come from direct bus windows, without an IOMMU.
    /// They need not be identical to physical addresses or to the addresses
    /// visible to another direct device.
    Direct,
    /// Device addresses are translated in the identified IOMMU domain.
    Translated(NonZeroU64),
}

/// Device-visible DMA constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaConstraints {
    /// Inclusive maximum device-visible address accepted by the device.
    pub max_dma_addr: u64,
    /// Minimum required alignment of the DMA address in bytes.
    pub align: usize,
    /// Optional byte boundary that a single DMA segment must not cross.
    pub boundary: Option<usize>,
    /// Optional maximum size of one DMA segment in bytes.
    pub max_segment_size: Option<usize>,
    /// Maximum number of device-visible segments one mapping may contain.
    pub max_segments: Option<NonZeroUsize>,
}

/// Cache-coherency relationship between one DMA device and the CPU.
///
/// This is a device property supplied by firmware or the platform bus. It is
/// independent from address-mask and segment-layout constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DmaCoherency {
    /// CPU and device observe the same cacheable mapping without explicit
    /// cache maintenance.
    Coherent,
    /// CPU ownership transitions require cache maintenance or a coherent CPU
    /// mapping supplied by the DMA backend.
    NonCoherent,
}

impl DmaConstraints {
    /// Creates constraints that accept addresses up to and including
    /// `max_dma_addr` with byte alignment and no boundary or segment-size limit.
    pub const fn new(max_dma_addr: u64) -> Self {
        Self {
            max_dma_addr,
            align: 1,
            boundary: None,
            max_segment_size: None,
            max_segments: None,
        }
    }

    /// Sets the minimum DMA-address alignment in bytes.
    ///
    /// An `align` of zero is normalized to one byte.
    pub const fn with_align(mut self, align: usize) -> Self {
        self.align = if align == 0 { 1 } else { align };
        self
    }

    /// Sets the byte boundary that a single DMA segment must not cross.
    ///
    /// A `boundary` of zero is normalized to one byte.
    pub const fn with_boundary(mut self, boundary: usize) -> Self {
        self.boundary = Some(if boundary == 0 { 1 } else { boundary });
        self
    }

    /// Sets the maximum size in bytes of one DMA segment.
    pub const fn with_max_segment_size(mut self, max_segment_size: usize) -> Self {
        self.max_segment_size = Some(max_segment_size);
        self
    }

    /// Sets the maximum number of device-visible segments one mapping may
    /// contain.
    pub const fn with_max_segments(mut self, max_segments: NonZeroUsize) -> Self {
        self.max_segments = Some(max_segments);
        self
    }
}

/// Complete device-scoped DMA capability metadata.
///
/// This value deliberately contains no OS backend. It can cross portable
/// driver boundaries without exposing platform implementation details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaDeviceInfo {
    domain: DmaDomainId,
    coherency: DmaCoherency,
    constraints: DmaConstraints,
}

impl DmaDeviceInfo {
    /// Creates complete device DMA metadata from its domain, coherency, and
    /// address constraints.
    pub const fn new(
        domain: DmaDomainId,
        coherency: DmaCoherency,
        constraints: DmaConstraints,
    ) -> Self {
        Self {
            domain,
            coherency,
            constraints,
        }
    }

    /// Returns the address domain implemented by this device.
    pub const fn domain(self) -> DmaDomainId {
        self.domain
    }

    /// Returns whether the CPU and device share coherent cache visibility.
    pub const fn coherency(self) -> DmaCoherency {
        self.coherency
    }

    /// Returns the address and segment constraints for this device.
    pub const fn constraints(self) -> DmaConstraints {
        self.constraints
    }

    /// Returns a copy of this metadata with its constraints replaced.
    pub const fn with_constraints(self, constraints: DmaConstraints) -> Self {
        Self {
            constraints,
            ..self
        }
    }
}

/// DMA transfer direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DmaDirection {
    /// CPU writes, device reads.
    ToDevice,
    /// Device writes, CPU reads.
    FromDevice,
    /// CPU and device may both read/write.
    Bidirectional,
}

#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
/// Errors reported while allocating, validating, mapping, or releasing DMA
/// resources.
pub enum DmaError {
    /// The device or backend does not provide a required DMA capability.
    #[error("unsupported DMA capability: {0}")]
    Unsupported(&'static str),
    /// The backend could not allocate physical memory for the request.
    #[error("DMA allocation failed")]
    NoMemory,
    /// The IOMMU domain could not allocate a sufficiently large IOVA range.
    #[error("IOVA allocation failed")]
    NoIova,
    /// The backend could not install the required IOMMU translations.
    #[error("IOMMU mapping failed")]
    MappingFailed,
    /// Translation removal or IOTLB invalidation failed, so the backend
    /// quarantined the affected resources instead of reusing them.
    #[error("IOMMU unmap or invalidation failed; resources quarantined")]
    UnmapFailed,
    /// The requested domain does not match the address domain implemented by
    /// the backend.
    #[error("DMA domain mismatch: requested {requested:?}, backend {backend:?}")]
    DomainMismatch {
        /// Domain claimed by the device metadata.
        requested: DmaDomainId,
        /// Domain actually implemented by the backend.
        backend: DmaDomainId,
    },
    /// The requested allocation layout is invalid.
    #[error("Invalid layout")]
    LayoutError(
        /// The underlying layout validation error.
        #[from]
        core::alloc::LayoutError,
    ),
    /// The DMA address range exceeds the device's inclusive upper bound.
    #[error("DMA address range starting at {addr} exceeds max_dma_addr {max_dma_addr:#X}")]
    AddressOutOfRange {
        /// Starting address of the rejected range.
        addr: DmaAddr,
        /// Inclusive maximum address accepted by the device.
        max_dma_addr: u64,
    },
    /// The DMA address does not satisfy the required alignment.
    #[error("DMA align mismatch: required={required:#X}, but address={address}")]
    AlignMismatch {
        /// Required alignment in bytes.
        required: usize,
        /// Misaligned address returned by the backend.
        address: DmaAddr,
    },
    /// One DMA segment exceeds the device's maximum segment size.
    #[error("DMA segment size {size:#X} exceeds max segment size {max:#X}")]
    SegmentTooLarge {
        /// Size of the rejected segment in bytes.
        size: usize,
        /// Maximum segment size in bytes.
        max: usize,
    },
    /// The DMA address range crosses a device boundary.
    #[error("DMA address range crosses boundary {boundary:#X}: addr={addr}, size={size:#X}")]
    BoundaryCross {
        /// Starting address of the rejected range.
        addr: DmaAddr,
        /// Size of the rejected range in bytes.
        size: usize,
        /// Boundary value that the range crossed.
        boundary: usize,
    },
    /// A direct-mapped backend was created without any DMA window.
    #[error("direct DMA window set is empty")]
    NoDirectWindows,
    /// A direct DMA physical window exceeds the 64-bit physical address space.
    #[error(
        "direct DMA physical window overflows the 64-bit address space: start {start}, len \
         {len:#X}"
    )]
    DirectPhysWindowOverflow {
        /// First physical address of the window.
        start: DmaPhysAddr,
        /// Window length in bytes.
        len: u64,
    },
    /// A direct DMA device window exceeds the 64-bit device address space.
    #[error(
        "direct DMA device window overflows the 64-bit address space: start {start}, len {len:#X}"
    )]
    DirectDmaWindowOverflow {
        /// First device-visible address of the window.
        start: DmaAddr,
        /// Window length in bytes.
        len: u64,
    },
    /// Two direct DMA windows describe overlapping address ranges.
    #[error("direct DMA windows overlap: first={first:?}, second={second:?}")]
    DirectWindowOverlap {
        /// Window registered before the conflicting one.
        first: DirectWindow,
        /// Window that overlaps an already registered window.
        second: DirectWindow,
    },
    /// A physical range is not contained in any single direct DMA window.
    #[error("physical range {phys_start}..+{len:#X} is not contained in one direct DMA window")]
    DirectWindowNotCovered {
        /// First physical address of the rejected range.
        phys_start: DmaPhysAddr,
        /// Length of the rejected range in bytes.
        len: u64,
    },
    /// A direct DMA range length does not fit the host address width.
    #[error("direct DMA range length {len:#X} does not fit in usize")]
    DirectLengthTooLarge {
        /// Rejected range length in bytes.
        len: u64,
    },
    /// A direct DMA alignment is not a power of two.
    #[error("direct DMA alignment {align:#X} is not a power of two")]
    DirectAlignUnsupported {
        /// Rejected alignment in bytes.
        align: usize,
    },
    /// A null CPU pointer was supplied for DMA mapping.
    #[error("Null pointer provided for DMA mapping")]
    NullPointer,
    /// A zero-sized buffer cannot be represented as a streaming DMA mapping.
    #[error("Zero-sized buffer cannot be used for DMA")]
    ZeroSizedBuffer,
    /// Coherent release or mapping removal failed, so the allocation remains
    /// quarantined and cannot be safely reused.
    #[error("DMA coherent allocation could not be released and was quarantined")]
    CoherentReleaseFailed,
}

/// Marker for plain data that can be safely stored in typed DMA buffers.
///
/// Re-exports [`bytemuck::Pod`] so implementors must have no implicit padding,
/// allow all-zero initialization, and remain valid for any raw byte pattern
/// written by a device. `Copy` alone does not prove these properties.
pub use bytemuck::Pod as DmaPod;
/// Marker for types whose all-zero byte pattern is a valid value.
pub use bytemuck::Zeroable;

/// Storage that only the DMA backend which created it may release.
///
/// The payload is erased because the portable API never interprets it: a direct
/// or non-coherent backend hands over its own page or extent sub-allocation and
/// takes it back when it releases the handle. The value is held in
/// `ManuallyDrop` so dropping a handle never frees storage a device may still
/// reach; only an explicit ownership hand-back does that.
#[derive(Default)]
struct BackendOwner(Option<ManuallyDrop<Box<dyn Any + Send>>>);

impl BackendOwner {
    fn new(owner: Box<dyn Any + Send>) -> Self {
        Self(Some(ManuallyDrop::new(owner)))
    }

    /// Returns the payload as `T`, or `None` for a missing or foreign type.
    fn take_typed<T: Any + Send>(&mut self) -> Option<Box<T>> {
        let owner = ManuallyDrop::into_inner(self.0.take()?);
        // One safe `downcast` checks the concrete type and hands the box back
        // untouched on a mismatch, so a foreign request neither panics nor loses
        // the record.
        match owner.downcast::<T>() {
            Ok(owner) => Some(owner),
            Err(owner) => {
                self.0 = Some(ManuallyDrop::new(owner));
                None
            }
        }
    }
}

impl fmt::Debug for BackendOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The payload is backend-private storage bookkeeping, not part of the
        // address metadata this handle may report.
        match self.0 {
            Some(_) => f.write_str("<backend-owned>"),
            None => f.write_str("<none>"),
        }
    }
}

/// Backend-private handle for one published contiguous DMA allocation.
///
/// The handle is a single-owner record, not a copyable address token: it is not
/// `Copy`, not `Clone` and not comparable, so exactly one place can claim the
/// allocation together with the release bookkeeping it carries. Its address
/// properties stay readable through [`Self::as_ptr`], [`Self::allocation_ptr`],
/// [`Self::physical_addr`] and [`Self::dma_addr`].
///
/// Dropping a handle neither releases the storage nor proves that the device
/// stopped using it. The backend that published it releases it through its own
/// deallocation entry point, which consumes the handle and takes back any
/// stored release record with [`Self::into_backend_owner`].
#[derive(Debug)]
pub struct DmaAllocHandle {
    pub(crate) cpu_addr: NonNull<u8>,
    pub(crate) allocation_addr: NonNull<u8>,
    pub(crate) physical_addr: Option<DmaPhysAddr>,
    pub(crate) dma_addr: DmaAddr,
    pub(crate) layout: Layout,
    owner: BackendOwner,
}

impl DmaAllocHandle {
    /// Creates a handle from its CPU-visible and allocator-owned addresses.
    ///
    /// # Safety
    ///
    /// `cpu_addr` and `allocation_addr` must refer to the same live physical
    /// allocation described by `layout`. `cpu_addr` must remain the only CPU
    /// mapping exposed to the allocation owner until deallocation, and
    /// `dma_addr` must be the device-visible address for those pages.
    ///
    /// The returned handle carries no physical address: backends that can prove
    /// the physical backing use [`Self::new_contiguous_physical`] instead. It
    /// also carries no release record: a backend that has to reclaim storage it
    /// created itself passes that record to
    /// [`Self::new_contiguous_physical_with_owner`].
    pub unsafe fn new(
        cpu_addr: NonNull<u8>,
        allocation_addr: NonNull<u8>,
        dma_addr: DmaAddr,
        layout: Layout,
    ) -> Self {
        Self {
            cpu_addr,
            allocation_addr,
            physical_addr: None,
            dma_addr,
            layout,
            owner: BackendOwner::default(),
        }
    }

    /// Creates a handle for an allocation backed by contiguous physical pages.
    ///
    /// # Safety
    ///
    /// The caller must satisfy every requirement of [`Self::new`]. In addition,
    /// `physical_addr` must be the first physical address of the complete,
    /// page-aligned run of system pages that backs the whole `layout`, so that
    /// every byte of the allocation is reachable through it. It must be obtained
    /// from the allocator or an equivalent translation of the allocation itself,
    /// never from `dma_addr` and never from a device or user supplied address: a
    /// device address may be translated, relocated, recycled or aliased while the
    /// physical pages stay the same.
    ///
    /// A backend that has to reclaim storage it created itself passes its release
    /// record to [`Self::new_contiguous_physical_with_owner`] instead.
    pub unsafe fn new_contiguous_physical(
        cpu_addr: NonNull<u8>,
        allocation_addr: NonNull<u8>,
        physical_addr: DmaPhysAddr,
        dma_addr: DmaAddr,
        layout: Layout,
    ) -> Self {
        Self {
            cpu_addr,
            allocation_addr,
            physical_addr: Some(physical_addr),
            dma_addr,
            layout,
            owner: BackendOwner::default(),
        }
    }

    /// Creates a handle for a contiguous physical allocation and transfers the
    /// backend's own release record for it.
    ///
    /// # Safety
    ///
    /// The caller must satisfy every requirement of
    /// [`Self::new_contiguous_physical`]. In addition, `layout` must describe a
    /// nonzero backing allocation: a zero-sized handle is dropped without
    /// reaching the backend deallocation entry point, so it must never carry a
    /// release record. `owner` must be the backend's own bookkeeping for exactly
    /// this backing: the same live allocation, owned by nobody else, and never
    /// derived from `dma_addr` or from a device or user supplied address. Only
    /// the backend that created it may take it back, and only after the device
    /// has stopped accessing the storage.
    pub unsafe fn new_contiguous_physical_with_owner(
        cpu_addr: NonNull<u8>,
        allocation_addr: NonNull<u8>,
        physical_addr: DmaPhysAddr,
        dma_addr: DmaAddr,
        layout: Layout,
        owner: Box<dyn Any + Send>,
    ) -> Self {
        Self {
            cpu_addr,
            allocation_addr,
            physical_addr: Some(physical_addr),
            dma_addr,
            layout,
            owner: BackendOwner::new(owner),
        }
    }

    /// Returns the allocated size in bytes.
    pub fn size(&self) -> usize {
        self.layout.size()
    }

    /// Returns the allocation alignment in bytes.
    pub fn align(&self) -> usize {
        self.layout.align()
    }

    /// Returns the CPU-visible pointer for the allocation.
    pub fn as_ptr(&self) -> NonNull<u8> {
        self.cpu_addr
    }

    /// Returns the allocator-owned address required by the DMA backend when
    /// releasing this handle.
    pub fn allocation_ptr(&self) -> NonNull<u8> {
        self.allocation_addr
    }

    /// Returns the device-visible address of the allocation.
    pub fn dma_addr(&self) -> DmaAddr {
        self.dma_addr
    }

    /// Returns the physical address of the backing allocation when its creator
    /// proved that the complete `layout` is contiguous system pages.
    ///
    /// Address-translating backends program device translations from this value.
    /// `None` means the physical backing is unknown and must not be reconstructed
    /// from [`Self::dma_addr`].
    pub fn physical_addr(&self) -> Option<DmaPhysAddr> {
        self.physical_addr
    }

    /// Returns the layout used to allocate this handle.
    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Takes back the release record this handle was published with.
    ///
    /// # Safety
    ///
    /// Only the backend that created the handle may call this, and only once
    /// releasing the handle is legal: the device has stopped accessing the
    /// storage. `T` must be the exact private type that was handed over, so a
    /// caller can never reach another backend's release bookkeeping.
    ///
    /// A handle published without a record, or with a record of another type,
    /// comes back unchanged instead of being dropped or reinterpreted, so a
    /// mistaken call keeps the allocation and its metadata claimable. The
    /// returned handle must then be released through the same deallocation
    /// entry point as usual.
    pub unsafe fn into_backend_owner<T: Any + Send>(mut self) -> Result<Box<T>, Self> {
        match self.owner.take_typed::<T>() {
            Some(owner) => Ok(owner),
            None => Err(self),
        }
    }
}

/// Backend-private handle for one published streaming DMA mapping.
///
/// The handle is a single-owner record, not a copyable address token: it is not
/// `Copy`, not `Clone` and not comparable, so one place owns both the mapping
/// and the release bookkeeping it may carry. Its address properties stay
/// readable through [`Self::as_ptr`], [`Self::dma_addr`] and
/// [`Self::bounce_ptr`].
///
/// Dropping a handle neither unmaps the range nor proves that the device
/// stopped using it. The backend that published it unmaps through its own
/// deallocation entry point, which consumes the handle and takes back any
/// stored release record with [`Self::into_backend_owner`].
#[derive(Debug)]
pub struct DmaMapHandle {
    pub(crate) cpu_addr: NonNull<u8>,
    pub(crate) dma_addr: DmaAddr,
    pub(crate) layout: Layout,
    pub(crate) bounce_ptr: Option<NonNull<u8>>,
    owner: BackendOwner,
}

impl DmaMapHandle {
    /// Creates a mapping handle after the backend has established the
    /// device-visible range.
    ///
    /// # Safety
    ///
    /// `cpu_addr` must point to the caller-owned mapped buffer for the mapping
    /// lifetime. `bounce_ptr`, when present, must point to a live bounce buffer
    /// described by `layout`.
    ///
    /// The handle carries no release record: a backend that has to reclaim
    /// bounce storage or a translation it created passes that record to
    /// [`Self::new_with_owner`].
    pub unsafe fn new(
        cpu_addr: NonNull<u8>,
        dma_addr: DmaAddr,
        layout: Layout,
        bounce_ptr: Option<NonNull<u8>>,
    ) -> Self {
        Self {
            cpu_addr,
            dma_addr,
            layout,
            bounce_ptr,
            owner: BackendOwner::default(),
        }
    }

    /// Creates a mapping handle and transfers the backend's own release record
    /// for the mapping.
    ///
    /// # Safety
    ///
    /// The caller must satisfy every requirement of [`Self::new`]. In addition,
    /// `owner` must be the backend's own bookkeeping for exactly this mapping:
    /// the same live bounce storage or translation, owned by nobody else, and
    /// never derived from `dma_addr` or from a device or user supplied address.
    /// Only the backend that created it may take it back, and only after the
    /// device has stopped accessing the mapping.
    pub unsafe fn new_with_owner(
        cpu_addr: NonNull<u8>,
        dma_addr: DmaAddr,
        layout: Layout,
        bounce_ptr: Option<NonNull<u8>>,
        owner: Box<dyn Any + Send>,
    ) -> Self {
        Self {
            cpu_addr,
            dma_addr,
            layout,
            bounce_ptr,
            owner: BackendOwner::new(owner),
        }
    }

    /// Returns the mapped size in bytes.
    pub fn size(&self) -> usize {
        self.layout.size()
    }

    /// Returns the mapping alignment in bytes.
    pub fn align(&self) -> usize {
        self.layout.align()
    }

    /// Returns the CPU-visible pointer for the caller-owned buffer.
    pub fn as_ptr(&self) -> NonNull<u8> {
        self.cpu_addr
    }

    /// Returns the device-visible address for the mapping.
    pub fn dma_addr(&self) -> DmaAddr {
        self.dma_addr
    }

    /// Returns the layout describing the mapped buffer.
    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Returns the bounce buffer owned by the backend, if the mapping uses one.
    pub fn bounce_ptr(&self) -> Option<NonNull<u8>> {
        self.bounce_ptr
    }

    /// Takes back the release record this handle was published with.
    ///
    /// # Safety
    ///
    /// Only the backend that created the handle may call this, and only once
    /// unmapping is legal: the device has stopped accessing the mapping. `T`
    /// must be the exact private type that was handed over, so a caller can
    /// never reach another backend's release bookkeeping.
    ///
    /// A handle published without a record, or with a record of another type,
    /// comes back unchanged instead of being dropped or reinterpreted, so a
    /// mistaken call keeps the mapping and its metadata claimable. The returned
    /// handle must then be unmapped through the same entry point as usual.
    pub unsafe fn into_backend_owner<T: Any + Send>(mut self) -> Result<Box<T>, Self> {
        match self.owner.take_typed::<T>() {
            Some(owner) => Ok(owner),
            None => Err(self),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::BackendOwner;

    /// Zero-sized release record owned by this test only. Its drop increments
    /// the test's own counter, so a release running behind the caller's back
    /// becomes observable without holding any storage of its own.
    struct Probe;

    /// Counts backend releases of [`Probe`].
    static RELEASED: AtomicUsize = AtomicUsize::new(0);

    impl Drop for Probe {
        fn drop(&mut self) {
            RELEASED.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn backend_owner_is_never_released_by_the_handle_side_record() {
        RELEASED.store(0, Ordering::SeqCst);
        // A handle published without a record has nothing to hand back.
        assert!(BackendOwner::default().take_typed::<u64>().is_none());

        {
            let mut owner = BackendOwner::new(Box::new(Probe));
            // A foreign type must leave the record in place instead of taking it
            // apart.
            assert!(owner.take_typed::<u64>().is_none());
            assert_eq!(RELEASED.load(Ordering::SeqCst), 0);
        }

        // Leaving the scope dropped the handle-side record without running the
        // backend release.
        assert_eq!(RELEASED.load(Ordering::SeqCst), 0);
        // An independent record still reports its own release.
        drop(Probe);
        assert_eq!(RELEASED.load(Ordering::SeqCst), 1);
    }
}
