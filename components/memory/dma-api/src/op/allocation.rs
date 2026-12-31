use core::alloc::Layout;

use crate::{DmaAllocHandle, DmaConstraints, DmaError};

/// Allocations owned by a device and retired through the issuing backend.
///
/// # Safety
///
/// A successful allocation must expose a unique, live CPU range matching the
/// requested layout and its device mapping. Keep both valid until release.
/// A partial installation must be unwound and invalidated before reuse. On
/// unconfirmed invalidation retain the pages and IOVA in quarantine, including
/// after a release error: the handle is consumed and must not be retried.
/// The same trusted backend must compose a real `DmaCache` capability whose
/// lifetime covers every live handle. For non-coherent write-back memory,
/// cache maintenance must not be faked or substituted with a fence, and any
/// required bounce copy must be guaranteed by the implementation.
pub unsafe trait DmaAllocation {
    /// Allocation granularity in bytes.
    fn page_size(&self) -> usize;

    /// Allocate normal, write-back memory. Report physical, IOVA and
    /// translation failures separately.
    ///
    /// # Safety
    /// The caller must initialize the range before reading or publishing it,
    /// and return a successful allocation only to this backend.
    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError>;

    /// Consume the allocation, including any private owner record.
    ///
    /// # Safety
    /// The handle must come from this backend's `alloc_contiguous`. No CPU
    /// reference or outstanding device access may survive its release.
    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError>;

    /// Allocate memory with a coherent CPU view for a non-coherent device.
    /// Keep any original mapping needed to undo an alias in the handle.
    ///
    /// # Safety
    /// The caller must initialize the range before reading or publishing it,
    /// and return a successful allocation only to this backend.
    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError>;

    /// Restore the original mapping policy and consume the allocation.
    ///
    /// # Safety
    /// The handle must come from this backend's `alloc_coherent`. No CPU
    /// reference or outstanding device access may survive its release.
    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError>;
}
