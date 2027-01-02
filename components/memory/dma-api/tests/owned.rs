extern crate alloc;

#[path = "support/host_sync.rs"]
mod host_sync;

use alloc::{
    alloc::{alloc_zeroed, dealloc},
    collections::VecDeque,
    sync::Arc,
    vec,
};
use core::{
    alloc::Layout,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};
use std::sync::Mutex;

use dma_api::{
    CacheOps, CpuDmaBuffer, DeviceDma, DmaAccessError, DmaAddr, DmaAllocHandle, DmaAllocation,
    DmaBinding, DmaCache, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId,
    DmaError, DmaMapHandle, DmaSegment, DmaStreaming, PreparedDma,
};

struct ScriptedDmaOp {
    forced_addrs: Mutex<VecDeque<u64>>,
    alloc_count: AtomicUsize,
    dealloc_count: AtomicUsize,
    sync_to_device: AtomicUsize,
    sync_to_cpu: AtomicUsize,
}

impl ScriptedDmaOp {
    fn new(addrs: impl IntoIterator<Item = u64>) -> Arc<Self> {
        Arc::new(Self {
            forced_addrs: Mutex::new(addrs.into_iter().collect()),
            alloc_count: AtomicUsize::new(0),
            dealloc_count: AtomicUsize::new(0),
            sync_to_device: AtomicUsize::new(0),
            sync_to_cpu: AtomicUsize::new(0),
        })
    }

    fn reset_sync(&self) {
        self.sync_to_device.store(0, Ordering::SeqCst);
        self.sync_to_cpu.store(0, Ordering::SeqCst);
    }

    fn sync_counts(&self) -> (usize, usize) {
        (
            self.sync_to_device.load(Ordering::SeqCst),
            self.sync_to_cpu.load(Ordering::SeqCst),
        )
    }

    fn alloc_dealloc_counts(&self) -> (usize, usize) {
        (
            self.alloc_count.load(Ordering::SeqCst),
            self.dealloc_count.load(Ordering::SeqCst),
        )
    }
}

struct HostTestCacheOps;

static HOST_TEST_CACHE_OPS: HostTestCacheOps = HostTestCacheOps;

impl CacheOps for HostTestCacheOps {
    unsafe fn flush(&self, _addr: NonNull<u8>, _size: usize) {}

    unsafe fn invalidate(&self, _addr: NonNull<u8>, _size: usize) {}
}

// SAFETY: Host test allocations remain unique and live until release consumes
// the handle and its exact layout.
unsafe impl DmaAllocation for ScriptedDmaOp {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        _constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let addr = self
            .forced_addrs
            .lock()
            .unwrap()
            .pop_front()
            .ok_or(DmaError::NoMemory)?;
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
        self.alloc_count.fetch_add(1, Ordering::SeqCst);
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, DmaAddr::from(addr), layout) })
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        self.dealloc_count.fetch_add(1, Ordering::SeqCst);
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        _constraints: DmaConstraints,
        _layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        Err(DmaError::NoMemory)
    }

    unsafe fn dealloc_coherent(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
        Ok(())
    }
}

// SAFETY: Test backend never creates streaming mappings.
unsafe impl DmaStreaming for ScriptedDmaOp {
    unsafe fn map_streaming(
        &self,
        _constraints: DmaConstraints,
        _addr: NonNull<u8>,
        _size: NonZeroUsize,
        _direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        Err(DmaError::NoMemory)
    }

    unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
        Ok(())
    }
}

impl DmaBinding for ScriptedDmaOp {}

impl DmaCache for ScriptedDmaOp {
    fn cache_ops(&self) -> Option<&dyn CacheOps> {
        Some(&HOST_TEST_CACHE_OPS)
    }

    unsafe fn sync_alloc_for_device(
        &self,
        _handle: &DmaAllocHandle,
        _offset: usize,
        _size: usize,
        _direction: DmaDirection,
    ) {
        self.sync_to_device.fetch_add(1, Ordering::SeqCst);
    }

