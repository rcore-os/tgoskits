//! Identity DMA for the in-process protocol host.
use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};

use dma_api::DmaDomainId;
use virtio_drivers::PAGE_SIZE;

struct TestDma;

pub(crate) fn test_dma() -> Result<dma_api::DeviceDma, crate::Error> {
    Ok(dma_api::DeviceDma::new(
        dma_api::DmaDeviceInfo::new(
            DmaDomainId::Direct,
            dma_api::DmaCoherency::Coherent,
            dma_api::DmaConstraints::new(u64::MAX),
        ),
        &TestDma,
    ))
}

unsafe impl dma_api::DmaAllocation for TestDma {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    unsafe fn alloc_contiguous(
        &self,
        _: dma_api::DmaConstraints,
        layout: Layout,
    ) -> Result<dma_api::DmaAllocHandle, dma_api::DmaError> {
        // SAFETY: DMA allocations have a nonzero layout. The test host reads
        // the same address as the driver until dealloc_contiguous.
        unsafe {
            let ptr = NonNull::new(alloc::alloc::alloc_zeroed(layout))
                .ok_or(dma_api::DmaError::NoMemory)?;
            Ok(dma_api::DmaAllocHandle::new(
                ptr,
                ptr,
                (ptr.as_ptr() as u64).into(),
                layout,
            ))
        }
    }

    unsafe fn dealloc_contiguous(
        &self,
        handle: dma_api::DmaAllocHandle,
    ) -> Result<(), dma_api::DmaError> {
        // SAFETY: this is the original allocation, released after queue reset.
        unsafe { alloc::alloc::dealloc(handle.as_ptr().as_ptr(), handle.layout()) }
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        _: dma_api::DmaConstraints,
        _: Layout,
    ) -> Result<dma_api::DmaAllocHandle, dma_api::DmaError> {
        unreachable!("test host is coherent")
    }

    unsafe fn dealloc_coherent(&self, _: dma_api::DmaAllocHandle) -> Result<(), dma_api::DmaError> {
        unreachable!("test host is coherent")
    }
}

unsafe impl dma_api::DmaStreaming for TestDma {
    unsafe fn map_streaming(
        &self,
        _: dma_api::DmaConstraints,
        _: NonNull<u8>,
        _: NonZeroUsize,
        _: dma_api::DmaDirection,
    ) -> Result<dma_api::DmaMapHandle, dma_api::DmaError> {
        Err(dma_api::DmaError::MappingFailed)
    }

    unsafe fn unmap_streaming(&self, _: dma_api::DmaMapHandle) -> Result<(), dma_api::DmaError> {
        unreachable!()
    }
}

impl dma_api::DmaBinding for TestDma {}

impl dma_api::DmaCache for TestDma {}
