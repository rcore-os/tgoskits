extern crate alloc;
// Link the runtime-owned synchronization provider used by DMA pool tests.
extern crate ax_runtime as _;

use alloc::{
    alloc::{GlobalAlloc, alloc_zeroed, dealloc},
    boxed::Box,
};
use core::{alloc::Layout, cell::Cell, num::NonZeroUsize, ptr::NonNull};
use std::alloc::System;

struct CountingAllocator;

std::thread_local! {
    static COUNTING_ENABLED: Cell<bool> = const { Cell::new(false) };
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

fn measure_thread_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    THREAD_ALLOCS.with(|count| count.set(0));
    COUNTING_ENABLED.with(|enabled| enabled.set(true));
    let result = f();
    COUNTING_ENABLED.with(|enabled| enabled.set(false));
    let allocs = THREAD_ALLOCS.with(Cell::get);
    (result, allocs)
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING_ENABLED.with(Cell::get) && !COUNTING_ACTIVE.with(Cell::get) {
            COUNTING_ACTIVE.with(|active| active.set(true));
            THREAD_ALLOCS.with(|count| count.set(count.get() + 1));
            COUNTING_ACTIVE.with(|active| active.set(false));
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if COUNTING_ENABLED.with(Cell::get) && !COUNTING_ACTIVE.with(Cell::get) {
            COUNTING_ACTIVE.with(|active| active.set(true));
            THREAD_ALLOCS.with(|count| count.set(count.get() + 1));
            COUNTING_ACTIVE.with(|active| active.set(false));
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING_ENABLED.with(Cell::get) && !COUNTING_ACTIVE.with(Cell::get) {
            COUNTING_ACTIVE.with(|active| active.set(true));
            THREAD_ALLOCS.with(|count| count.set(count.get() + 1));
            COUNTING_ACTIVE.with(|active| active.set(false));
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL_ALLOCATOR: CountingAllocator = CountingAllocator;

use dma_api::{
    CacheOps, DeviceDma, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency,
    DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaStreaming,
};
use rdif_eth::{
    DmaBuffer, IRxQueue, ITxQueue, NetError, NetQueueId, QueueConfig, RxCompletion, SubmitError,
    WifiOperation, WifiTransaction, Wpa2Pmk,
};

struct MockError;

impl core::fmt::Debug for MockError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("MockError")
    }
}

impl core::fmt::Display for MockError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("mock error")
    }
}

impl core::error::Error for MockError {}

struct TestDma;

impl TestDma {
    unsafe fn allocate(layout: Layout) -> Result<DmaAllocHandle, DmaError> {
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout) })
    }
}

unsafe impl DmaAllocation for TestDma {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        _constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unsafe { Self::allocate(layout) }
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        _constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unsafe { Self::allocate(layout) }
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        Ok(())
    }
}

unsafe impl DmaStreaming for TestDma {
    unsafe fn map_streaming(
        &self,
        _constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        _direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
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

impl DmaBinding for TestDma {}

impl CacheOps for TestDma {
    unsafe fn flush(&self, _addr: NonNull<u8>, _size: usize) {}

    unsafe fn invalidate(&self, _addr: NonNull<u8>, _size: usize) {}
}

impl DmaCache for TestDma {
    fn cache_ops(&self) -> Option<&dyn CacheOps> {
        Some(self)
    }
}

static TEST_DMA: TestDma = TestDma;

fn dma_buffer(len: usize) -> DmaBuffer {
    let dev = DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::Coherent,
            DmaConstraints::new(u64::MAX),
        ),
        &TEST_DMA,
    );
    let pool = dma_api::ContiguousBufferPool::new_fixed(
        dev.clone(),
        Layout::from_size_align(256, 64).unwrap(),
        DmaDirection::Bidirectional,
        1,
    )
    .unwrap();
    match DmaBuffer::new(pool.alloc().unwrap(), len) {
        Ok(buffer) => buffer,
        Err(_) => panic!("test DMA token length must fit its allocation"),
    }
}

struct MockTxQueue {
    completed: Option<DmaBuffer>,
    reject_next: bool,
}

impl MockTxQueue {
    const fn new() -> Self {
        Self {
            completed: None,
            reject_next: false,
        }
    }
}

impl ITxQueue for MockTxQueue {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(1)
    }

    fn config(&self) -> QueueConfig {
        queue_config()
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if core::mem::take(&mut self.reject_next) {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        self.completed = Some(buffer);
        Ok(())
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        self.completed.take()
    }
}

struct MockRxQueue {
    completed: Option<DmaBuffer>,
}

impl MockRxQueue {
    const fn new() -> Self {
        Self { completed: None }
    }
}

