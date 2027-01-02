use std::{
    alloc::{alloc_zeroed, dealloc},
    collections::HashMap,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use dma_api::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DmaOperation {
    AllocContiguous {
        size: usize,
        align: usize,
        mask: u64,
    },
    DeallocContiguous {
        size: usize,
    },
    AllocCoherent {
        size: usize,
        align: usize,
        mask: u64,
    },
    DeallocCoherent {
        size: usize,
    },
    MapStreaming {
        virt_addr: usize,
        size: usize,
        align: usize,
        direction: DmaDirection,
        mask: u64,
    },
    UnmapStreaming {
        size: usize,
    },
    MapShared {
        size: usize,
        direction: DmaDirection,
        constraints: DmaConstraints,
    },
    SyncAllocForDevice {
        addr: usize,
        size: usize,
        direction: DmaDirection,
    },
    SyncAllocForCpu {
        addr: usize,
        size: usize,
        direction: DmaDirection,
    },
    SyncMapForDevice {
        addr: usize,
        size: usize,
        direction: DmaDirection,
    },
    SyncMapForCpu {
        addr: usize,
        size: usize,
        direction: DmaDirection,
    },
}

#[derive(Clone)]
pub struct TrackingDmaOp {
    domain: DmaDomainId,
    windows: Option<DirectWindows>,
    shared_view: Option<(Option<u64>, DmaSegment)>,
    operations: Arc<Mutex<Vec<DmaOperation>>>,
    next_dma_addr: Arc<Mutex<u64>>,
    forced_dma_addr: Arc<Mutex<Option<u64>>>,
    map_allocations: Arc<Mutex<HashMap<usize, core::alloc::Layout>>>,
    fail_coherent_release: Arc<AtomicBool>,
    fail_shared_release: Arc<AtomicBool>,
    quarantine_on_map_shared: Arc<AtomicBool>,
    cached_shared_binding: Arc<Mutex<Option<SharedBinding>>>,
    quarantined_shared: Arc<Mutex<Vec<SharedPages>>>,
}

impl Default for TrackingDmaOp {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackingDmaOp {
    pub fn new() -> Self {
        Self {
            domain: DmaDomainId::Direct,
            windows: None,
            shared_view: None,
            operations: Arc::new(Mutex::new(Vec::new())),
            next_dma_addr: Arc::new(Mutex::new(0x1000)),
            forced_dma_addr: Arc::new(Mutex::new(None)),
            map_allocations: Arc::new(Mutex::new(HashMap::new())),
            fail_coherent_release: Arc::new(AtomicBool::new(false)),
            fail_shared_release: Arc::new(AtomicBool::new(false)),
            quarantine_on_map_shared: Arc::new(AtomicBool::new(false)),
            cached_shared_binding: Arc::new(Mutex::new(None)),
            quarantined_shared: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn with_next_dma_addr(self, dma_addr: u64) -> Self {
        *self.next_dma_addr.lock().unwrap() = dma_addr;
        self
    }

    pub fn with_domain(mut self, domain: DmaDomainId) -> Self {
        self.domain = domain;
        self
    }

    pub fn with_direct_windows(mut self, windows: DirectWindows) -> Self {
        self.windows = Some(windows);
        self
    }

    pub fn with_shared_translation(mut self, phys_limit: Option<u64>, segment: DmaSegment) -> Self {
        self.shared_view = Some((phys_limit, segment));
        self
    }

    pub fn force_next_dma_addr(&self, dma_addr: u64) {
        *self.forced_dma_addr.lock().unwrap() = Some(dma_addr);
    }

    pub fn fail_coherent_release(&self) {
        self.fail_coherent_release.store(true, Ordering::SeqCst);
    }

    pub fn fail_shared_release(&self) {
        self.fail_shared_release.store(true, Ordering::SeqCst);
    }

    pub fn quarantine_on_map_shared(&self) {
        self.quarantine_on_map_shared.store(true, Ordering::SeqCst);
    }

    pub fn replay_shared_binding(&self, binding: SharedBinding) {
        *self.cached_shared_binding.lock().unwrap() = Some(binding);
    }

    pub fn quarantined_shared_count(&self) -> usize {
        self.quarantined_shared.lock().unwrap().len()
    }

    pub fn operations(&self) -> Vec<DmaOperation> {
        self.operations.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        self.operations.lock().unwrap().clear();
    }

    pub fn count_sync_alloc_for_device(&self) -> usize {
        self.operations
            .lock()
            .unwrap()
            .iter()
            .filter(|op| matches!(op, DmaOperation::SyncAllocForDevice { .. }))
            .count()
    }

    pub fn count_sync_alloc_for_cpu(&self) -> usize {
        self.operations
            .lock()
            .unwrap()
            .iter()
            .filter(|op| matches!(op, DmaOperation::SyncAllocForCpu { .. }))
            .count()
    }

    pub fn count_sync_map_for_device(&self) -> usize {
        self.operations
            .lock()
            .unwrap()
            .iter()
            .filter(|op| matches!(op, DmaOperation::SyncMapForDevice { .. }))
            .count()
    }

    pub fn count_sync_map_for_cpu(&self) -> usize {
        self.operations
            .lock()
            .unwrap()
            .iter()
            .filter(|op| matches!(op, DmaOperation::SyncMapForCpu { .. }))
            .count()
    }

    fn alloc_dma_addr(&self, layout: core::alloc::Layout, constraints: DmaConstraints) -> u64 {
        if let Some(addr) = self.forced_dma_addr.lock().unwrap().take() {
            return addr;
        }

        let mut next = self.next_dma_addr.lock().unwrap();
        let align = constraints.align.max(layout.align()).max(1) as u64;
        *next = next.next_multiple_of(align);
        let addr = *next;
        *next = next
            .saturating_add(layout.size().max(1) as u64)
            .max(addr + 1);
        addr
    }

    unsafe fn alloc_handle(
        &self,
        constraints: DmaConstraints,
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let ptr = unsafe { alloc_zeroed(layout) };
        let cpu_addr = NonNull::new(ptr).ok_or(DmaError::NoMemory)?;
        let dma_addr = self.alloc_dma_addr(layout, constraints);
        Ok(unsafe { DmaAllocHandle::new(cpu_addr, cpu_addr, dma_addr.into(), layout) })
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
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::AllocContiguous {
                size: layout.size(),
                align: layout.align(),
                mask: constraints.max_dma_addr,
            });
        unsafe { self.alloc_handle(constraints, layout) }
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::DeallocContiguous {
                size: handle.size(),
            });
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::AllocCoherent {
                size: layout.size(),
                align: layout.align(),
                mask: constraints.max_dma_addr,
            });
        unsafe { self.alloc_handle(constraints, layout) }
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::DeallocCoherent {
                size: handle.size(),
            });
        if self.fail_coherent_release.load(Ordering::SeqCst) {
            return Err(DmaError::CoherentReleaseFailed);
        }
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }
}

