//! A DMA capability for inspecting queue configuration without hardware.

pub(super) fn test_dma() -> dma_api::DeviceDma {
    dma_api::DeviceDma::new(
        dma_api::DmaDeviceInfo::new(
            dma_api::DmaDomainId::Direct,
            dma_api::DmaCoherency::NonCoherent,
            dma_api::DmaConstraints::new(u32::MAX as u64),
        ),
        &TEST_DMA,
    )
}

struct TestDma;
static TEST_DMA: TestDma = TestDma;

// SAFETY: This queue-configuration fixture never creates live allocations.
unsafe impl dma_api::DmaAllocation for TestDma {
    fn page_size(&self) -> usize {
        sdmmc_protocol::rdif::config::BLOCK_SIZE
    }

    unsafe fn alloc_contiguous(
        &self,
        _constraints: dma_api::DmaConstraints,
        _layout: core::alloc::Layout,
    ) -> Result<dma_api::DmaAllocHandle, dma_api::DmaError> {
        Err(dma_api::DmaError::NoMemory)
    }

    unsafe fn dealloc_contiguous(
        &self,
        _handle: dma_api::DmaAllocHandle,
    ) -> Result<(), dma_api::DmaError> {
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        _constraints: dma_api::DmaConstraints,
        _layout: core::alloc::Layout,
    ) -> Result<dma_api::DmaAllocHandle, dma_api::DmaError> {
        Err(dma_api::DmaError::NoMemory)
    }

    unsafe fn dealloc_coherent(
        &self,
        _handle: dma_api::DmaAllocHandle,
    ) -> Result<(), dma_api::DmaError> {
        Ok(())
    }
}

// SAFETY: No streaming mapping can be created or reach hardware.
unsafe impl dma_api::DmaStreaming for TestDma {
    unsafe fn map_streaming(
        &self,
        _constraints: dma_api::DmaConstraints,
        _addr: core::ptr::NonNull<u8>,
        _size: core::num::NonZeroUsize,
        _direction: dma_api::DmaDirection,
    ) -> Result<dma_api::DmaMapHandle, dma_api::DmaError> {
        Err(dma_api::DmaError::NoMemory)
    }

    unsafe fn unmap_streaming(
        &self,
        _handle: dma_api::DmaMapHandle,
    ) -> Result<(), dma_api::DmaError> {
        Ok(())
    }
}

impl dma_api::DmaBinding for TestDma {}

impl dma_api::DmaCache for TestDma {}
