extern crate alloc;

#[path = "support/host_sync.rs"]
mod host_sync;

use alloc::{
    alloc::{alloc_zeroed, dealloc},
    boxed::Box,
    sync::Arc,
    vec,
};
use core::{
    alloc::Layout,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

use dma_api::{
    CacheOps, DeviceDma, DmaAddr, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache,
    DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle,
    DmaOp, DmaStreaming,
};

#[derive(Default)]
struct TrackingDmaOp {
    next_dma_addr: AtomicUsize,
    forced_dma_addr: AtomicUsize,
    alloc_contiguous: AtomicUsize,
    dealloc_contiguous: AtomicUsize,
    alloc_coherent: AtomicUsize,
    dealloc_coherent: AtomicUsize,
    map_streaming: AtomicUsize,
    unmap_streaming: AtomicUsize,
    sync_alloc_for_device: AtomicUsize,
    sync_alloc_for_cpu: AtomicUsize,
    sync_map_for_device: AtomicUsize,
    sync_map_for_cpu: AtomicUsize,
}

impl TrackingDmaOp {
    fn new() -> Self {
        Self {
            next_dma_addr: AtomicUsize::new(0x1000),
            ..Self::default()
        }
    }

    fn force_next_dma_addr(&self, dma_addr: usize) {
        self.forced_dma_addr.store(dma_addr, Ordering::SeqCst);
    }

    fn clear_sync_counts(&self) {
        self.sync_alloc_for_device.store(0, Ordering::SeqCst);
        self.sync_alloc_for_cpu.store(0, Ordering::SeqCst);
        self.sync_map_for_device.store(0, Ordering::SeqCst);
        self.sync_map_for_cpu.store(0, Ordering::SeqCst);
    }

    fn alloc_dma_addr(&self, layout: Layout, constraints: DmaConstraints) -> usize {
        let forced = self.forced_dma_addr.swap(0, Ordering::SeqCst);
        if forced != 0 {
            return forced;
        }

        let align = constraints.align.max(layout.align()).max(1);
        let current = self
            .next_dma_addr
            .load(Ordering::SeqCst)
            .next_multiple_of(align);
        let next = current
            .saturating_add(layout.size().max(1))
            .max(current + 1);
        self.next_dma_addr.store(next, Ordering::SeqCst);
        current
    }

    unsafe fn alloc_handle(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let ptr = unsafe { alloc_zeroed(layout) };
        let cpu_addr = NonNull::new(ptr).ok_or(DmaError::NoMemory)?;
        let dma_addr = self.alloc_dma_addr(layout, constraints);
        Ok(unsafe { DmaAllocHandle::new(cpu_addr, cpu_addr, (dma_addr as u64).into(), layout) })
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
unsafe impl DmaAllocation for TrackingDmaOp {
    fn page_size(&self) -> usize {
        0x1000
    }

    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        self.alloc_contiguous.fetch_add(1, Ordering::SeqCst);
        unsafe { self.alloc_handle(constraints, layout) }
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        self.dealloc_contiguous.fetch_add(1, Ordering::SeqCst);
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        self.alloc_coherent.fetch_add(1, Ordering::SeqCst);
        unsafe { self.alloc_handle(constraints, layout) }
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        self.dealloc_coherent.fetch_add(1, Ordering::SeqCst);
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }
}

// SAFETY: Host test bounce allocations are disjoint from the caller buffer and
// remain live until unmap_streaming consumes the handle.
unsafe impl DmaStreaming for TrackingDmaOp {
    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        self.map_streaming.fetch_add(1, Ordering::SeqCst);
        let layout = Layout::from_size_align(size.get(), constraints.align.max(1))?;
        let dma_addr = self.alloc_dma_addr(layout, constraints);
        let bounce_ptr = if dma_addr != addr.as_ptr() as usize {
            let ptr = unsafe { alloc_zeroed(layout) };
            Some(NonNull::new(ptr).ok_or(DmaError::NoMemory)?)
        } else {
            None
        };
        let _ = direction;
        Ok(unsafe { DmaMapHandle::new(addr, (dma_addr as u64).into(), layout, bounce_ptr) })
    }

    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        self.unmap_streaming.fetch_add(1, Ordering::SeqCst);
        if let Some(ptr) = handle.bounce_ptr() {
            unsafe { dealloc(ptr.as_ptr(), handle.layout()) };
        }
        Ok(())
    }
}