impl IRxQueue for MockRxQueue {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(2)
    }

    fn config(&self) -> QueueConfig {
        queue_config()
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        self.completed = Some(buffer);
        Ok(())
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        self.completed.take().map(|buffer| {
            let len = buffer.len() / 2;
            RxCompletion::from_cpu(buffer, len)
        })
    }
}

const fn queue_config() -> QueueConfig {
    QueueConfig {
        dma_mask: u64::MAX,
        align: 64,
        buf_size: 2048,
        ring_size: 128,
    }
}

#[test]
fn rdif_eth_errors_map_to_io_kinds() {
    assert!(matches!(
        rdif_eth::io::ErrorKind::from(NetError::DeviceNotPresent),
        rdif_eth::io::ErrorKind::NotAvailable
    ));
    assert!(matches!(
        rdif_eth::io::ErrorKind::from(NetError::NotSupported),
        rdif_eth::io::ErrorKind::Unsupported
    ));
    assert!(matches!(
        rdif_eth::io::ErrorKind::from(NetError::Retry),
        rdif_eth::io::ErrorKind::Interrupted
    ));
    assert!(matches!(
        rdif_eth::io::ErrorKind::from(NetError::NoMemory),
        rdif_eth::io::ErrorKind::OutOfMemory
    ));
    assert!(matches!(
        rdif_eth::io::ErrorKind::from(NetError::LinkDown),
        rdif_eth::io::ErrorKind::NotAvailable
    ));
    assert!(matches!(
        rdif_eth::io::ErrorKind::from(NetError::Other(Box::new(MockError))),
        rdif_eth::io::ErrorKind::Other(_)
    ));
    assert!(matches!(
        NetError::from(DmaError::NoMemory),
        NetError::NoMemory
    ));
    assert!(matches!(
        NetError::from(DmaError::ZeroSizedBuffer),
        NetError::Other(_)
    ));
}

#[test]
fn submit_failure_and_reclaim_preserve_unique_dma_token() {
    let mut tx = MockTxQueue::new();
    tx.reject_next = true;
    let buffer = dma_buffer(128);
    let bus_addr = buffer.bus_addr();
    let error = tx.submit(buffer).unwrap_err();
    assert!(matches!(error.error(), NetError::Retry));
    let buffer = error.into_buffer();
    assert_eq!(buffer.bus_addr(), bus_addr);
    tx.submit(buffer).unwrap();
    let reclaimed = tx.reclaim().unwrap();
    assert_eq!(reclaimed.bus_addr(), bus_addr);

    let mut rx = MockRxQueue::new();
    rx.submit(reclaimed).unwrap();
    let completion = rx.reclaim().unwrap();
    assert_eq!(completion.buffer.bus_addr(), bus_addr);
    assert_eq!(completion.packet_len, 64);
}

#[test]
fn wifi_transaction_only_fills_missing_secured_entropy() {
    let mut ordinary = WifiTransaction::connect_wpa2_pmk("ssid", Wpa2Pmk::new([1; 32]));
    assert!(ordinary.needs_connect_entropy());
    ordinary.provide_connect_entropy([7; 32]);
    assert!(!ordinary.needs_connect_entropy());
    assert!(matches!(
        ordinary.operation(),
        WifiOperation::Connect {
            entropy: Some(value),
            ..
        } if *value == [7; 32]
    ));

    let mut explicit =
        WifiTransaction::connect_wpa2_pmk_with_entropy("ssid", Wpa2Pmk::new([1; 32]), [3; 32]);
    explicit.provide_connect_entropy([9; 32]);
    assert!(matches!(
        explicit.operation(),
        WifiOperation::Connect {
            entropy: Some(value),
            ..
        } if *value == [3; 32]
    ));

    let mut open = WifiTransaction::connect_open("ssid");
    open.provide_connect_entropy([5; 32]);
    assert!(matches!(
        open.operation(),
        WifiOperation::Connect { entropy: None, .. }
    ));
}

