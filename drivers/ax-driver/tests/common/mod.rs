//! Host-only lock and kernel helper providers for deterministic driver tests.
//! These do not model IRQ, preemption, scheduling, or hardware behavior.

extern crate alloc;

use alloc::boxed::Box;
use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use ax_sync::{
    rwlock::{ReadState, RwLockOps, RwLockRequest, RwLockStorage, WriteState},
    spin::{RawSpinOps, SpinOps, SpinRequest, SpinState, SpinStorage},
};
use axklib::{
    BoxedIrqHandler, ConcurrentBoxedIrqHandler, IrqCpuMask, IrqHandle, IrqId, KlibError,
    KlibResult, PhysAddr, VirtAddr, klib::impl_trait,
};

struct HostLocks;

// SAFETY: these host test binaries have no kernel mutex provider. Their
// sessions may block host threads, and the wait hook does not re-enter.
#[cfg(all(feature = "rknpu", not(target_os = "none")))]
ax_sync::bind_host_mutex!(unsafe || {});

// SAFETY: this host fixture uses atomics for exclusive access and supplies
// no kernel scheduling or IRQ operations. Every success is paired with one
// Release store, using the same originating host thread's acquisition token.
#[ax_sync::impl_extern_trait]
unsafe impl SpinOps for HostLocks {
    fn init(_: &mut SpinStorage) {}

    fn lock(req: SpinRequest<'_>) -> SpinState {
        while !try_host_spin(req.storage()) {
            core::hint::spin_loop();
        }
        host_spin_state(&req)
    }

    fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
        try_host_spin(req.storage()).then(|| host_spin_state(&req))
    }

    unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
        release_host_spin(storage, state);
    }

    fn is_locked(storage: &SpinStorage) -> bool {
        host_spin_word(storage).load(Ordering::Acquire)
    }

    fn destroy(_: &mut SpinStorage) {}
}

// SAFETY: this host atomic operation does not change execution context.
// The same word excludes all raw and ordinary contenders.
#[ax_sync::impl_extern_trait]
unsafe impl RawSpinOps for HostLocks {
    unsafe fn lock_raw(req: SpinRequest<'_>) -> SpinState {
        while !try_host_spin(req.storage()) {
            core::hint::spin_loop();
        }
        host_spin_state(&req)
    }

    unsafe fn try_lock_raw(req: SpinRequest<'_>) -> Option<SpinState> {
        try_host_spin(req.storage()).then(|| host_spin_state(&req))
    }

    unsafe fn unlock_raw(storage: &SpinStorage, state: SpinState) {
        release_host_spin(storage, state);
    }
}

// Device acquisition in rdrive reads its OSAL slot through this interface.
//
// SAFETY: the native word admits one writer or multiple readers. Acquire and
// Release order access, and the wrapper returns each read or write token only
// to the matching release operation. The fixture uses no kernel context hooks.
#[ax_sync::impl_extern_trait]
unsafe impl RwLockOps for HostLocks {
    fn init(_: &mut RwLockStorage) {}

    fn read(req: RwLockRequest<'_>) -> ReadState {
        while !try_host_read(req.storage()) {
            core::hint::spin_loop();
        }
        ReadState::new(())
    }

    fn try_read(req: RwLockRequest<'_>) -> Option<ReadState> {
        try_host_read(req.storage()).then(|| ReadState::new(()))
    }

    unsafe fn read_unlock(storage: &RwLockStorage, state: ReadState) {
        // SAFETY: each successful read returns one unit token paired with
        // the increment of this storage's reader count.
        unsafe { state.take::<()>() };
        host_rw_word(storage).fetch_sub(1, Ordering::Release);
    }

    fn write(req: RwLockRequest<'_>) -> WriteState {
        while !try_host_write(req.storage()) {
            core::hint::spin_loop();
        }
        WriteState::new(())
    }

    fn try_write(req: RwLockRequest<'_>) -> Option<WriteState> {
        try_host_write(req.storage()).then(|| WriteState::new(()))
    }

    unsafe fn write_unlock(storage: &RwLockStorage, state: WriteState) {
        // SAFETY: this token is paired with the matching writer reservation.
        unsafe { state.take::<()>() };
        host_rw_word(storage).store(0, Ordering::Release);
    }

    fn is_locked(storage: &RwLockStorage) -> bool {
        host_rw_word(storage).load(Ordering::Acquire) != 0
    }

    fn is_locked_exclusive(storage: &RwLockStorage) -> bool {
        host_rw_word(storage).load(Ordering::Acquire) == WRITER
    }

    fn destroy(_: &mut RwLockStorage) {}
}

