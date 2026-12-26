//! Host lock bindings for axvirtio-common unit and integration tests.
//!
//! These tests exercise locking and blocking, not physical interrupts,
//! scheduler preemption, or priority inheritance. The final test executable
//! installs these bindings once, instead of the native kernel provider.

use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::host::bind_host_mutex;

// SAFETY: this host process does not require kernel scheduling or IRQ rules.
bind_host_mutex!(unsafe || {});

struct HostSpinOps;

use ax_sync::spin::{SpinOps, SpinRequest, SpinState, SpinStorage};

// SAFETY: this host fixture uses atomics for exclusive access and supplies
// no kernel scheduling or IRQ operations. Every success is paired with one
// Release store, using the same originating host thread's acquisition token.
#[ax_sync::impl_extern_trait]
unsafe impl SpinOps for HostSpinOps {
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

struct HostContextOps;

// SAFETY: this host fixture does not run kernel preemption or IRQ handling.
// No external CPU state is changed; every simulated enter has a paired exit.
#[ax_sync::impl_extern_trait]
unsafe impl ax_sync::context::ContextOps for HostContextOps {
    fn enter(_context: u8) -> ax_sync::context::ContextState {
        ax_sync::context::ContextState::new(0, 0)
    }

    unsafe fn exit(_context: u8, _state: ax_sync::context::ContextState) {}
}
