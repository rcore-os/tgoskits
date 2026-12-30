//! Host synchronization fixture for `ax-mm`'s address-space model tests.

use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::{
    context::{ContextOps, ContextState},
    spin::{SpinOps, SpinRequest, SpinState, SpinStorage},
};

struct HostSyncOps;

// SAFETY: the atomics provide Acquire/Release exclusive ownership and the
// fixture has no scheduler or IRQ execution state to restore.
#[ax_sync::impl_extern_trait]
unsafe impl SpinOps for HostSyncOps {
    fn init(_storage: &mut SpinStorage) {}

    fn lock(req: SpinRequest<'_>) -> SpinState {
        while !try_spin(req.storage()) {
            core::hint::spin_loop();
        }
        SpinState::new(())
    }

    fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
        try_spin(req.storage()).then(|| SpinState::new(()))
    }

    unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
        // SAFETY: this fixture always returns the unit token installed above.
        unsafe { state.take::<()>() };
        spin_word(storage).store(false, Ordering::Release);
    }

    fn is_locked(storage: &SpinStorage) -> bool {
        spin_word(storage).load(Ordering::Acquire)
    }

    fn destroy(_storage: &mut SpinStorage) {}
}

fn spin_word(storage: &SpinStorage) -> &AtomicBool {
    // SAFETY: the spin backend always uses its const-ready atomic storage.
    unsafe { storage.native() }
}

fn try_spin(storage: &SpinStorage) -> bool {
    spin_word(storage)
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

// SAFETY: no kernel preemption or interrupt state exists in host tests.
#[ax_sync::impl_extern_trait]
unsafe impl ContextOps for HostSyncOps {
    fn enter(_context: u8) -> ContextState {
        ContextState::new(0, 0)
    }

    unsafe fn exit(_context: u8, _state: ContextState) {}
}
