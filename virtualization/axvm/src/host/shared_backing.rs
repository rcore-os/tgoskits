//! Supply ivshmem BAR2 from the canonical ArceOS shared page owner.

use core::{mem::ManuallyDrop, num::NonZeroUsize};
use std::{format, sync::Arc};

use ax_api::modules::{
    ax_alloc::{PageRequest, UsageKind, global_allocator},
    ax_mm::{SharedBuffer, allocate_non_cacheable},
    dma_api::CpuMemoryType,
};
use ax_memory_addr::PAGE_SIZE_4K;
use axdevice::{
    IvshmemError, SharedMemory, SharedMemoryProvider, SharedMemoryRequest, SharedMemoryType,
};

struct PlatformSharedMemoryProvider;

/// Creates the provider shared by all ivshmem links in this registry.
pub fn platform_shared_memory_provider() -> Arc<dyn SharedMemoryProvider> {
    Arc::new(PlatformSharedMemoryProvider)
}

// SAFETY: each answer owns a fresh contiguous run. Both bases and the cache
// policy come from the same zeroed buffer, held until explicit retirement.
unsafe impl SharedMemoryProvider for PlatformSharedMemoryProvider {
    fn acquire(&self, request: SharedMemoryRequest) -> Result<Box<dyn SharedMemory>, IvshmemError> {
        let invalid = || IvshmemError::InvalidBacking {
            detail: format!("invalid ivshmem extent {request:?}"),
        };
        let size = usize::try_from(request.size()).map_err(|_| invalid())?;
        let alignment = usize::try_from(request.alignment()).map_err(|_| invalid())?;
        if !size.is_multiple_of(PAGE_SIZE_4K)
            || alignment < PAGE_SIZE_4K
            || !alignment.is_power_of_two()
        {
            return Err(invalid());
        }
        let len = NonZeroUsize::new(size).ok_or_else(invalid)?;
        let count = NonZeroUsize::new(size / PAGE_SIZE_4K).ok_or_else(invalid)?;
        let mut pages = PageRequest::contiguous(count, UsageKind::VirtMem);
        pages.physical_alignment = alignment;
        pages.virtual_alignment = alignment;
        let buffer = match request.memory_type() {
            SharedMemoryType::WriteBack => {
                let owner = global_allocator().allocate_pages(pages).map_err(|_| {
                    IvshmemError::AllocationFailed {
                        operation: "allocate ivshmem pages",
                    }
                })?;
                // SAFETY: fresh allocator pages still have their canonical WB
                // mapping. No address has been handed to a guest or device.
                unsafe { SharedBuffer::from_fresh_pages(owner, len) }
            }
            SharedMemoryType::NonCacheable => {
                let owner = allocate_non_cacheable(pages).map_err(|error| match error {
                    ax_api::modules::ax_mm::MmError::Unsupported => {
                        IvshmemError::UnsupportedSharedMemory {
                            detail: "host cannot provide non-cacheable ivshmem pages",
                        }
                    }
                    _ => IvshmemError::AllocationFailed {
                        operation: "allocate non-cacheable ivshmem pages",
                    },
                })?;
                // SAFETY: the provider has switched the exclusive run. We have
                // not published either address and preserve its NC mapping.
                unsafe { SharedBuffer::from_non_cacheable(owner, len) }
            }
        }
        .map_err(|error| IvshmemError::InvalidBacking {
            detail: format!("cannot initialize ivshmem backing: {error}"),
        })?;
        let Some(segment) = buffer.contiguous_segment() else {
            // SAFETY: no address has left this function.
            unsafe { buffer.release_after_retirement() }.map_err(retirement_error)?;
            return Err(invalid());
        };
        Ok(Box::new(SharedBufferOwner {
            buffer: ManuallyDrop::new(buffer),
            hpa: segment.physical_start.as_usize() as u64,
            cpu: segment.virtual_start.as_usize(),
        }))
    }
}

fn retirement_error(error: ax_api::modules::ax_mm::MmError) -> IvshmemError {
    IvshmemError::InvalidBacking {
        detail: format!("ivshmem retirement failed: {error}"),
    }
}

struct SharedBufferOwner {
    // Dropping a link alone does not invalidate guest translations.
    buffer: ManuallyDrop<SharedBuffer>,
    hpa: u64,
    cpu: usize,
}

// SAFETY: the two bases describe the same contiguous run. Only retire can
// release this owner, and no Rust references to guest bytes are exposed.
unsafe impl SharedMemory for SharedBufferOwner {
    fn hpa_base(&self) -> u64 {
        self.hpa
    }

    fn cpu_virtual_base(&self) -> *mut u8 {
        self.cpu as *mut u8
    }

    fn size(&self) -> u64 {
        self.buffer.mapped_len() as u64
    }

    fn memory_type(&self) -> SharedMemoryType {
        match self.buffer.cpu_memory_type() {
            CpuMemoryType::WriteBack => SharedMemoryType::WriteBack,
            CpuMemoryType::NonCacheable => SharedMemoryType::NonCacheable,
        }
    }

    unsafe fn retire(self: Box<Self>) -> Result<(), IvshmemError> {
        let buffer = ManuallyDrop::into_inner(self.buffer);
        // SAFETY: the caller has retired all guest, host and device access.
        unsafe { buffer.release_after_retirement() }.map_err(retirement_error)
    }
}
