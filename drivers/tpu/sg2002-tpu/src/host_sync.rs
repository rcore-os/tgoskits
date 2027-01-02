//! Provider for the standalone ION/TPU test binary, not a kernel backend.
//! These tests exercise mutual exclusion, not interrupts or scheduling.

use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::{
    context::{ContextOps, ContextState},
    spin::{SpinOps, SpinRequest, SpinState, SpinStorage},
};

struct Host;

// SAFETY: Each storage has a distinct native flag. Every successful acquire
// pairs with one release of that flag on the caller's thread.
#[ax_sync::impl_extern_trait]
unsafe impl SpinOps for Host {
    fn init(_: &mut SpinStorage) {}

    fn lock(req: SpinRequest<'_>) -> SpinState {
        while !acquire(req.storage()) {
            core::hint::spin_loop();
        }
        SpinState::new(())
    }

    fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
        acquire(req.storage()).then(|| SpinState::new(()))
    }

    unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
        // SAFETY: Both acquisition paths above return only unit tokens.
        unsafe { state.take::<()>() };
        flag(storage).store(false, Ordering::Release);
    }

    fn is_locked(storage: &SpinStorage) -> bool {
        flag(storage).load(Ordering::Acquire)
    }

    fn destroy(_: &mut SpinStorage) {}
}

fn acquire(storage: &SpinStorage) -> bool {
    flag(storage)
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

fn flag(storage: &SpinStorage) -> &AtomicBool {
    // SAFETY: This test provider exclusively uses the native flag.
    unsafe { storage.native() }
}

// SAFETY: No kernel IRQ or preemption state exists in this host process.
#[ax_sync::impl_extern_trait]
unsafe impl ContextOps for Host {
    fn enter(_: u8) -> ContextState {
        ContextState::new(0, 0)
    }

    unsafe fn exit(_: u8, _: ContextState) {}
}
