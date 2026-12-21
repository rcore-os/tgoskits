//! CPU page ownership and the render device's owner-specific DMA attachment.

use alloc::{sync::Arc, vec::Vec};
use core::num::NonZeroUsize;

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddrRange};
use dma_api::{DeviceDma, DmaAccessError, DmaDirection, DmaError, DmaMapping};
use rdif_display::transaction::DisplayError;
use virtio_gpu::render::{DmaAttachment, GpuError};

use crate::SharedFramebuffer;

/// Retains the allocation and the exact mapping admitted to one GPU owner.
pub struct MappableBacking {
    storage: Arc<SharedFramebuffer>,
    mapping: DmaMapping,
    segments: Vec<dma_api::DmaSegment>,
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
        let provider = storage
            .shared_buffer()
            .direct_attachment(dma, DmaDirection::Bidirectional)
            .map_err(|error| match error {
                DmaAccessError::Dma(DmaError::NoMemory) => GpuError::OutOfMemory,
                _ => GpuError::Unsupported,
            })?;
        let segments = provider.segments().to_vec();
        // SAFETY: `provider` was translated by and retains the same real
        // storage and exact device capability supplied here.
        let mapping = unsafe { DmaMapping::from_backing(dma, provider) }
            .map_err(|_| GpuError::Unsupported)?;
        Arc::try_new(Self {
            storage,
            mapping,
            segments,
        })
        .map_err(|_| GpuError::OutOfMemory)
    }

    /// Returns the backing proof and immutable segments for this exact owner.
    pub fn attachment(&self) -> Arc<DmaAttachment> {
        // SAFETY: `segments` were copied from the provider used to construct
        // `mapping`, and `mapping` retains that provider and storage.
        Arc::new(unsafe {
            DmaAttachment::from_mapping(self.mapping.clone(), self.segments.clone())
        })
    }

    /// CPU pages for mmap and PRIME export, independent of bus offsets.
    pub fn physical(&self) -> PhysAddrRange {
        self.storage.physical()
    }
}
