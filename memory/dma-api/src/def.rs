use core::{alloc::Layout, cmp::PartialOrd, num::NonZeroU64, ptr::NonNull};

use derive_more::{
    Add, AddAssign, Debug, Display, Div, From, Into, Mul, MulAssign, Sub, SubAssign,
};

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
    /// Device addresses are physical addresses shared by direct-mapped devices.
    Direct,
    /// Device addresses are translated in the identified IOMMU domain.
    Translated(NonZeroU64),
}

/// Device-visible DMA constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaConstraints {
    /// Inclusive maximum device-visible address accepted by the device.
    pub addr_mask: u64,
    /// Minimum required alignment of the DMA address in bytes.
    pub align: usize,
    /// Optional byte boundary that a single DMA segment must not cross.
    pub boundary: Option<usize>,
    /// Optional maximum size of one DMA segment in bytes.
    pub max_segment_size: Option<usize>,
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
    /// `addr_mask` with byte alignment and no boundary or segment-size limit.
    pub const fn new(addr_mask: u64) -> Self {
        Self {
            addr_mask,
            align: 1,
            boundary: None,
            max_segment_size: None,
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
    /// The allocated DMA address range exceeds the device's inclusive mask.
    #[error("DMA address {addr} does not match device mask {mask:#X}")]
    DmaMaskNotMatch {
        /// Address returned by the backend.
        addr: DmaAddr,
        /// Inclusive address limit imposed by the device.
        mask: u64,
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
/// # Safety
///
/// Implementors must be `Copy`, have no invalid all-zero bit pattern, and must
/// not own resources or references whose validity can be broken by raw device
/// writes.
pub unsafe trait DmaPod: Copy {}

unsafe impl<T: Copy> DmaPod for T {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
/// Opaque ownership token for one live contiguous or coherent DMA allocation.
///
/// The handle carries both the CPU-visible mapping and the allocator-owned
/// address needed by the backend to release the allocation.
pub struct DmaAllocHandle {
    pub(crate) cpu_addr: NonNull<u8>,
    pub(crate) allocation_addr: NonNull<u8>,
    pub(crate) dma_addr: DmaAddr,
    pub(crate) layout: Layout,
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
    pub unsafe fn new(
        cpu_addr: NonNull<u8>,
        allocation_addr: NonNull<u8>,
        dma_addr: DmaAddr,
        layout: Layout,
    ) -> Self {
        Self {
            cpu_addr,
            allocation_addr,
            dma_addr,
            layout,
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

    /// Returns the layout used to allocate this handle.
    pub fn layout(&self) -> Layout {
        self.layout
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
/// Opaque ownership token for one live streaming DMA mapping.
///
/// The handle pairs the caller-visible CPU pointer with the device-visible
/// address and optional bounce buffer retained until the mapping is removed.
pub struct DmaMapHandle {
    pub(crate) cpu_addr: NonNull<u8>,
    pub(crate) dma_addr: DmaAddr,
    pub(crate) layout: Layout,
    pub(crate) bounce_ptr: Option<NonNull<u8>>,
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
}