    unsafe fn sync_alloc_for_cpu(
        &self,
        _handle: &DmaAllocHandle,
        _offset: usize,
        _size: usize,
        _direction: DmaDirection,
    ) {
        self.sync_to_cpu.fetch_add(1, Ordering::SeqCst);
    }
}

fn nz(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).expect("test size must be non-zero")
}

fn expect_ok<T, E>(result: Result<T, E>, message: &str) -> T {
    match result {
        Ok(value) => value,
        Err(_) => panic!("{message}"),
    }
}

fn expect_err<T, E>(result: Result<T, E>, message: &str) -> E {
    match result {
        Ok(_) => panic!("{message}"),
        Err(error) => error,
    }
}

fn device(
    op: Arc<ScriptedDmaOp>,
    coherency: DmaCoherency,
    constraints: DmaConstraints,
) -> DeviceDma {
    DeviceDma::new_shared(
        DmaDeviceInfo::new(DmaDomainId::Direct, coherency, constraints),
        op,
    )
    .expect("direct shared device capability")
}

fn buffer_with_byte(
    device: &DeviceDma,
    len: usize,
    direction: DmaDirection,
    byte: u8,
) -> CpuDmaBuffer {
    let mut buffer =
        CpuDmaBuffer::new_zero(device, nz(len), 1, direction).expect("allocate buffer");
    buffer.copy_from_slice_cpu(&vec![byte; len]);
    buffer
}

#[test]
fn inline_single_buffer_fast_path_preserves_single_accessors() {
    let op = ScriptedDmaOp::new([0x1000, 0x3000]);
    let dev = device(
        Arc::clone(&op),
        DmaCoherency::NonCoherent,
        DmaConstraints::new(u64::MAX).with_align(512),
    );

    let buf = buffer_with_byte(&dev, 512, DmaDirection::ToDevice, 0x33);
    let expected_ptr = buf.cpu_ptr();
    let expected_seg = buf.segment();
    let prepared = buf.prepare_for_device();
    assert_eq!(prepared.segments(), &[expected_seg]);
    assert_eq!(prepared.single_segment(), Some(expected_seg));
    assert_eq!(prepared.single_dma_addr(), Some(DmaAddr::from(0x1000)));
    assert_eq!(prepared.single_cpu_ptr(), Some(expected_ptr));
    assert_eq!(prepared.part_count(), 1);
    assert_eq!(op.sync_counts(), (1, 0));

    let recovered = expect_ok(
        prepared.try_into_cpu_buffer(),
        "inline buffer recovers directly",
    );
    assert_eq!(recovered.as_slice_cpu()[0], 0x33);
    drop(recovered);

    op.reset_sync();
    let buf = buffer_with_byte(&dev, 512, DmaDirection::Bidirectional, 0x44);
    let prepared =
        PreparedDma::prepare_scatter(&dev, DmaDirection::FromDevice, vec![buf], nz(4)).unwrap();
    assert_eq!(prepared.direction(), DmaDirection::FromDevice);
    assert_eq!(prepared.single_dma_addr(), Some(DmaAddr::from(0x3000)));
    assert!(prepared.single_cpu_ptr().is_some());
    assert_eq!(op.sync_counts(), (1, 0));
    let completed = prepared.complete_without_device();
    assert_eq!(completed.direction(), DmaDirection::FromDevice);
    assert_eq!(op.sync_counts(), (1, 1));
    assert_eq!(
        expect_ok(
            completed.try_into_cpu_buffer(),
            "single completed buffer recovers directly",
        )
        .as_slice_cpu()[0],
        0x44
    );
    assert_eq!(op.alloc_dealloc_counts(), (2, 2));
}

