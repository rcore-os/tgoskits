//! CPU page ownership and the render device's view of those same bytes.

use alloc::{boxed::Box, sync::Arc};
use core::{num::NonZeroUsize, ops::Range};

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddrRange};
use dma_api::{DeviceDma, DmaAccessError, DmaDirection, DmaError, DmaSharedMappingBacking};
use rdif_display::transaction::DisplayError;
use virtio_gpu::render::{Backing, DmaDomainId, DmaSegment, GpuError};

use crate::SharedFramebuffer;

/// Retains the allocation for user mappings and its device-specific translation
/// for GPU resources. Neither view grants exclusive CPU access to shared pages.
pub struct MappableBacking {
    storage: Arc<SharedFramebuffer>,
    attachment: Box<dyn DmaSharedMappingBacking>,
}

impl MappableBacking {
    pub(crate) fn allocate(dma: &DeviceDma, len: NonZeroUsize) -> Result<Arc<Self>, GpuError> {
        let size = len
            .get()
            .checked_next_multiple_of(PAGE_SIZE_4K)
            .and_then(NonZeroUsize::new)
            .ok_or(GpuError::InvalidArgument)?;
        let storage =
            SharedFramebuffer::allocate_storage(dma, size).map_err(|error| match error {
                DisplayError::OutOfMemory => GpuError::OutOfMemory,
                DisplayError::InvalidImage => GpuError::InvalidArgument,
                _ => GpuError::Unsupported,
            })?;
        let attachment = storage
            .shared_buffer()
            .direct_attachment(dma, DmaDirection::Bidirectional)
            .map_err(|error| match error {
                DmaAccessError::Dma(DmaError::NoMemory) => GpuError::OutOfMemory,
                _ => GpuError::Unsupported,
            })?;
        Arc::try_new(Self {
            storage,
            attachment,
        })
        .map_err(|_| GpuError::OutOfMemory)
    }

    /// Share the same allocation with a resource that outlives the user mapping.
    pub fn backing(self: &Arc<Self>) -> Arc<dyn Backing> {
        self.clone()
    }

    /// CPU pages for mmap and PRIME export, independent of bus offsets.
    pub fn physical(&self) -> PhysAddrRange {
        self.storage.physical()
    }
}

// SAFETY: SharedFramebuffer requires coherent direct DMA and owns all
// page-aligned bytes. The immutable attachment was derived from that owner
// and holds its pages and bus translation through the final resource release.
// Coherent devices require no cache maintenance at either ownership boundary.
unsafe impl Backing for MappableBacking {
    fn len(&self) -> usize {
        self.physical().size()
    }

    fn domain_id(&self) -> DmaDomainId {
        self.attachment.device().info().domain()
    }

    fn segments(&self) -> &[DmaSegment] {
        self.attachment.segments()
    }

    fn sync_for_device(&self, range: Range<usize>) -> Result<(), GpuError> {
        if range.start > range.end || range.end > self.len() {
            return Err(GpuError::InvalidArgument);
        }
        Ok(())
    }

    fn sync_for_cpu(&self, range: Range<usize>) -> Result<(), GpuError> {
        self.sync_for_device(range)
    }
}
