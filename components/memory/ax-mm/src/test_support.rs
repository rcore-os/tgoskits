//! Host lock operations for this crate's unit-test binary.
//!
//! The fixture supplies only atomic mutual exclusion. It does not model kernel
//! IRQ masking, preemption or lockdep state.

use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::spin::{SpinOps, SpinRequest, SpinState, SpinStorage};

struct HostSpinOps;

// SAFETY: the host fixture uses an atomic word for exclusive access and does
// not modify execution-context state. Every acquired lock is released by the
// corresponding unit token.
#[ax_sync::impl_extern_trait]
unsafe impl SpinOps for HostSpinOps {
    fn init(_: &mut SpinStorage) {}

    fn lock(request: SpinRequest<'_>) -> SpinState {
        while !try_host_spin(request.storage()) {
            core::hint::spin_loop();
        }
        host_spin_state()
    }

    fn try_lock(request: SpinRequest<'_>) -> Option<SpinState> {
        try_host_spin(request.storage()).then(host_spin_state)
    }

    unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
        release_host_spin(storage, state);
    }

    fn is_locked(storage: &SpinStorage) -> bool {
        host_spin_word(storage).load(Ordering::Acquire)
    }

    fn destroy(_: &mut SpinStorage) {}
}

// SAFETY: this fixture does not run kernel preemption or IRQ handling. It
// leaves the host execution context unchanged and returns a matching state.
#[ax_sync::impl_extern_trait]
unsafe impl ax_sync::context::ContextOps for HostSpinOps {
    fn enter(_context: u8) -> ax_sync::context::ContextState {
        ax_sync::context::ContextState::new(0, 0)
    }

    unsafe fn exit(_context: u8, _state: ax_sync::context::ContextState) {}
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

fn host_spin_state() -> SpinState {
    SpinState::new(())
}

fn release_host_spin(storage: &SpinStorage, state: SpinState) {
    // SAFETY: this provider always returns a unit token.
    unsafe { state.take::<()>() };
    host_spin_word(storage).store(false, Ordering::Release);
}