#[test]
fn scatter_coalesces_adjacent_and_splits_by_max_segment_and_boundary() {
    let op = ScriptedDmaOp::new([0x1000, 0x1300, 0x1800, 0x2000, 0x2800]);
    let alloc_dev = device(
        Arc::clone(&op),
        DmaCoherency::NonCoherent,
        DmaConstraints::new(u64::MAX).with_align(1),
    );
    let dev = alloc_dev.with_constraints(
        DmaConstraints::new(u64::MAX)
            .with_align(512)
            .with_boundary(4096)
            .with_max_segment_size(1536),
    );

    // Adjacent logical buffers join before splitting:
    // [0x1000, 0x300] + [0x1300, 0x500] = [0x1000, 0x800] (2048 bytes)
    //   -> split by max_segment_size=1536 and align=512: [0x1000, 0x600], [0x1600, 0x200]
    let a = buffer_with_byte(&alloc_dev, 0x300, DmaDirection::ToDevice, 0x11);
    let b = buffer_with_byte(&alloc_dev, 0x500, DmaDirection::ToDevice, 0x22);
    let coalesced =
        PreparedDma::prepare_scatter(&dev, DmaDirection::ToDevice, vec![a, b], nz(4)).unwrap();
    assert_eq!(
        coalesced.segments(),
        &[
            DmaSegment::new(DmaAddr::from(0x1000), nz(0x600)),
            DmaSegment::new(DmaAddr::from(0x1600), nz(0x200)),
        ]
    );
    assert_eq!(coalesced.part_count(), 2);
    assert_eq!(coalesced.single_segment(), None);
    assert_eq!(coalesced.single_cpu_ptr(), None);
    let mut out = vec![0u8; 0x800];
    coalesced
        .complete_without_device()
        .copy_to_slice_cpu(&mut out);
    assert!(out[..0x300].iter().all(|&byte| byte == 0x11));
    assert!(out[0x300..].iter().all(|&byte| byte == 0x22));

    // One buffer crossing a 4096-byte boundary splits into four segments while
    // keeping part_count == 1 so try_into_cpu_buffer still recovers it.
    let crossing = buffer_with_byte(&alloc_dev, 0x1000, DmaDirection::ToDevice, 0x55);
    let split =
        PreparedDma::prepare_scatter(&dev, DmaDirection::ToDevice, vec![crossing], nz(4)).unwrap();
    assert_eq!(
        split.segments(),
        &[
            DmaSegment::new(DmaAddr::from(0x1800), nz(0x600)),
            DmaSegment::new(DmaAddr::from(0x1e00), nz(0x200)),
            DmaSegment::new(DmaAddr::from(0x2000), nz(0x600)),
            DmaSegment::new(DmaAddr::from(0x2600), nz(0x200)),
        ]
    );
    assert_eq!(split.part_count(), 1);
    assert_eq!(split.single_segment(), None);
    assert_eq!(split.single_dma_addr(), None);
    assert!(split.single_cpu_ptr().is_none());
    let recovered = expect_ok(
        split.try_into_cpu_buffer(),
        "single split backing recovers without flattening",
    );
    assert_eq!(recovered.len(), nz(0x1000));
    assert_eq!(recovered.as_slice_cpu()[0], 0x55);

    // Two adjacent buffers that coalesce into one segment keep single_segment()
    // while refusing single_cpu_ptr() and try_into_cpu_buffer().
    let wide = alloc_dev.with_constraints(
        DmaConstraints::new(u64::MAX)
            .with_align(512)
            .with_boundary(8192)
            .with_max_segment_size(8192),
    );
    let c = buffer_with_byte(&wide, 0x800, DmaDirection::ToDevice, 0x66);
    let d = buffer_with_byte(&wide, 0x800, DmaDirection::ToDevice, 0x77);
    let merged =
        PreparedDma::prepare_scatter(&wide, DmaDirection::ToDevice, vec![c, d], nz(4)).unwrap();
    assert_eq!(
        merged.single_segment(),
        Some(DmaSegment::new(DmaAddr::from(0x2000), nz(0x1000)))
    );
    assert_eq!(merged.single_cpu_ptr(), None);
    let merged = expect_err(
        merged.try_into_cpu_buffer(),
        "multi-part backing cannot collapse into one CpuDmaBuffer",
    );
    let parts = merged;
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].as_slice_cpu()[0], 0x66);
    assert_eq!(parts[1].as_slice_cpu()[0], 0x77);
}