impl DmaBinding for TrackingDmaOp {}

impl DmaCache for TrackingDmaOp {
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
        self.sync_alloc_for_device.fetch_add(1, Ordering::SeqCst);
    }

    unsafe fn sync_alloc_for_cpu(
        &self,
        _handle: &DmaAllocHandle,
        _offset: usize,
        _size: usize,
        _direction: DmaDirection,
    ) {
        self.sync_alloc_for_cpu.fetch_add(1, Ordering::SeqCst);
    }

    unsafe fn sync_map_for_device(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        _direction: DmaDirection,
        _coherency: DmaCoherency,
    ) {
        self.sync_map_for_device.fetch_add(1, Ordering::SeqCst);
        if let Some(bounce) = handle.bounce_ptr() {
            unsafe {
                bounce
                    .add(offset)
                    .as_ptr()
                    .copy_from_nonoverlapping(handle.as_ptr().add(offset).as_ptr(), size);
            }
        }
    }

    unsafe fn sync_map_for_cpu(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        _direction: DmaDirection,
        _coherency: DmaCoherency,
    ) {
        self.sync_map_for_cpu.fetch_add(1, Ordering::SeqCst);
        if let Some(bounce) = handle.bounce_ptr() {
            unsafe {
                handle
                    .as_ptr()
                    .add(offset)
                    .as_ptr()
                    .copy_from_nonoverlapping(bounce.add(offset).as_ptr(), size);
            }
        }
    }
}

struct DefaultSyncDmaOp {
    inner: TrackingDmaOp,
    cache_ops: AtomicUsize,
}

impl DefaultSyncDmaOp {
    fn new() -> Self {
        Self {
            inner: TrackingDmaOp::new(),
            cache_ops: AtomicUsize::new(0),
        }
    }

    fn cache_ops(&self) -> usize {
        self.cache_ops.load(Ordering::SeqCst)
    }
}

// SAFETY: Delegates allocation ownership and lifetime guarantees to TrackingDmaOp.
unsafe impl DmaAllocation for DefaultSyncDmaOp {
    fn page_size(&self) -> usize {
        self.inner.page_size()
    }

    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unsafe { self.inner.alloc_contiguous(constraints, layout) }
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { self.inner.dealloc_contiguous(handle) }
    }

    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unsafe { self.inner.alloc_coherent(constraints, layout) }
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { self.inner.dealloc_coherent(handle) }
    }
}

// SAFETY: Delegates streaming mapping ownership and bounce lifetime to TrackingDmaOp.
unsafe impl DmaStreaming for DefaultSyncDmaOp {
    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        unsafe { self.inner.map_streaming(constraints, addr, size, direction) }
    }

    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        unsafe { self.inner.unmap_streaming(handle) }
    }
}

impl DmaBinding for DefaultSyncDmaOp {}

impl CacheOps for DefaultSyncDmaOp {
    unsafe fn flush(&self, _addr: NonNull<u8>, _size: usize) {
        self.cache_ops.fetch_add(1, Ordering::SeqCst);
    }

    unsafe fn invalidate(&self, _addr: NonNull<u8>, _size: usize) {
        self.cache_ops.fetch_add(1, Ordering::SeqCst);
    }

    unsafe fn flush_invalidate(&self, _addr: NonNull<u8>, _size: usize) {
        self.cache_ops.fetch_add(1, Ordering::SeqCst);
    }
}