// SAFETY: this host fixture does not run kernel preemption or IRQ handling.
// No external CPU state is changed; every simulated enter has a paired exit.
#[cfg(not(all(feature = "host-test", feature = "virtio-net")))]
#[ax_sync::impl_extern_trait]
unsafe impl ax_sync::context::ContextOps for HostLocks {
    fn enter(_context: u8) -> ax_sync::context::ContextState {
        ax_sync::context::ContextState::new(0, 0)
    }

    unsafe fn exit(_context: u8, _state: ax_sync::context::ContextState) {}
}

const WRITER: usize = 1 << (usize::BITS - 1);

fn host_rw_word(storage: &RwLockStorage) -> &AtomicUsize {
    // SAFETY: HostLocks only uses the const-ready native word, never erased storage.
    unsafe { storage.native() }
}

fn try_host_read(storage: &RwLockStorage) -> bool {
    host_rw_word(storage)
        .try_update(Ordering::Acquire, Ordering::Relaxed, |readers| {
            (readers < WRITER - 1).then(|| readers + 1)
        })
        .is_ok()
}

fn try_host_write(storage: &RwLockStorage) -> bool {
    host_rw_word(storage)
        .compare_exchange(0, WRITER, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

fn host_spin_word(storage: &SpinStorage) -> &AtomicBool {
    // SAFETY: this provider never replaces its const-ready atomic word.
    unsafe { storage.native() }
}

fn try_host_spin(storage: &SpinStorage) -> bool {
    host_spin_word(storage)
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

fn host_spin_state(_req: &SpinRequest<'_>) -> SpinState {
    SpinState::new(())
}

fn release_host_spin(storage: &SpinStorage, state: SpinState) {
    // SAFETY: this provider always returns a unit token.
    unsafe { state.take::<()>() };
    host_spin_word(storage).store(false, Ordering::Release);
}

static MMIO_PADDR: AtomicUsize = AtomicUsize::new(0);
static MMIO_SIZE: AtomicUsize = AtomicUsize::new(0);
static MMIO_VADDR: AtomicUsize = AtomicUsize::new(0);

#[cfg(any(feature = "serial", feature = "starfive-soc"))]
pub fn register_mmio_mapping(paddr: usize, size: usize, vaddr: usize) {
    MMIO_PADDR.store(paddr, Ordering::SeqCst);
    MMIO_SIZE.store(size, Ordering::SeqCst);
    MMIO_VADDR.store(vaddr, Ordering::SeqCst);
}

struct KlibImpl;

impl_trait! {
    impl Klib for KlibImpl {
        fn mem_iomap(addr: PhysAddr, size: usize) -> KlibResult<VirtAddr> {
            let matches = addr.as_usize() == MMIO_PADDR.load(Ordering::SeqCst)
                && size == MMIO_SIZE.load(Ordering::SeqCst);
            let ptr = MMIO_VADDR.load(Ordering::SeqCst);
            if matches && ptr != 0 {
                Ok(VirtAddr::from_usize(ptr))
            } else {
                Err(KlibError::Unsupported)
            }
        }

        fn mem_virt_to_phys(addr: VirtAddr) -> PhysAddr {
            PhysAddr::from_usize(addr.as_usize())
        }

        fn dma_has_cache_maintenance() -> bool {
            false
        }

        fn dma_alloc_non_cacheable(
            _request: axklib::PageRequest,
        ) -> KlibResult<Box<dyn axklib::dma::NonCacheableDmaOwner>> {
            Err(KlibError::Unsupported)
        }

        fn time_busy_wait(_dur: Duration) {}

        fn time_monotonic_nanos() -> u64 {
            0
        }

        fn time_try_init_epoch_offset(_epoch_time_nanos: u64) -> bool {
            false
        }

        fn irq_set_enable(_irq: IrqId, _enabled: bool) -> KlibResult {
            Ok(())
        }

        fn irq_request_shared(_irq: IrqId, _handler: BoxedIrqHandler) -> KlibResult<IrqHandle> {
            Err(KlibError::Unsupported)
        }

        fn irq_request_shared_disabled(
            _irq: IrqId,
            _handler: BoxedIrqHandler,
        ) -> KlibResult<IrqHandle> {
            Err(KlibError::Unsupported)
        }

        fn irq_request_percpu(
            _irq: IrqId,
            _cpus: IrqCpuMask,
            _handler: ConcurrentBoxedIrqHandler,
        ) -> KlibResult<IrqHandle> {
            Err(KlibError::Unsupported)
        }

        fn irq_free(_handle: IrqHandle) -> KlibResult {
            Err(KlibError::Unsupported)
        }

        fn irq_enable(_handle: IrqHandle) -> KlibResult {
            Err(KlibError::Unsupported)
        }

        fn irq_disable(_handle: IrqHandle) -> KlibResult {
            Err(KlibError::Unsupported)
        }
    }
}
