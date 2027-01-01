extern crate alloc;

#[path = "support/host_sync.rs"]
mod host_sync;

use alloc::{
    alloc::{alloc_zeroed, dealloc},
    sync::Arc,
    vec::Vec,
};
use core::{
    alloc::Layout,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use dma_api::{
    BufferHandoffState, CacheOps, ContiguousBufferPool, DeviceDma, DmaAccessError, DmaAddr,
    DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency, DmaConstraints,
    DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaSegment, DmaStreaming,
    PoolGrowthPolicy,
};

type AllocHook = dyn Fn(usize) -> Option<Result<(), DmaError>> + Send + Sync;
type DeallocHook = dyn Fn(usize) + Send + Sync;

#[derive(Default)]
struct CountingDmaOp {
    fail_after_allocs: AtomicUsize,
    fail_enabled: AtomicBool,
    alloc_hook: std::sync::Mutex<Option<Arc<AllocHook>>>,
    dealloc_hook: std::sync::Mutex<Option<Arc<DeallocHook>>>,
    alloc_contiguous: AtomicUsize,
    dealloc_contiguous: AtomicUsize,
    sync_for_device: AtomicUsize,
    sync_for_device_bytes: AtomicUsize,
    sync_for_cpu: AtomicUsize,
    sync_for_cpu_bytes: AtomicUsize,
    map_streaming: AtomicUsize,
}

impl CountingDmaOp {
    fn clear_sync(&self) {
        self.sync_for_device.store(0, Ordering::SeqCst);
        self.sync_for_device_bytes.store(0, Ordering::SeqCst);
        self.sync_for_cpu.store(0, Ordering::SeqCst);
        self.sync_for_cpu_bytes.store(0, Ordering::SeqCst);
    }

    fn clear_allocs(&self) {
        self.alloc_contiguous.store(0, Ordering::SeqCst);
        self.dealloc_contiguous.store(0, Ordering::SeqCst);
    }

    fn enable_fail_after(&self, count: usize) {
        self.fail_after_allocs.store(count, Ordering::SeqCst);
        self.fail_enabled.store(true, Ordering::SeqCst);
    }

    fn set_alloc_hook(&self, hook: Option<Arc<AllocHook>>) {
        *self.alloc_hook.lock().unwrap() = hook;
    }

    fn set_dealloc_hook(&self, hook: Option<Arc<DeallocHook>>) {
        *self.dealloc_hook.lock().unwrap() = hook;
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
unsafe impl DmaAllocation for CountingDmaOp {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        _constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let count = self.alloc_contiguous.fetch_add(1, Ordering::SeqCst);
        if self.fail_enabled.load(Ordering::SeqCst)
            && count >= self.fail_after_allocs.load(Ordering::SeqCst)
        {
            self.alloc_contiguous.fetch_sub(1, Ordering::SeqCst);
            return Err(DmaError::NoMemory);
        }
        let hook = self.alloc_hook.lock().unwrap().clone();
        if let Some(hook) = hook
            && let Some(Err(err)) = hook(count)
        {
            self.alloc_contiguous.fetch_sub(1, Ordering::SeqCst);
            return Err(err);
        }
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout) })
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        let count = self.dealloc_contiguous.fetch_add(1, Ordering::SeqCst);
        let hook = self.dealloc_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(count);
        }
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unsafe { self.alloc_contiguous(constraints, layout) }
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { self.dealloc_contiguous(handle) }
    }
}

// SAFETY: Host test streaming mappings preserve the caller buffer without
// exposing addresses to real hardware.
unsafe impl DmaStreaming for CountingDmaOp {
    unsafe fn map_streaming(
        &self,
        _constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        _direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        self.map_streaming.fetch_add(1, Ordering::SeqCst);
        let layout = Layout::from_size_align(size.get(), 1)?;
        Ok(
            unsafe {
                DmaMapHandle::new(addr, (addr.as_ptr() as usize as u64).into(), layout, None)
            },
        )
    }

    unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
        Ok(())
    }
}

impl DmaBinding for CountingDmaOp {}

impl DmaCache for CountingDmaOp {
    fn cache_ops(&self) -> Option<&dyn CacheOps> {
        Some(&HOST_TEST_CACHE_OPS)
    }

    unsafe fn sync_alloc_for_device(
        &self,
        _handle: &DmaAllocHandle,
        _offset: usize,
        size: usize,
        _direction: DmaDirection,
    ) {
        self.sync_for_device.fetch_add(1, Ordering::SeqCst);
        self.sync_for_device_bytes.fetch_add(size, Ordering::SeqCst);
    }

    unsafe fn sync_alloc_for_cpu(
        &self,
        _handle: &DmaAllocHandle,
        _offset: usize,
        size: usize,
        _direction: DmaDirection,
    ) {
        self.sync_for_cpu.fetch_add(1, Ordering::SeqCst);
        self.sync_for_cpu_bytes.fetch_add(size, Ordering::SeqCst);
    }
}

fn non_coherent_device() -> (DeviceDma, Arc<CountingDmaOp>) {
    let op = Arc::new(CountingDmaOp::default());
    let dev = DeviceDma::new_shared(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX).with_align(64),
        ),
        op.clone(),
    )
    .unwrap();
    (dev, op)
}

#[test]
fn fixed_pool_backpressures_without_post_warmup_allocation_or_mapping() {
    let (dev, op) = non_coherent_device();
    let layout = Layout::from_size_align(256, 64).unwrap();
    let pool = ContiguousBufferPool::new_fixed(dev, layout, DmaDirection::ToDevice, 2).unwrap();

    assert_eq!(op.alloc_contiguous.load(Ordering::SeqCst), 2);
    assert_eq!(op.map_streaming.load(Ordering::SeqCst), 0);
    op.clear_allocs();

    let first = pool.alloc().unwrap();
    let second = pool.alloc().unwrap();
    assert!(matches!(pool.alloc(), Err(DmaError::NoMemory)));
    assert_eq!(op.alloc_contiguous.load(Ordering::SeqCst), 0);
    assert_eq!(op.map_streaming.load(Ordering::SeqCst), 0);

    let first_gen = first.generation();
    drop(first);
    let reused = pool.alloc().unwrap();
    assert!(reused.generation() > first_gen);
    assert_eq!(op.alloc_contiguous.load(Ordering::SeqCst), 0);

    drop(reused);
    drop(second);
    let stats = pool.stats();
    assert_eq!(stats.init_allocs, 2);
    assert_eq!(stats.grow_allocs, 0);
    assert_eq!(stats.backpressure_events, 1);
    assert_eq!(stats.available_slots, 2);
    assert_eq!(stats.checked_out_slots, 0);
    assert_eq!(stats.local_returns + stats.remote_returns, stats.checkouts);
    assert!(core::mem::size_of_val(&pool.alloc().unwrap()) <= 3 * core::mem::size_of::<u64>());
}

#[test]
fn growable_pool_respects_explicit_upper_bound_and_rolls_back_init_failure() {
    let (dev, op) = non_coherent_device();
    let layout = Layout::from_size_align(128, 64).unwrap();

    op.enable_fail_after(2);
    assert!(matches!(
        ContiguousBufferPool::new_fixed(dev.clone(), layout, DmaDirection::FromDevice, 4),
        Err(DmaError::NoMemory)
    ));
    assert_eq!(
        op.dealloc_contiguous.load(Ordering::SeqCst),
        op.alloc_contiguous.load(Ordering::SeqCst)
    );

    op.fail_enabled.store(false, Ordering::SeqCst);
    let pool = ContiguousBufferPool::new_with_growth(
        dev,
        layout,
        DmaDirection::FromDevice,
        1,
        PoolGrowthPolicy::Growable { max_capacity: 3 },
    )
    .unwrap();
    let _a = pool.alloc().unwrap();
    let _b = pool.alloc().unwrap();
    let _c = pool.alloc().unwrap();
    assert!(matches!(pool.alloc(), Err(DmaError::NoMemory)));

    let stats = pool.stats();
    assert_eq!(stats.init_allocs, 1);
    assert_eq!(stats.grow_allocs, 2);
    assert_eq!(stats.allocated_slots, 3);
    assert_eq!(stats.max_capacity, 3);
    assert_eq!(stats.backpressure_events, 1);
}