// SAFETY: Host test bounce buffers are disjoint from the caller range and stay
// live until unmap_streaming releases them.
unsafe impl DmaStreaming for TrackingDmaOp {
    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        let align = constraints.align.max(1);
        let layout = core::alloc::Layout::from_size_align(size.get(), align)?;
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::MapStreaming {
                virt_addr: addr.as_ptr() as usize,
                size: size.get(),
                align,
                direction,
                mask: constraints.max_dma_addr,
            });

        let dma_addr = self.alloc_dma_addr(layout, constraints);
        let bounce_ptr = if dma_addr != addr.as_ptr() as u64 {
            let ptr = unsafe { alloc_zeroed(layout) };
            let ptr = NonNull::new(ptr).ok_or(DmaError::NoMemory)?;
            self.map_allocations
                .lock()
                .unwrap()
                .insert(ptr.as_ptr() as usize, layout);
            Some(ptr)
        } else {
            None
        };

        Ok(unsafe { DmaMapHandle::new(addr, dma_addr.into(), layout, bounce_ptr) })
    }

    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::UnmapStreaming {
                size: handle.size(),
            });
        if let Some(ptr) = handle.bounce_ptr()
            && let Some(layout) = self
                .map_allocations
                .lock()
                .unwrap()
                .remove(&(ptr.as_ptr() as usize))
        {
            unsafe { dealloc(ptr.as_ptr(), layout) };
        }
        Ok(())
    }
}

impl DmaBinding for TrackingDmaOp {
    fn domain_id(&self) -> DmaDomainId {
        self.domain
    }

    fn direct_placement(
        &self,
        _size: NonZeroUsize,
        constraints: DmaConstraints,
    ) -> Result<(&DirectWindows, DmaConstraints), DmaError> {
        Ok((
            self.windows.as_ref().ok_or(DmaError::MappingFailed)?,
            constraints,
        ))
    }