#[test]
fn dma_buffer_handoff_validates_scope_and_avoids_duplicate_sync() {
    use core::sync::atomic::{AtomicUsize, Ordering};

    struct CountingDma {
        to_device: AtomicUsize,
        to_cpu: AtomicUsize,
    }

    unsafe impl DmaAllocation for CountingDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
            Ok(unsafe {
                DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout)
            })
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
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

    unsafe impl DmaStreaming for CountingDma {
        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            addr: NonNull<u8>,
            size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            let layout = Layout::from_size_align(size.get(), 1)?;
            Ok(unsafe {
                DmaMapHandle::new(addr, (addr.as_ptr() as usize as u64).into(), layout, None)
            })
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
            Ok(())
        }
    }

    impl DmaBinding for CountingDma {}

    impl CacheOps for CountingDma {
        unsafe fn flush(&self, _addr: NonNull<u8>, _size: usize) {}

        unsafe fn invalidate(&self, _addr: NonNull<u8>, _size: usize) {}
    }

    impl DmaCache for CountingDma {
        fn cache_ops(&self) -> Option<&dyn CacheOps> {
            Some(self)
        }

        unsafe fn sync_alloc_for_device(
            &self,
            _handle: &DmaAllocHandle,
            _offset: usize,
            _size: usize,
            _direction: DmaDirection,
        ) {
            self.to_device.fetch_add(1, Ordering::SeqCst);
        }

        unsafe fn sync_alloc_for_cpu(
            &self,
            _handle: &DmaAllocHandle,
            _offset: usize,
            _size: usize,
            _direction: DmaDirection,
        ) {
            self.to_cpu.fetch_add(1, Ordering::SeqCst);
        }
    }

    static DMA: CountingDma = CountingDma {
        to_device: AtomicUsize::new(0),
        to_cpu: AtomicUsize::new(0),
    };
    let dev_a = DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX).with_align(64),
        ),
        &DMA,
    );
    let dev_b = DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX).with_align(64),
        ),
        &DMA,
    );
    let pool = dma_api::ContiguousBufferPool::new_fixed(
        dev_a.clone(),
        Layout::from_size_align(256, 64).unwrap(),
        DmaDirection::FromDevice,
        1,
    )
    .unwrap();

    // Reject oversized length without boxing or losing the token.
    let raw = pool.alloc().unwrap();
    let returned = DmaBuffer::new(raw, 257).unwrap_err();
    let buf = DmaBuffer::new(returned, 128).unwrap();
    assert!(core::mem::size_of_val(&buf) <= 32);

    // Scope and direction checks reject mismatched device capabilities and TX/RX direction.
    assert!(
        buf.validate_for_device(&dev_a, 128, NonZeroUsize::MIN, DmaDirection::FromDevice)
            .is_ok()
    );
    assert!(matches!(
        buf.validate_for_device(&dev_a, 128, NonZeroUsize::MIN, DmaDirection::ToDevice),
        Err(NetError::InvalidParts)
    ));
    assert!(matches!(
        buf.validate_for_device(&dev_b, 128, NonZeroUsize::MIN, DmaDirection::FromDevice),
        Err(NetError::InvalidParts)
    ));

    buf.prepare_for_device().unwrap();
    buf.prepare_for_device().unwrap();
    assert_eq!(DMA.to_device.load(Ordering::SeqCst), 1);

    buf.mark_in_flight().unwrap();
    assert!(buf.rollback_to_cpu().is_err());
    assert!(buf.complete_from_cpu().is_err());
    // SAFETY: mock DMA backend simulates device completion prior to reclaim.
    let completion = unsafe { RxCompletion::from_dma(buf, 200) };
    assert_eq!(completion.packet_len, 200);
    assert_eq!(DMA.to_cpu.load(Ordering::SeqCst), 1);
    // SAFETY: token is already CPU-owned and no device DMA is active.
    unsafe { completion.buffer.complete_for_cpu(128) };
    assert_eq!(DMA.to_cpu.load(Ordering::SeqCst), 1);

    completion.buffer.quarantine();
    assert!(matches!(
        completion.buffer.prepare_for_device(),
        Err(NetError::Stopped)
    ));
}

#[test]
fn rdif_eth_dma_buffer_hot_path_performs_zero_heap_allocations() {
    let dev = DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX).with_align(64),
        ),
        &TEST_DMA,
    );
    for direction in [DmaDirection::ToDevice, DmaDirection::FromDevice] {
        let pool = dma_api::ContiguousBufferPool::new_fixed(
            dev.clone(),
            Layout::from_size_align(256, 64).unwrap(),
            direction,
            2,
        )
        .unwrap();
        let mut local = pool.local();
        let mut transfer = || {
            let buf = DmaBuffer::new(local.alloc().unwrap(), 128).unwrap();
            let address = (buf.as_ptr(), buf.bus_addr());
            buf.prepare_for_device().unwrap();
            buf.mark_in_flight().unwrap();
            let buf = if direction == DmaDirection::FromDevice {
                // SAFETY: the fixture simulates RX completion without issuing DMA.
                unsafe { RxCompletion::from_dma(buf, 64) }.buffer
            } else {
                // SAFETY: no device can access the test TX buffer.
                unsafe { buf.complete_tx() };
                buf
            };
            assert_eq!((buf.as_ptr(), buf.bus_addr()), address);
            assert!(local.recycle(buf.into_inner()).is_ok());
        };
        transfer();
        let ((), allocs) = measure_thread_allocs(|| {
            for _ in 0..16 {
                transfer();
            }
        });
        assert_eq!(allocs, 0, "heap allocation on {direction:?} handoff");
        let stats = pool.stats();
        assert_eq!(stats.grow_allocs, 0);
        assert_eq!(stats.local_returns, 17);
        assert_eq!(stats.checked_out_slots, 0);
    }
}

