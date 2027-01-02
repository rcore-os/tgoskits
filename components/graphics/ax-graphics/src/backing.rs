//! CPU page ownership and the render device's owner-specific DMA attachment.

use alloc::sync::Arc;
use core::num::NonZeroUsize;

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddrRange};
use dma_api::{DeviceDma, DmaAccessError, DmaDirection, DmaError, DmaMapping};
use rdif_display::transaction::DisplayError;
use virtio_gpu::render::GpuError;

use crate::SharedFramebuffer;

/// Retains the allocation and the exact mapping admitted to one GPU owner.
pub struct MappableBacking {
    storage: Arc<SharedFramebuffer>,
    mapping: DmaMapping,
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
        let mapping = storage
            .shared_buffer()
            .attach_with_owner(dma, DmaDirection::Bidirectional, ())
            .map_err(|error| match error {
                DmaAccessError::Dma(DmaError::NoMemory) => GpuError::OutOfMemory,
                _ => GpuError::Unsupported,
            })?;
        Arc::try_new(Self { storage, mapping }).map_err(|_| GpuError::OutOfMemory)
    }

    /// Shares the mapping already established for the allocating device.
    pub fn dma_mapping(&self) -> DmaMapping {
        self.mapping.clone()
    }

    /// Establishes a device-specific mapping from the owned pages, not from
    /// the allocating device's bus addresses.
    pub fn attach(
        &self,
        dma: &DeviceDma,
        direction: DmaDirection,
    ) -> Result<DmaMapping, DmaAccessError> {
        self.storage
            .shared_buffer()
            .attach_with_owner(dma, direction, ())
    }

    /// CPU pages for mmap and PRIME export, independent of bus offsets.
    pub fn physical(&self) -> PhysAddrRange {
        self.storage.physical()
    }
}