    fn map_shared(
        self: Arc<Self>,
        pages: SharedPages,
        direction: DmaDirection,
        constraints: DmaConstraints,
    ) -> Result<SharedBinding, DmaAccessError> {
        let (_, segment) = self
            .shared_view
            .ok_or(DmaAccessError::Unsupported("shared translation"))?;
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::MapShared {
                size: pages.len(),
                direction,
                constraints,
            });
        if let Some(replayed) = self.cached_shared_binding.lock().unwrap().take() {
            return Ok(replayed);
        }
        if self.quarantine_on_map_shared.load(Ordering::SeqCst) {
            pages.quarantine();
        }
        // SAFETY: The model's device range represents the retained storage.
        // No hardware observes the translation, so no invalidation is needed.
        let proof = pages.binding_proof()?;
        let release = SharedReleaseLease {
            tracker: self,
            pages: core::mem::ManuallyDrop::new(pages),
        };
        Ok(unsafe { SharedBinding::new(Box::new([segment]), Box::new(release), proof) })
    }

    fn shared_phys_limit(&self) -> Option<u64> {
        self.shared_view.and_then(|(limit, _)| limit)
    }
}

impl DmaCache for TrackingDmaOp {
    fn cache_ops(&self) -> Option<&dyn CacheOps> {
        Some(&HOST_TEST_CACHE_OPS)
    }

    unsafe fn sync_alloc_for_device(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::SyncAllocForDevice {
                addr: unsafe { handle.as_ptr().add(offset).as_ptr() as usize },
                size,
                direction,
            });
    }

    unsafe fn sync_alloc_for_cpu(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::SyncAllocForCpu {
                addr: unsafe { handle.as_ptr().add(offset).as_ptr() as usize },
                size,
                direction,
            });
    }

    unsafe fn sync_map_for_device(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
        _coherency: DmaCoherency,
    ) {
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::SyncMapForDevice {
                addr: unsafe { handle.as_ptr().add(offset).as_ptr() as usize },
                size,
                direction,
            });
        if let Some(map_virt) = handle.bounce_ptr() {
            unsafe {
                map_virt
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
        direction: DmaDirection,
        _coherency: DmaCoherency,
    ) {
        self.operations
            .lock()
            .unwrap()
            .push(DmaOperation::SyncMapForCpu {
                addr: unsafe { handle.as_ptr().add(offset).as_ptr() as usize },
                size,
                direction,
            });
        if let Some(map_virt) = handle.bounce_ptr() {
            unsafe {
                handle
                    .as_ptr()
                    .add(offset)
                    .as_ptr()
                    .copy_from_nonoverlapping(map_virt.add(offset).as_ptr(), size);
            }
        }
    }
}

/// Cache-maintenance hook a shared provider observed for its real storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedCacheOp {
    ForDevice(DmaDirection),
    ForCpu(DmaDirection),
}

/// Real byte storage that independently mapped device views share.
struct SharedReleaseLease {
    tracker: Arc<TrackingDmaOp>,
    pages: core::mem::ManuallyDrop<SharedPages>,
}

impl Drop for SharedReleaseLease {
    fn drop(&mut self) {
        // SAFETY: Drop runs once for the unique release lease.
        let pages = unsafe { core::mem::ManuallyDrop::take(&mut self.pages) };
        if self.tracker.fail_shared_release.load(Ordering::SeqCst) {
            pages.quarantine();
            self.tracker.quarantined_shared.lock().unwrap().push(pages);
        }
    }
}

/// Real byte storage that independently mapped device views share.
pub struct RecordingSharedStorage {
    bytes: Vec<u8>,
    gate: Arc<DmaMemoryAccess>,
    cpu_memory_type: CpuMemoryType,
    cache_ops: Mutex<Vec<SharedCacheOp>>,
}

impl RecordingSharedStorage {
    pub fn new(len: usize, cpu_memory_type: CpuMemoryType) -> Arc<Self> {
        Arc::new(Self {
            bytes: vec![0; len],
            gate: Arc::new(DmaMemoryAccess::default()),
            cpu_memory_type,
            cache_ops: Mutex::new(Vec::new()),
        })
    }

