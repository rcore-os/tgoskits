//! Identity DMA for the in-process protocol host.
use alloc::boxed::Box;
#[cfg(feature = "render")]
use alloc::sync::Arc;
use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};

use ax_virtio_transport::PAGE_SIZE;
use dma_api::{DeviceDma, DmaDeviceInfo, DmaDomainId};

struct TestDma {
    on_release: Option<Box<dyn Fn() + Send + Sync>>,
}

static TEST_DMA: TestDma = TestDma { on_release: None };

pub(crate) fn test_dma() -> Result<DeviceDma, crate::Error> {
    Ok(DeviceDma::new(test_info(), &TEST_DMA))
}

#[cfg(feature = "render")]
pub(crate) fn observed_test_dma(
    on_release: impl Fn() + Send + Sync + 'static,
) -> Result<DeviceDma, crate::Error> {
    DeviceDma::new_shared(
        test_info(),
        Arc::new(TestDma {
            on_release: Some(Box::new(on_release)),
        }),
    )
    .map_err(|_| crate::Error::DmaError)
}

fn test_info() -> DmaDeviceInfo {
    DmaDeviceInfo::new(
        DmaDomainId::Direct,
        dma_api::DmaCoherency::Coherent,
        dma_api::DmaConstraints::new(u64::MAX),
    )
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
        if let Some(on_release) = &self.on_release {
            on_release();
        }
        // SAFETY: the handle names the original allocation and layout.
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
