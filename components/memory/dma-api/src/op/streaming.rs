use core::{num::NonZeroUsize, ptr::NonNull};

use crate::{DmaConstraints, DmaDirection, DmaError, DmaMapHandle};

/// Temporary mappings of caller-owned memory.
///
/// # Safety
///
/// Keep the source address and logical extent intact. A distinct bounce
/// allocation must be live, disjoint from the source, and large enough for
/// every transfer. The borrow ends on unmap **even on error**. If invalidation
/// can fail, map backend-owned bounce pages rather than borrowed pages.
/// Retain any still reachable storage and IOVA on failure.
/// The same trusted backend must compose a real `DmaCache` capability whose
/// lifetime covers every live handle. For non-coherent write-back memory,
/// cache maintenance must not be faked or substituted with a fence, and any
/// required bounce copy must be guaranteed by the implementation.
pub unsafe trait DmaStreaming {
    /// Maps an existing caller-owned buffer for streaming DMA.
    ///
    /// # Safety
    ///
    /// `addr..addr + size` must remain live until `unmap_streaming`, and CPU
    /// access while the device owns the mapping must follow the sync contract.
    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError>;

    /// Consume the mapping and release its resources or quarantine them.
    ///
    /// # Safety
    /// The handle must have been returned by this backend's `map_streaming`;
    /// the device must have stopped and all copy-back must be complete.
    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError>;
}