#[test]
fn scatter_preserves_descending_logical_order_and_rejects_invalid_inputs_losslessly() {
    let op = ScriptedDmaOp::new([0x9000, 0x2000, 0x5000, 0x1000, 0x3000]);
    let dev = device(
        Arc::clone(&op),
        DmaCoherency::NonCoherent,
        DmaConstraints::new(u64::MAX).with_align(4096),
    );

    let hi = buffer_with_byte(&dev, 4096, DmaDirection::FromDevice, 0xa1);
    let lo = buffer_with_byte(&dev, 4096, DmaDirection::FromDevice, 0xb2);
    let mid = buffer_with_byte(&dev, 4096, DmaDirection::FromDevice, 0xc3);
    let prepared =
        PreparedDma::prepare_scatter(&dev, DmaDirection::FromDevice, vec![hi, lo, mid], nz(3))
            .unwrap();
    assert_eq!(
        prepared.segments(),
        &[
            DmaSegment::new(DmaAddr::from(0x9000), nz(4096)),
            DmaSegment::new(DmaAddr::from(0x2000), nz(4096)),
            DmaSegment::new(DmaAddr::from(0x5000), nz(4096)),
        ]
    );
    assert_eq!(op.sync_counts(), (3, 0));

    // Rollback before device publication restores ownership with zero extra syncs.
    let in_flight = unsafe { prepared.into_in_flight() };
    assert_eq!(in_flight.part_count(), 3);
    let rolled_back = unsafe { in_flight.rollback_unpublished() };
    assert_eq!(op.sync_counts(), (3, 0));
    assert_eq!(rolled_back.segments().len(), 3);

    let in_flight = unsafe { rolled_back.into_in_flight() };
    let completed = unsafe { in_flight.complete_after_quiesce() };
    assert_eq!(op.sync_counts(), (3, 3));
    let mut prefix = vec![0u8; 4096 + 16];
    completed.copy_to_slice_cpu(&mut prefix);
    assert!(prefix[..4096].iter().all(|&byte| byte == 0xa1));
    assert!(prefix[4096..].iter().all(|&byte| byte == 0xb2));
    let parts = completed.into_cpu_buffers();
    assert_eq!(parts[0].as_slice_cpu()[0], 0xa1);
    assert_eq!(parts[1].as_slice_cpu()[0], 0xb2);
    assert_eq!(parts[2].as_slice_cpu()[0], 0xc3);

    // Same backend and identical DeviceInfo, distinct scope -> WrongOwner.
    op.reset_sync();
    let other_dev = device(
        Arc::clone(&op),
        DmaCoherency::NonCoherent,
        dev.info().constraints(),
    );
    let mine = buffer_with_byte(&dev, 4096, DmaDirection::ToDevice, 0x10);
    let foreign = buffer_with_byte(&other_dev, 4096, DmaDirection::ToDevice, 0x20);
    let err = expect_err(
        PreparedDma::prepare_scatter(&dev, DmaDirection::ToDevice, vec![mine, foreign], nz(4)),
        "foreign scope in second part must fail",
    );
    assert!(matches!(err.error(), DmaAccessError::WrongOwner));
    assert_eq!(op.sync_counts(), (0, 0));
    let returned = err.into_buffers();
    assert_eq!(returned.len(), 2);
    assert_eq!(returned[0].as_slice_cpu()[0], 0x10);
    assert_eq!(returned[1].as_slice_cpu()[0], 0x20);

    // Narrowed direction (ToDevice -> Bidirectional) returns buffer unsynchronized.
    let err = expect_err(
        PreparedDma::prepare_scatter(&dev, DmaDirection::Bidirectional, returned, nz(4)),
        "ToDevice buffer must not satisfy Bidirectional transfer",
    );
    assert!(matches!(
        err.error(),
        DmaAccessError::Direction {
            allowed: DmaDirection::ToDevice,
            requested: DmaDirection::Bidirectional,
        }
    ));
    assert_eq!(op.sync_counts(), (0, 0));
    let returned = err.into_buffers();
    assert_eq!(returned[0].as_slice_cpu()[0], 0x10);
    assert_eq!(returned[1].as_slice_cpu()[0], 0x20);
}