    /// Device segment covering exactly the retained bytes.
    pub fn segment(&self) -> DmaSegment {
        DmaSegment::new(
            DmaAddr::from(self.bytes.as_ptr() as u64),
            NonZeroUsize::new(self.bytes.len()).expect("shared test storage must not be empty"),
        )
    }

    /// Device segments splitting the retained bytes into two adjacent ranges.
    pub fn split_segments(&self) -> Vec<DmaSegment> {
        let mid = self.bytes.len() / 2;
        let base = self.bytes.as_ptr() as u64;
        vec![
            DmaSegment::new(
                DmaAddr::from(base),
                NonZeroUsize::new(mid).expect("shared test storage must hold two segments"),
            ),
            DmaSegment::new(
                DmaAddr::from(base + mid as u64),
                NonZeroUsize::new(self.bytes.len() - mid)
                    .expect("shared test storage must hold two segments"),
            ),
        ]
    }

    /// Cache-maintenance hooks recorded so far, in call order.
    pub fn cache_ops(&self) -> Vec<SharedCacheOp> {
        self.cache_ops.lock().unwrap().clone()
    }
}

/// Zero-copy shared mapping over [`RecordingSharedStorage`].
///
/// It records the cache-maintenance hooks instead of running hardware cache
/// operations, so the DMA API can be exercised without a cache controller.
///
/// The fixture reports the capability that created the importing pool, which is
/// what a real provider does: it was handed the device by the same owner.
pub struct RecordingSharedBacking {
    device: DeviceDma,
    storage: Arc<RecordingSharedStorage>,
    segments: Vec<DmaSegment>,
    direction: DmaDirection,
    access_model: CpuAccessModel,
}

/// Creates one device view of `storage` for `device` in the given direction.
pub fn shared_backing(
    device: &DeviceDma,
    storage: &Arc<RecordingSharedStorage>,
    direction: DmaDirection,
) -> Box<dyn DmaMappingBacking> {
    shared_backing_segments(device, storage, direction, vec![storage.segment()])
}

/// Creates one device view over the given real segments of `storage`.
pub fn shared_backing_segments(
    device: &DeviceDma,
    storage: &Arc<RecordingSharedStorage>,
    direction: DmaDirection,
    segments: Vec<DmaSegment>,
) -> Box<dyn DmaMappingBacking> {
    backing_segments_with_model(
        device,
        storage,
        direction,
        segments,
        CpuAccessModel::SharedBytes,
    )
}

/// Creates an exclusive provider over the same real storage.
pub fn exclusive_backing(
    device: &DeviceDma,
    storage: &Arc<RecordingSharedStorage>,
    direction: DmaDirection,
) -> Box<dyn DmaMappingBacking> {
    backing_segments_with_model(
        device,
        storage,
        direction,
        vec![storage.segment()],
        CpuAccessModel::Exclusive,
    )
}

fn backing_segments_with_model(
    device: &DeviceDma,
    storage: &Arc<RecordingSharedStorage>,
    direction: DmaDirection,
    segments: Vec<DmaSegment>,
    access_model: CpuAccessModel,
) -> Box<dyn DmaMappingBacking> {
    Box::new(RecordingSharedBacking {
        device: device.clone(),
        storage: Arc::clone(storage),
        segments,
        direction,
        access_model,
    })
}

// SAFETY: the backing retains the real byte storage together with the shared
// gate, reports the attributes of its single segment at a stable address, and
// never hands those bytes out as a Rust reference or slice.
unsafe impl DmaMappingBacking for RecordingSharedBacking {
    fn device(&self) -> &DeviceDma {
        &self.device
    }

    fn cpu_memory_type(&self) -> CpuMemoryType {
        self.storage.cpu_memory_type
    }

    fn access_model(&self) -> CpuAccessModel {
        self.access_model
    }

    fn direction(&self) -> DmaDirection {
        self.direction
    }

    fn segments(&self) -> &[DmaSegment] {
        &self.segments
    }

    fn access_gate(&self) -> &Arc<DmaMemoryAccess> {
        &self.storage.gate
    }

    unsafe fn sync_for_device(&self, direction: DmaDirection) {
        self.storage
            .cache_ops
            .lock()
            .unwrap()
            .push(SharedCacheOp::ForDevice(direction));
    }

    unsafe fn sync_for_cpu(&self, direction: DmaDirection) {
        self.storage
            .cache_ops
            .lock()
            .unwrap()
            .push(SharedCacheOp::ForCpu(direction));
    }
}