impl DmaCache for DefaultSyncDmaOp {
    fn cache_ops(&self) -> Option<&dyn CacheOps> {
        Some(self)
    }
}

fn tracking_device() -> (DeviceDma, &'static TrackingDmaOp) {
    let op = Box::leak(Box::new(TrackingDmaOp::new()));
    (device(u64::MAX, DmaCoherency::NonCoherent, op), op)
}

fn device(dma_mask: u64, coherency: DmaCoherency, op: &'static dyn DmaOp) -> DeviceDma {
    DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            coherency,
            DmaConstraints::new(dma_mask),
        ),
        op,
    )
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct Descriptor {
    addr: u64,
    len: u32,
    flags: u32,
}

const _: () = {
    use core::mem::{align_of, offset_of, size_of};
    assert!(size_of::<Descriptor>() == 16);
    assert!(align_of::<Descriptor>() == align_of::<u64>());
    assert!(offset_of!(Descriptor, addr) == 0);
    assert!(offset_of!(Descriptor, len) == 8);
    assert!(offset_of!(Descriptor, flags) == 12);
};

#[test]
fn dma_api_coherent_bounce_copies_without_cache_maintenance() {
    let op = Box::leak(Box::new(DefaultSyncDmaOp::new()));
    op.inner.force_next_dma_addr(0x80);
    let dev = device(0xff, DmaCoherency::Coherent, op);
    let mut backing = [0x11_u8; 16];
    let backing_len = backing.len();
    let map = dev
        .map_streaming_slice(&mut backing, 16, DmaDirection::Bidirectional)
        .unwrap();
    let bounce = map
        .bounce_ptr()
        .expect("low DMA mask must use a bounce buffer");

    map.prepare_for_device(0..map.bytes_len());
    let device_view = unsafe { core::slice::from_raw_parts_mut(bounce.as_ptr(), backing_len) };
    assert_eq!(device_view, &[0x11; 16]);
    device_view.fill(0x5a);
    map.complete_for_cpu(0..map.bytes_len());
    drop(map);

    assert_eq!(backing, [0x5a; 16]);
    assert_eq!(op.cache_ops(), 0);
}

#[test]
fn dma_api_coherent_and_contiguous_arrays_cover_cpu_and_sync_accessors() {
    let (dev, op) = tracking_device();

    let mut coherent = dev
        .coherent_array_zero_with_align::<Descriptor>(4, 64)
        .unwrap();
    assert_eq!(coherent.len(), 4);
    assert!(!coherent.is_empty());
    coherent.set_cpu(
        1,
        Descriptor {
            addr: 0x1000,
            len: 16,
            flags: 1,
        },
    );
    coherent.copy_from_slice_cpu(&[Descriptor {
        addr: 0x2000,
        len: 32,
        flags: 2,
    }]);
    coherent.write_with_cpu(2, |items| items[1].flags = 9);
    assert_eq!(coherent.read_cpu(0).unwrap().addr, 0x2000);
    assert_eq!(coherent.read_with_cpu(2, |items| items[1].flags), 9);
    assert_eq!(coherent.iter_cpu().count(), 4);

    let mut contiguous = dev
        .contiguous_array_zero_with_align::<u8>(8, 64, DmaDirection::ToDevice)
        .unwrap();
    contiguous.copy_to_device_from_slice(&[1, 2, 3, 4]);
    assert_eq!(contiguous.read_cpu(2), Some(3));
    assert_eq!(contiguous.direction(), DmaDirection::ToDevice);
    assert_eq!(contiguous.domain_id(), dev.info().domain());
    assert_eq!(op.sync_alloc_for_device.load(Ordering::SeqCst), 1);

    let mut out = [0u8; 4];
    contiguous.copy_from_device_to_slice(&mut out);
    assert_eq!(out, [1, 2, 3, 4]);
    contiguous.prepare_for_device(0..contiguous.bytes_len());
    contiguous.complete_for_cpu(0..contiguous.bytes_len());
    assert!(op.sync_alloc_for_device.load(Ordering::SeqCst) >= 2);
    assert!(op.sync_alloc_for_cpu.load(Ordering::SeqCst) >= 2);
}