#[test]
fn scatter_rejects_mask_max_segments_direction_and_leaks_on_quarantine() {
    let op = ScriptedDmaOp::new([0x1000, 0x2000, 0x1_0000, 0x3000, 0x5000, 0x7000]);
    let wide_mask = device(
        Arc::clone(&op),
        DmaCoherency::NonCoherent,
        DmaConstraints::new(u64::MAX).with_align(4096),
    );
    let dev = wide_mask.with_constraints(DmaConstraints::new(0xffff).with_align(4096));

    let empty = expect_err(
        PreparedDma::prepare_scatter(&dev, DmaDirection::ToDevice, vec![], nz(2)),
        "empty scatter must fail",
    );
    assert!(matches!(empty.error(), DmaAccessError::InvalidArgument(_)));

    // Direction mismatch on second buffer.
    let good = buffer_with_byte(&dev, 4096, DmaDirection::ToDevice, 0x01);
    let bad_dir = buffer_with_byte(&dev, 4096, DmaDirection::FromDevice, 0x02);
    let err = expect_err(
        PreparedDma::prepare_scatter(&dev, DmaDirection::ToDevice, vec![good, bad_dir], nz(4)),
        "direction mismatch must fail",
    );
    assert!(matches!(
        err.error(),
        DmaAccessError::Direction {
            allowed: DmaDirection::FromDevice,
            requested: DmaDirection::ToDevice,
        }
    ));
    assert_eq!(op.sync_counts(), (0, 0));
    let mut returned = err.into_buffers();
    assert_eq!(returned[0].as_slice_cpu()[0], 0x01);
    assert_eq!(returned[1].as_slice_cpu()[0], 0x02);

    // Address mask exceeded: allocate from a wider same-scope view first.
    let high = buffer_with_byte(&wide_mask, 4096, DmaDirection::ToDevice, 0x03);
    let err = expect_err(
        PreparedDma::prepare_scatter(&dev, DmaDirection::ToDevice, vec![high], nz(4)),
        "address beyond mask must fail",
    );
    assert!(matches!(
        err.error(),
        DmaAccessError::Dma(DmaError::AddressOutOfRange { .. })
    ));
    assert_eq!(op.sync_counts(), (0, 0));
    assert_eq!(err.into_buffers()[0].as_slice_cpu()[0], 0x03);

    // Boundary zero constructed directly is rejected.
    let zero_boundary = dev.with_constraints(DmaConstraints {
        max_dma_addr: 0xffff,
        align: 4096,
        boundary: Some(0),
        max_segment_size: None,
        max_segments: None,
    });
    let err = expect_err(
        PreparedDma::prepare_scatter(
            &zero_boundary,
            DmaDirection::ToDevice,
            vec![returned.remove(0)],
            nz(2),
        ),
        "zero boundary must fail",
    );
    assert!(matches!(err.error(), DmaAccessError::InvalidArgument(_)));
    let first = err.into_buffers().remove(0);

    // max_segments exceeded on non-adjacent buffers, then quarantine leaks all parts.
    let second = buffer_with_byte(&dev, 4096, DmaDirection::ToDevice, 0x04);
    let err = expect_err(
        PreparedDma::prepare_scatter(&dev, DmaDirection::ToDevice, vec![first, second], nz(1)),
        "max_segments=1 must reject two non-adjacent buffers",
    );
    assert!(matches!(
        err.error(),
        DmaAccessError::TooManySegments { actual: 2, max: 1 }
    ));
    let parts = err.into_buffers();
    assert_eq!(op.sync_counts(), (0, 0));

    let prepared =
        PreparedDma::prepare_scatter(&dev, DmaDirection::ToDevice, parts, nz(2)).unwrap();
    let (_, dealloc_before) = op.alloc_dealloc_counts();
    {
        let quarantined = unsafe { prepared.into_in_flight() }.quarantine();
        assert_eq!(quarantined.len(), nz(8192));
        assert_eq!(quarantined.part_count(), 2);
        assert_eq!(quarantined.segment_count(), 2);
    }
    assert_eq!(op.alloc_dealloc_counts().1, dealloc_before);
}
