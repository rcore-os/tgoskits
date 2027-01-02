//! Owned-DMA, IRQ-driven block adapter for [`Sdhci`].

use dma_api::DeviceDma;
pub use rdif_block::{
    BlkError, BlockController, CompletedRequest, ControllerEvent, ControllerState,
    ControllerUpdate, HardIrqHandler, HardwareQueue, OwnedRequest, QueueInfo, QueueLimits,
    RequestFlags, RequestId as RdifRequestId, RequestOp, SubmitError,
};
#[cfg(test)]
use sdmmc_host::block_queue as protocol_rdif_config;
pub use sdmmc_host::block_queue::BlockConfig;

use crate::{ADMA2_MAX_BLOCKS, ADMA2_MAX_TRANSFER_SIZE, DWC_MSHC_ADMA_BOUNDARY};

/// Builds an SDHCI block-queue configuration advertising the ADMA2 limits.
pub fn dma_config(name: &'static str, capacity_blocks: u64, dma: &DeviceDma) -> BlockConfig {
    BlockConfig::dma(name, capacity_blocks, dma)
        .with_max_blocks_per_request(ADMA2_MAX_BLOCKS)
        .with_max_segment_size(ADMA2_MAX_TRANSFER_SIZE)
        .with_segment_boundary(DWC_MSHC_ADMA_BOUNDARY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_config_advertises_adma_window() {
        let dma = dma_api::DeviceDma::new(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::NonCoherent,
                dma_api::DmaConstraints::new(u32::MAX as u64),
            ),
            &TEST_DMA,
        );
        let config = dma_config("sdhci", 16, &dma);
        let limits = config.limits;

        assert_eq!(limits.max_blocks_per_request, ADMA2_MAX_BLOCKS);
        assert_eq!(
            limits.dma.constraints().max_segment_size,
            Some(ADMA2_MAX_TRANSFER_SIZE)
        );
        assert_eq!(
            limits.dma.constraints().boundary,
            Some(DWC_MSHC_ADMA_BOUNDARY)
        );
        assert_eq!(limits.max_inflight, 1);
        assert!(config.uses_dma());
    }

    struct TestDma;
    static TEST_DMA: TestDma = TestDma;

    unsafe impl dma_api::DmaAllocation for TestDma {
        fn page_size(&self) -> usize {
            protocol_rdif_config::BLOCK_SIZE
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
}