#[test]
fn dma_api_boxes_and_pool_cover_drop_reuse_and_sync_paths() {
    let (dev, op) = tracking_device();

    {
        let mut coherent = dev.coherent_box_zero_with_align::<Descriptor>(64).unwrap();
        coherent.write_cpu(Descriptor {
            addr: 1,
            len: 2,
            flags: 3,
        });
        coherent.modify_cpu(|descriptor| descriptor.flags += 1);
        assert_eq!(coherent.read_cpu().flags, 4);
        let bytes = unsafe { coherent.as_bytes_mut_cpu() };
        assert_eq!(bytes.len(), core::mem::size_of::<Descriptor>());
    }
    assert_eq!(op.dealloc_coherent.load(Ordering::SeqCst), 1);

    {
        let mut contiguous = dev
            .contiguous_box_zero_with_align::<Descriptor>(64, DmaDirection::FromDevice)
            .unwrap();
        contiguous.write_for_device(Descriptor {
            addr: 5,
            len: 6,
            flags: 7,
        });
        contiguous.modify_for_device(|descriptor| descriptor.len += 1);
        assert_eq!(contiguous.read_from_device().len, 7);
        let bytes = unsafe { contiguous.as_bytes_mut_cpu() };
        assert_eq!(bytes.len(), core::mem::size_of::<Descriptor>());
    }
    assert_eq!(op.dealloc_contiguous.load(Ordering::SeqCst), 1);

    let pool = dma_api::ContiguousBufferPool::new_fixed(
        dev.clone(),
        Layout::from_size_align(32, 32).unwrap(),
        DmaDirection::ToDevice,
        1,
    )
    .unwrap();
    {
        let mut buffer = pool.alloc().unwrap();
        unsafe { buffer.as_mut_slice_cpu()[0] = 0x5a };
    }
    op.clear_sync_counts();
    let buffer = pool.alloc().unwrap();
    assert_eq!(buffer.as_slice_cpu()[0], 0x5a);
    assert_eq!(op.sync_alloc_for_device.load(Ordering::SeqCst), 0);
}

#[test]
fn dma_api_streaming_maps_cover_direct_bounce_and_vector_accessors() {
    let (dev, op) = tracking_device();
    let mut direct = [0u8; 8];
    op.force_next_dma_addr(direct.as_mut_ptr() as usize);
    let mut map = dev
        .map_streaming_slice_for_device(&mut direct, 8, DmaDirection::Bidirectional)
        .unwrap();
    assert!(map.bounce_ptr().is_none());
    assert_eq!(map.len(), 8);
    map.set_cpu(0, 9);
    map.write_for_device(4, |data| data.copy_from_slice(&[1, 2, 3, 4]));
    assert_eq!(map.read_from_device(4, |data| data[3]), 4);
    assert_eq!(map.to_vec_cpu(), vec![1, 2, 3, 4, 0, 0, 0, 0]);
    drop(map);
    assert_eq!(op.unmap_streaming.load(Ordering::SeqCst), 1);

    let mut bounced = [1u8; 8];
    let bounced_len = bounced.len();
    op.force_next_dma_addr(0x80);
    let map = dev
        .map_streaming_slice(&mut bounced, 8, DmaDirection::FromDevice)
        .unwrap();
    let bounce = map.bounce_ptr().unwrap();
    unsafe { bounce.as_ptr().write_bytes(0x7e, bounced_len) };
    assert_eq!(map.read_from_device(4, |data| data[0]), 0x7e);
    drop(map);
    assert_eq!(bounced[0], 0x7e);
}

