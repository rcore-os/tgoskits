extern crate alloc;

use alloc::{vec, vec::Vec};

use rdif_block::{
    BlkError, DeviceInfo, OwnedRequest, QueueInfo, QueueLimits, RequestFlags, RequestOp,
    TransferPlanner, TransferRuntimeCaps, validate_owned_request, validate_owned_request_shape,
};

fn dma_info(mask: u64, coherency: dma_api::DmaCoherency) -> dma_api::DmaDeviceInfo {
    dma_api::DmaDeviceInfo::new(
        dma_api::DmaDomainId::Direct,
        coherency,
        dma_api::DmaConstraints::new(mask),
    )
}

fn queue_info_with(limits: QueueLimits) -> QueueInfo {
    QueueInfo {
        id: 0,
        device: DeviceInfo::new(64, 512),
        limits,
    }
}

/// Backend that never hands out DMA memory.
///
/// The admission tests below exercise metadata-only checks, so a capability
/// identity is all they need from the device.
struct NoAllocDmaOp;

unsafe impl dma_api::DmaAllocation for NoAllocDmaOp {
    fn page_size(&self) -> usize {
        4096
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

unsafe impl dma_api::DmaStreaming for NoAllocDmaOp {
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

impl dma_api::DmaBinding for NoAllocDmaOp {}

impl dma_api::DmaCache for NoAllocDmaOp {}

/// Creates one queue-side DMA capability for the metadata-only tests.
fn capability() -> dma_api::DeviceDma {
    static OP: NoAllocDmaOp = NoAllocDmaOp;
    dma_api::DeviceDma::new(dma_info(u64::MAX, dma_api::DmaCoherency::NonCoherent), &OP)
}

/// Runs the queue admission check used by the flag, capacity and shape tests.
///
/// Those requests carry no payload, so a shared test capability is enough to
/// reach the checks under test. Payload ownership is covered separately in
/// `src/request.rs`.
fn validate_metadata(queue_info: QueueInfo, request: &OwnedRequest) -> Result<(), BlkError> {
    validate_owned_request(queue_info, &capability(), request)
}

fn flush_request() -> OwnedRequest {
    OwnedRequest {
        op: RequestOp::Flush,
        lba: 0,
        block_count: 0,
        data: None,
        flags: RequestFlags::NONE,
    }
}

#[test]
fn rdif_block_errors_map_to_io_kinds() {
    assert!(matches!(
        rdif_block::io::ErrorKind::from(BlkError::NotSupported),
        rdif_block::io::ErrorKind::Unsupported
    ));
    assert!(matches!(
        rdif_block::io::ErrorKind::from(BlkError::Retry),
        rdif_block::io::ErrorKind::Interrupted
    ));
    assert!(matches!(
        rdif_block::io::ErrorKind::from(BlkError::NoMemory),
        rdif_block::io::ErrorKind::OutOfMemory
    ));
    assert!(matches!(
        rdif_block::io::ErrorKind::from(BlkError::InvalidRequest),
        rdif_block::io::ErrorKind::InvalidParameter {
            name: "block request"
        }
    ));
    assert!(matches!(
        rdif_block::io::ErrorKind::from(BlkError::Io),
        rdif_block::io::ErrorKind::Other(_)
    ));
    assert!(matches!(
        rdif_block::io::ErrorKind::from(BlkError::InvalidBlockIndex(17)),
        rdif_block::io::ErrorKind::NotAvailable
    ));
    assert_eq!(
        BlkError::from(dma_api::DmaError::NoMemory),
        BlkError::NoMemory
    );
    assert_eq!(
        BlkError::from(dma_api::DmaError::SegmentTooLarge { size: 2, max: 1 }),
        BlkError::Io
    );
}

#[test]
fn rdif_block_owned_request_validation_rejects_invalid_shapes_and_flags() {
    let info = DeviceInfo::new(64, 512);
    let limits = QueueLimits {
        max_blocks_per_request: 8,
        supports_flush: true,
        supported_flags: RequestFlags::FUA | RequestFlags::PREFLUSH,
        ..QueueLimits::simple(512, dma_info(u64::MAX, dma_api::DmaCoherency::NonCoherent))
    };

    let flush = flush_request();
    assert_eq!(validate_owned_request_shape(info, limits, &flush), Ok(()));
    assert_eq!(validate_metadata(queue_info_with(limits), &flush), Ok(()));

    let missing_dma = OwnedRequest {
        op: RequestOp::Read,
        lba: 0,
        block_count: 1,
        data: None,
        flags: RequestFlags::NONE,
    };
    assert_eq!(
        validate_owned_request_shape(info, limits, &missing_dma),
        Err(BlkError::InvalidRequest)
    );

    let malformed_flush = OwnedRequest {
        block_count: 1,
        ..flush_request()
    };
    assert_eq!(
        validate_owned_request_shape(info, limits, &malformed_flush),
        Err(BlkError::InvalidRequest)
    );

    let unsupported_preflush = OwnedRequest {
        flags: RequestFlags::PREFLUSH,
        ..flush_request()
    };
    assert_eq!(
        validate_metadata(
            queue_info_with(QueueLimits::simple(
                512,
                dma_info(u64::MAX, dma_api::DmaCoherency::NonCoherent),
            )),
            &unsupported_preflush
        ),
        Err(BlkError::NotSupported)
    );

    // Range mutation has its own limit and does not require DMA capacity.
    let zero_limits = QueueLimits {
        max_write_zeroes_blocks: 16,
        max_blocks_per_request: 1,
        max_segments: 0,
        ..limits
    };
    let mut zero = OwnedRequest {
        op: RequestOp::WriteZeroes,
        lba: 48,
        block_count: 16,
        data: None,
        flags: RequestFlags::NONE,
    };
    assert!(
        !zero.is_data_op(),
        "zeroing does not transfer a DMA payload"
    );
    assert_eq!(
        validate_metadata(queue_info_with(zero_limits), &zero),
        Ok(())
    );
    zero.flags = RequestFlags::NOWAIT;
    assert_eq!(
        validate_metadata(queue_info_with(zero_limits), &zero),
        Ok(())
    );
    for flags in [RequestFlags::FUA, RequestFlags::PREFLUSH] {
        zero.flags = flags;
        assert_eq!(
            validate_metadata(queue_info_with(zero_limits), &zero),
            Err(BlkError::NotSupported),
            "global DMA-write flags must not grant zeroing durability semantics"
        );
    }
    zero.flags = RequestFlags::NONE;
    assert_eq!(
        validate_metadata(queue_info_with(limits), &zero),
        Err(BlkError::NotSupported)
    );
    let mut read_only = queue_info_with(zero_limits);
    read_only.device.read_only = true;
    assert_eq!(
        validate_metadata(read_only, &zero),
        Err(BlkError::NotSupported)
    );
    for (lba, blocks) in [(0, 0), (0, 17), (49, 16), (u64::MAX, 1)] {
        zero.lba = lba;
        zero.block_count = blocks;
        assert_eq!(
            validate_metadata(queue_info_with(zero_limits), &zero),
            Err(BlkError::InvalidBlockIndex(lba))
        );
    }
    let mut huge_device = queue_info_with(zero_limits);
    huge_device.device.num_blocks = u64::MAX;
    zero.lba = u64::MAX - 7;
    zero.block_count = 16;
    assert_eq!(
        validate_metadata(huge_device, &zero),
        Err(BlkError::InvalidBlockIndex(zero.lba)),
        "range-end arithmetic must not wrap into the device"
    );
}

#[test]
fn rdif_block_transfer_planner_splits_chunks_and_segments() {
    let device = DeviceInfo::new(64, 512);
    let limits = QueueLimits {
        dma: dma_info(u64::MAX, dma_api::DmaCoherency::NonCoherent).with_constraints(
            dma_api::DmaConstraints::new(u64::MAX)
                .with_align(512)
                .with_max_segment_size(512),
        ),
        max_blocks_per_request: 4,
        max_segments: 2,
        ..QueueLimits::simple(512, dma_info(u64::MAX, dma_api::DmaCoherency::NonCoherent))
    };
    let caps = TransferRuntimeCaps::new(4096, 2);
    let planner = TransferPlanner::new(device, limits, caps).unwrap();
    assert_eq!(planner.chunk_size(), 1024);

    let mut plan = planner.plan_from(2, 2048, 128).unwrap();
    let first = plan.next().unwrap();
    assert_eq!(first.lba, 2);
    assert_eq!(first.block_count, 2);
    assert_eq!(first.byte_offset, 128);
    assert_eq!(first.byte_len, 1024);
    assert_eq!(
        first.segments().collect::<Vec<_>>(),
        vec![
            rdif_block::TransferSegment {
                byte_offset: 0,
                byte_len: 512
            },
            rdif_block::TransferSegment {
                byte_offset: 512,
                byte_len: 512
            }
        ]
    );
    assert_eq!(plan.next().unwrap().lba, 4);
    assert!(plan.next().is_none());

    assert!(matches!(
        planner.plan(0, 513),
        Err(BlkError::InvalidRequest)
    ));
    assert!(matches!(
        TransferPlanner::new(
            DeviceInfo::new(64, 0),
            QueueLimits::simple(512, dma_info(u64::MAX, dma_api::DmaCoherency::NonCoherent),),
            caps
        ),
        Err(BlkError::InvalidRequest)
    ));
}
