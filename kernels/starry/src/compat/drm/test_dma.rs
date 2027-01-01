//! Coherent CPU-backed DMA for DRM host tests only.

use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};

use dma_api::{
    DeviceDma, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency,
    DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaStreaming,
};

pub(super) fn device() -> DeviceDma {
    DeviceDma::new(
    DmaDeviceInfo::new(
        DmaDomainId::Direct,
        DmaCoherency::Coherent,
        DmaConstraints::new(u64::MAX),
    ),
    &TestDma,
)
}

struct TestDma;

// SAFETY: Only host memory is exposed; deallocation uses the retained layout.
unsafe impl DmaAllocation for TestDma {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        _: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        // SAFETY: The pool supplies a nonempty layout and keeps this allocation
        // until the last mapping or device access drops.
        unsafe {
            let ptr =
                NonNull::new(alloc::alloc::alloc_zeroed(layout)).ok_or(DmaError::NoMemory)?;
            // The simulated device uses the allocation's CPU address.
            Ok(DmaAllocHandle::new(
                ptr,
                ptr,
                (ptr.as_ptr() as u64).into(),
                layout,
            ))
        }
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        // SAFETY: This handle describes the same live allocation and original layout.
        unsafe { alloc::alloc::dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        _: DmaConstraints,
        _: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unreachable!("test device is coherent")
    }

    unsafe fn dealloc_coherent(&self, _: DmaAllocHandle) -> Result<(), DmaError> {
        unreachable!("test device is coherent")
    }
}

// SAFETY: No streaming mapping can be created or reach hardware.
unsafe impl DmaStreaming for TestDma {
    unsafe fn map_streaming(
        &self,
        _: DmaConstraints,
        _: NonNull<u8>,
        _: NonZeroUsize,
        _: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        Err(DmaError::MappingFailed)
    }

    unsafe fn unmap_streaming(&self, _: DmaMapHandle) -> Result<(), DmaError> {
        unreachable!("no streaming mappings created")
    }
}

impl DmaBinding for TestDma {}

impl DmaCache for TestDma {}
