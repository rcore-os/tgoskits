//! Host mutual exclusion for unit tests of platform data structures.

use core::{
    cell::Cell,
    hint::spin_loop,
    panic::Location,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_sync::interface::{AcquireResult, ContextState, LockMetadata, SpinOps};

std::thread_local! {
    static LAST_ACQUIRE_CONTEXT: Cell<Option<u8>> = const { Cell::new(None) };
}

pub(crate) fn last_acquire_context() -> Option<u8> {
    LAST_ACQUIRE_CONTEXT.get()
}

struct HostSpinOps;

#[ax_crate_interface::impl_interface]
impl SpinOps for HostSpinOps {
    fn acquire(
        locked: &AtomicBool,
        _metadata: &LockMetadata,
        _lock_addr: usize,
        context: u8,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) -> ContextState {
        while locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }
        LAST_ACQUIRE_CONTEXT.set(Some(context));
        ContextState::new(0, 0)
    }

    fn try_acquire(
        locked: &AtomicBool,
        _metadata: &LockMetadata,
        _lock_addr: usize,
        context: u8,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) -> AcquireResult {
        let acquired = locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok();
        if acquired {
            LAST_ACQUIRE_CONTEXT.set(Some(context));
        }
        AcquireResult::new(acquired, ContextState::new(0, 0))
    }

    fn release(locked: &AtomicBool, _lock_addr: usize, _context: u8, _state: ContextState) {
        locked.store(false, Ordering::Release);
    }

    fn force_release(locked: &AtomicBool, _lock_addr: usize, _context: u8) {
        locked.store(false, Ordering::Release);
    }

    fn is_locked(locked: &AtomicBool) -> bool {
        locked.load(Ordering::Acquire)
    }
}