#[test]
fn dma_api_rejects_mask_alignment_segment_boundary_and_zero_sized_errors() {
    let (dev, op) = tracking_device();

    op.force_next_dma_addr(0x1_0000_0000);
    let mask_result = dev
        .with_constraints(DmaConstraints::new(u32::MAX as u64))
        .coherent_array_zero_with_align::<u8>(4096, 4096);
    assert!(
        matches!(mask_result, Err(DmaError::AddressOutOfRange { .. })),
        "mask constraint should reject the forced DMA address"
    );

    op.force_next_dma_addr(0x1080);
    let align_result = dev
        .with_constraints(DmaConstraints::new(u64::MAX).with_align(0x1000))
        .coherent_array_zero_with_align::<u8>(16, 0x1000);
    assert!(
        matches!(align_result, Err(DmaError::AlignMismatch { .. })),
        "align constraint should reject the forced DMA address"
    );

    let segment_result = dev
        .with_constraints(DmaConstraints::new(u64::MAX).with_max_segment_size(8))
        .coherent_array_zero_with_align::<u8>(16, 16);
    assert!(
        matches!(segment_result, Err(DmaError::SegmentTooLarge { .. })),
        "max segment size should reject the oversized allocation"
    );

    op.force_next_dma_addr(0x1ff0);
    let boundary_result = dev
        .with_constraints(DmaConstraints::new(u64::MAX).with_boundary(0x1000))
        .coherent_array_zero_with_align::<u8>(32, 16);
    assert!(
        matches!(boundary_result, Err(DmaError::BoundaryCross { .. })),
        "boundary constraint should reject the crossing allocation"
    );

    let mut empty: [u8; 0] = [];
    let zero_result = dev.map_streaming_slice(&mut empty, 1, DmaDirection::ToDevice);
    assert!(
        matches!(zero_result, Err(DmaError::ZeroSizedBuffer)),
        "streaming map should reject zero-sized buffers"
    );
}

/// Backend-owned bounce bytes behind one streaming mapping. Its drop releases
/// those bytes, so a premature or duplicated release is observable.
struct Bounce {
    released: Arc<AtomicUsize>,
    bytes: Box<[u8; 8]>,
}

impl Drop for Bounce {
    fn drop(&mut self) {
        self.released.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn streaming_handle_keeps_a_foreign_owner_and_returns_it_once() {
    let released = Arc::new(AtomicUsize::new(0));
    // The mapping holds a real caller-owned source buffer and real
    // backend-owned bounce bytes: the record owns exactly the live allocation
    // its published bounce pointer names.
    let mut source = [0_u8; 8];
    let src = NonNull::from_mut(&mut source[0]);
    let mut bounce = Box::new(Bounce {
        released: Arc::clone(&released),
        bytes: Box::new([0_u8; 8]),
    });
    let bounce_ptr = NonNull::from_mut(&mut bounce.bytes[0]);
    let layout = Layout::from_size_align(source.len(), 1).unwrap();
    let handle = unsafe {
        DmaMapHandle::new_with_owner(src, DmaAddr::from(0x3000), layout, Some(bounce_ptr), bounce)
    };

    // A foreign type keeps the mapping and its metadata claimable.
    let handle = unsafe { handle.into_backend_owner::<u64>() }.unwrap_err();
    assert_eq!(handle.as_ptr(), src);
    assert_eq!(handle.dma_addr(), DmaAddr::from(0x3000));
    assert_eq!(handle.bounce_ptr(), Some(bounce_ptr));
    assert_eq!(handle.size(), layout.size());
    assert_eq!(released.load(Ordering::SeqCst), 0);

    let owner = unsafe { handle.into_backend_owner::<Bounce>() }.unwrap();
    assert_eq!(released.load(Ordering::SeqCst), 0);
    drop(owner);
    assert_eq!(released.load(Ordering::SeqCst), 1);
}