#[test]
fn prepare_and_mark_in_flight_rolls_back_and_retains_errors() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::cell::RefCell;

    std::thread_local! {
        static QUARANTINE_ON_PREPARE: RefCell<Option<dma_api::ContiguousBufferPool>> =
            const { RefCell::new(None) };
    }

    struct HookedDma {
        to_device: AtomicUsize,
        to_cpu: AtomicUsize,
    }

    unsafe impl DmaAllocation for HookedDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            unsafe { TestDma::allocate(layout) }
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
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

    unsafe impl DmaStreaming for HookedDma {
        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            addr: NonNull<u8>,
            size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            let layout = Layout::from_size_align(size.get(), 1)?;
            Ok(unsafe {
                DmaMapHandle::new(addr, (addr.as_ptr() as usize as u64).into(), layout, None)
            })
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
            Ok(())
        }
    }

    impl DmaBinding for HookedDma {}

    impl CacheOps for HookedDma {
        unsafe fn flush(&self, _addr: NonNull<u8>, _size: usize) {}

        unsafe fn invalidate(&self, _addr: NonNull<u8>, _size: usize) {}
    }

    impl DmaCache for HookedDma {
        fn cache_ops(&self) -> Option<&dyn CacheOps> {
            Some(self)
        }

        unsafe fn sync_alloc_for_device(
            &self,
            _handle: &DmaAllocHandle,
            _offset: usize,
            _size: usize,
            _direction: DmaDirection,
        ) {
            self.to_device.fetch_add(1, Ordering::SeqCst);
            QUARANTINE_ON_PREPARE.with(|slot| {
                if let Some(pool) = slot.borrow_mut().take() {
                    pool.quarantine();
                }
            });
        }

        unsafe fn sync_alloc_for_cpu(
            &self,
            _handle: &DmaAllocHandle,
            _offset: usize,
            _size: usize,
            _direction: DmaDirection,
        ) {
            self.to_cpu.fetch_add(1, Ordering::SeqCst);
        }
    }

    static DMA: HookedDma = HookedDma {
        to_device: AtomicUsize::new(0),
        to_cpu: AtomicUsize::new(0),
    };
    let dev = DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX).with_align(64),
        ),
        &DMA,
    );
    let pool = dma_api::ContiguousBufferPool::new_fixed(
        dev,
        Layout::from_size_align(256, 64).unwrap(),
        DmaDirection::FromDevice,
        1,
    )
    .unwrap();

    // Successful handoff prepares once; unpublished rollback skips CPU invalidation.
    let buf = DmaBuffer::new(pool.alloc().unwrap(), 128).unwrap();
    buf.prepare_and_mark_in_flight().unwrap();
    assert_eq!(buf.handoff_state(), dma_api::BufferHandoffState::InFlight);
    assert_eq!(DMA.to_device.load(Ordering::SeqCst), 1);
    assert!(matches!(
        buf.prepare_and_mark_in_flight(),
        Err(NetError::Retry)
    ));
    assert_eq!(DMA.to_device.load(Ordering::SeqCst), 1);
    // SAFETY: the test never publishes this token to hardware.
    unsafe { buf.rollback_unpublished_to_cpu() };
    assert_eq!(buf.handoff_state(), dma_api::BufferHandoffState::CpuOwned);
    assert_eq!(DMA.to_cpu.load(Ordering::SeqCst), 0);

    // Quarantine racing between prepare and mark_in_flight makes both handoff and
    // rollback fail; the returned error must retain both causes.
    QUARANTINE_ON_PREPARE.with(|slot| *slot.borrow_mut() = Some(pool.clone()));
    let error = buf.prepare_and_mark_in_flight().unwrap_err();
    let message = error.to_string();
    assert!(message.contains("DMA handoff failed"), "{message}");
    assert!(
        message.contains("restoring CPU ownership also failed"),
        "{message}"
    );
    assert_eq!(
        buf.handoff_state(),
        dma_api::BufferHandoffState::Quarantined
    );
    let remote_returns_before = pool.stats().remote_returns;
    drop(buf);
    let stats = pool.stats();
    assert_eq!(stats.leaked_in_flight_drops, 0);
    assert_eq!(stats.remote_returns, remote_returns_before + 1);
    assert!(matches!(pool.alloc(), Err(dma_api::DmaError::NoMemory)));
}