#[test]
fn local_cache_and_cross_thread_returns_preserve_all_tokens() {
    let (dev, _op) = non_coherent_device();
    let layout = Layout::from_size_align(128, 64).unwrap();
    let pool =
        ContiguousBufferPool::new_fixed(dev, layout, DmaDirection::Bidirectional, 2).unwrap();
    let mut local = pool.local();

    let b1 = local.alloc().unwrap();
    let b2 = local.alloc().unwrap();
    assert!(local.recycle(b1).is_ok());
    assert_eq!(local.local_free_len(), 1);
    let b3 = local.alloc().unwrap();

    let mut handles = Vec::new();
    for buf in [b2, b3] {
        handles.push(std::thread::spawn(move || {
            drop(buf);
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let r1 = local.alloc().unwrap();
    let r2 = local.alloc().unwrap();
    drop((r1, r2));

    let stats = pool.stats();
    assert_eq!(stats.local_returns, 1);
    assert_eq!(stats.remote_returns, 4);
    assert_eq!(stats.checkouts, 5);
    assert_eq!(stats.available_slots, 2);
    assert_eq!(stats.checked_out_slots, 0);
}

#[test]
fn handoff_syncs_valid_prefix_once_and_skips_redundant_or_cpu_invalidations() {
    let (dev, op) = non_coherent_device();
    let layout = Layout::from_size_align(256, 64).unwrap();
    let tx_pool =
        ContiguousBufferPool::new_fixed(dev.clone(), layout, DmaDirection::ToDevice, 1).unwrap();
    let rx_pool =
        ContiguousBufferPool::new_fixed(dev, layout, DmaDirection::FromDevice, 1).unwrap();

    let mut tx = tx_pool.alloc().unwrap();
    assert_eq!(tx.handoff_state(), BufferHandoffState::CpuOwned);
    tx.write_cpu_checked(64, |bytes| bytes.fill(0xaa));
    tx.prepare_prefix_for_device(64).unwrap();
    assert_eq!(tx.handoff_state(), BufferHandoffState::Prepared);
    assert_eq!(op.sync_for_device.load(Ordering::SeqCst), 1);
    assert_eq!(op.sync_for_device_bytes.load(Ordering::SeqCst), 64);

    // Duplicate prepare for the same or smaller prefix must not re-sync.
    tx.prepare_prefix_for_device(64).unwrap();
    assert_eq!(op.sync_for_device.load(Ordering::SeqCst), 1);

    // Unpublished rollback returns to CPU without invalidating.
    tx.rollback_to_cpu().unwrap();
    assert_eq!(tx.handoff_state(), BufferHandoffState::CpuOwned);
    assert_eq!(op.sync_for_cpu.load(Ordering::SeqCst), 0);

    // CPU edit resets prepared state so the next prepare publishes changes.
    tx.prepare_prefix_for_device(64).unwrap();
    assert_eq!(op.sync_for_device.load(Ordering::SeqCst), 2);
    tx.write_cpu_checked(80, |bytes| bytes[64..80].fill(0xbb));
    assert_eq!(tx.handoff_state(), BufferHandoffState::CpuOwned);
    tx.prepare_prefix_for_device(80).unwrap();
    assert_eq!(op.sync_for_device.load(Ordering::SeqCst), 3);

    // Pure ToDevice completion must never invalidate CPU cache lines.
    tx.mark_in_flight().unwrap();
    assert_eq!(tx.handoff_state(), BufferHandoffState::InFlight);
    // Safe rollback and CPU-only completion must reject published in-flight tokens.
    assert!(matches!(tx.rollback_to_cpu(), Err(DmaAccessError::Busy)));
    assert!(matches!(tx.complete_from_cpu(), Err(DmaAccessError::Busy)));
    // SAFETY: test owns the mock backend and simulates TX completion before reclaim.
    unsafe { tx.complete_prefix_for_cpu(80) };
    assert_eq!(tx.handoff_state(), BufferHandoffState::CpuOwned);
    assert_eq!(op.sync_for_cpu.load(Ordering::SeqCst), 0);
    assert_eq!(tx_pool.stats().sync_to_device_skipped, 1);
    assert_eq!(tx_pool.stats().sync_to_cpu_skipped, 1);

    op.clear_sync();
    let rx = rx_pool.alloc().unwrap();
    rx.prepare_prefix_for_device(256).unwrap();
    rx.mark_in_flight().unwrap();
    // SAFETY: test simulates completed RX DMA covering bytes 0..72.
    unsafe { rx.complete_prefix_for_cpu(72) };
    // Duplicate completion must not invalidate again.
    // SAFETY: token is already CPU-owned and no device DMA is active.
    unsafe { rx.complete_prefix_for_cpu(72) };
    assert_eq!(op.sync_for_cpu.load(Ordering::SeqCst), 1);
    assert_eq!(op.sync_for_cpu_bytes.load(Ordering::SeqCst), 72);
    assert_eq!(rx_pool.stats().sync_to_cpu_skipped, 1);

    // CPU-copied RX completion after confirmed stop must never invalidate dirty CPU writes.
    rx.prepare_prefix_for_device(256).unwrap();
    rx.mark_in_flight().unwrap();
    assert!(matches!(rx.complete_from_cpu(), Err(DmaAccessError::Busy)));
    // SAFETY: test performs no live hardware DMA on `rx`.
    unsafe { rx.complete_from_cpu_after_stop() };
    assert_eq!(op.sync_for_cpu.load(Ordering::SeqCst), 1);
    assert_eq!(rx_pool.stats().sync_to_cpu_skipped, 2);
}

#[test]
fn scope_and_validate_segments_reject_wrong_device_and_bad_geometry() {
    let (dev_a, _op_a) = non_coherent_device();
    let (dev_b, _op_b) = non_coherent_device();
    let pool = ContiguousBufferPool::new_fixed(
        dev_a.clone(),
        Layout::from_size_align(256, 64).unwrap(),
        DmaDirection::ToDevice,
        1,
    )
    .unwrap();
    let buf = pool.alloc().unwrap();
    assert!(buf.belongs_to(&dev_a));
    assert!(!buf.belongs_to(&dev_b));

    let seg = DmaSegment::new(buf.dma_addr(), NonZeroUsize::new(128).unwrap());
    assert!(
        dev_a
            .validate_segments(&[seg], NonZeroUsize::new(128).unwrap(), NonZeroUsize::MIN)
            .is_ok()
    );
    assert!(
        dev_a
            .validate_segments(&[seg], NonZeroUsize::new(64).unwrap(), NonZeroUsize::MIN)
            .is_err()
    );

    let misaligned = DmaSegment::new(DmaAddr::from(0x1001), NonZeroUsize::new(64).unwrap());
    assert!(
        dev_a
            .validate_segments(
                &[misaligned],
                NonZeroUsize::new(64).unwrap(),
                NonZeroUsize::MIN
            )
            .is_err()
    );
}

#[test]
fn in_flight_drop_and_pool_quarantine_isolate_without_reuse_or_free() {
    let (dev, op) = non_coherent_device();
    let pool = ContiguousBufferPool::new_fixed(
        dev,
        Layout::from_size_align(128, 64).unwrap(),
        DmaDirection::FromDevice,
        2,
    )
    .unwrap();

    let in_flight = pool.alloc().unwrap();
    in_flight.prepare_prefix_for_device(128).unwrap();
    in_flight.mark_in_flight().unwrap();
    // Dropping while in flight must quarantine instead of recycling.
    drop(in_flight);

    let stats = pool.stats();
    assert_eq!(stats.quarantined_slots, 1);
    assert_eq!(stats.leaked_in_flight_drops, 1);
    assert_eq!(stats.available_slots, 1);

    // Explicit pool quarantine blocks new checkouts and precedes sync fast paths.
    let mut local = pool.local();
    let live = local.alloc().unwrap();
    live.prepare_prefix_for_device(128).unwrap();
    pool.quarantine();
    assert!(matches!(
        live.mark_in_flight(),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(
        live.prepare_prefix_for_device(0),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(pool.alloc(), Err(DmaError::NoMemory)));
    // Failed local recycling must not permanently pin unpublished memory.
    drop(local.recycle(live).unwrap_err());
    assert_eq!(pool.stats().quarantined_slots, 1);
    drop(local);
    drop(pool);

    // Only the non-quarantined slot may be freed on pool drop.
    assert_eq!(op.dealloc_contiguous.load(Ordering::SeqCst), 1);
}

#[test]
fn local_alloc_propagates_real_backing_error() {
    let (dev, op) = non_coherent_device();
    let layout = Layout::from_size_align(128, 64).unwrap();
    let pool = ContiguousBufferPool::new_with_growth(
        dev,
        layout,
        DmaDirection::ToDevice,
        0,
        PoolGrowthPolicy::Growable { max_capacity: 1 },
    )
    .unwrap();
    let mut local = pool.local();

    op.set_alloc_hook(Some(Arc::new(|_| {
        Some(Err(DmaError::Unsupported("custom backing failure")))
    })));
    let err = local.alloc().unwrap_err();
    assert!(
        matches!(err, DmaError::Unsupported("custom backing failure")),
        "expected real backing error, got {err:?}"
    );
    assert_eq!(pool.stats().allocated_slots, 0);
    assert_eq!(pool.stats().grow_allocs, 0);
}

#[test]
fn concurrent_growth_allocates_outside_lock_and_reuses_failed_reservation() {
    use std::{sync::mpsc, time::Duration};

    let (dev, op) = non_coherent_device();
    let layout = Layout::from_size_align(128, 64).unwrap();
    let pool = ContiguousBufferPool::new_with_growth(
        dev,
        layout,
        DmaDirection::ToDevice,
        0,
        PoolGrowthPolicy::Growable { max_capacity: 2 },
    )
    .unwrap();

    let (first_entered_tx, first_entered_rx) = mpsc::channel();
    let (release_first_tx, release_first_rx) = mpsc::channel();
    let release_first_rx = std::sync::Mutex::new(release_first_rx);
    let first_call = AtomicBool::new(false);
    op.set_alloc_hook(Some(Arc::new(move |_| {
        if !first_call.swap(true, Ordering::SeqCst) {
            first_entered_tx.send(()).unwrap();
            let _ = release_first_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2));
            return Some(Err(DmaError::Unsupported("transient growth failure")));
        }
        Some(Ok(()))
    })));

    let pool_a = pool.clone();
    let thread_a = std::thread::spawn(move || pool_a.alloc());
    first_entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("thread A must enter allocate_backing");

    // Thread B must be able to reserve and allocate the second slot while
    // thread A is paused inside allocate_backing (no grow lock held).
    let (b_done_tx, b_done_rx) = mpsc::channel();
    let pool_b = pool.clone();
    let thread_b = std::thread::spawn(move || {
        let res = pool_b.try_grow_one();
        let _ = b_done_tx.send(res);
    });

    let b_result = b_done_rx.recv_timeout(Duration::from_millis(500));
    let _ = release_first_tx.send(());

    let a_result = thread_a.join().unwrap();
    thread_b.join().unwrap();
    op.set_alloc_hook(None);

    let b_result = b_result.expect("concurrent growth must not block on allocate_backing");
    assert!(b_result.is_ok(), "thread B growth failed: {b_result:?}");
    assert!(
        matches!(
            a_result,
            Err(DmaError::Unsupported("transient growth failure"))
        ),
        "expected thread A error propagation, got {a_result:?}"
    );

    // Reusing the failed reservation must allow filling all max_capacity slots
    // without leaving an index hole.
    let slot_a = pool.alloc().unwrap();
    let slot_b = pool.alloc().unwrap();
    assert!(matches!(pool.alloc(), Err(DmaError::NoMemory)));
    drop((slot_a, slot_b));
    let stats = pool.stats();
    assert_eq!(stats.allocated_slots, 2);
    assert_eq!(stats.grow_allocs, 2);
    assert_eq!(stats.available_slots, 2);
}

#[test]
fn quarantine_during_growth_aborts_commit_and_drops_outside_lock() {
    use std::{sync::mpsc, time::Duration};

    let (dev, op) = non_coherent_device();
    let layout = Layout::from_size_align(128, 64).unwrap();
    let pool = ContiguousBufferPool::new_with_growth(
        dev,
        layout,
        DmaDirection::ToDevice,
        0,
        PoolGrowthPolicy::Growable { max_capacity: 2 },
    )
    .unwrap();

    let pool_in_alloc = pool.clone();
    op.set_alloc_hook(Some(Arc::new(move |_| {
        pool_in_alloc.quarantine();
        Some(Ok(()))
    })));

    let (dealloc_entered_tx, dealloc_entered_rx) = mpsc::channel();
    let (release_dealloc_tx, release_dealloc_rx) = mpsc::channel();
    let release_dealloc_rx = std::sync::Mutex::new(release_dealloc_rx);
    op.set_dealloc_hook(Some(Arc::new(move |_| {
        let _ = dealloc_entered_tx.send(());
        let _ = release_dealloc_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2));
    })));

    let pool_a = pool.clone();
    let thread_a = std::thread::spawn(move || pool_a.try_grow_one());
    let dealloc_entered = dealloc_entered_rx.recv_timeout(Duration::from_millis(500));

    let probe_result = if dealloc_entered.is_ok() {
        // While backing drop runs, acquiring the grow lock from another thread
        // must proceed immediately instead of deadlocking.
        let (probe_tx, probe_rx) = mpsc::channel();
        let pool_probe = pool.clone();
        let probe = std::thread::spawn(move || {
            let _ = probe_tx.send(pool_probe.try_grow_one());
        });
        let res = probe_rx.recv_timeout(Duration::from_millis(500));
        let _ = release_dealloc_tx.send(());
        probe.join().unwrap();
        Some(res)
    } else {
        let _ = release_dealloc_tx.send(());
        None
    };

    let grow_result = thread_a.join().unwrap();
    op.set_alloc_hook(None);
    op.set_dealloc_hook(None);

    assert!(
        matches!(grow_result, Err(DmaError::NoMemory)),
        "growth racing with quarantine must fail closed, got {grow_result:?}"
    );
    assert!(
        dealloc_entered.is_ok(),
        "aborted growth must free backing immediately instead of committing it"
    );
    let probe_result = probe_result
        .expect("probe must run")
        .expect("backing drop must not hold grow lock");
    assert!(
        matches!(probe_result, Err(DmaError::NoMemory)),
        "quarantined pool must reject probe growth, got {probe_result:?}"
    );
    let stats = pool.stats();
    assert_eq!(stats.allocated_slots, 0);
    assert_eq!(stats.grow_allocs, 0);
    assert_eq!(
        op.dealloc_contiguous.load(Ordering::SeqCst),
        op.alloc_contiguous.load(Ordering::SeqCst)
    );
}
