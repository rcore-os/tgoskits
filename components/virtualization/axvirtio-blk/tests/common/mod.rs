//! Host lock bindings for axvirtio-blk unit and integration tests.
//!
//! These tests exercise locking and blocking, not physical interrupts,
//! scheduler preemption, or priority inheritance. The final test executable
//! installs these bindings once, instead of the native kernel provider.

use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::{
    host::bind_host_mutex,
    spin::{SpinOps, SpinRequest, SpinState, SpinStorage},
};

std::thread_local! {
    pub(crate) static NEXT_WAIT: std::cell::Cell<Option<(std::thread::Thread, std::sync::Arc<AtomicBool>)>> = const { std::cell::Cell::new(None) };
}

// SAFETY: this host process does not require kernel scheduling or IRQ rules.
// The one-shot callback only publishes the contention event and unparks
// the observer. It never waits or re-enters the host mutex provider.
bind_host_mutex!(unsafe || {
    if let Some((observer, waiting)) = NEXT_WAIT.take() {
        waiting.store(true, Ordering::Release);
        observer.unpark();
    }
});

struct HostSpinOps;

// SAFETY: the VirtIO PCI interrupt coordinator uses the const-ready atomic
// word in this hosted fixture. Acquire/Release pair exclusive access, and
// each successful attempt creates one token without changing kernel context.
#[ax_sync::impl_extern_trait]
unsafe impl SpinOps for HostSpinOps {
    fn init(_: &mut SpinStorage) {}

    fn lock(req: SpinRequest<'_>) -> SpinState {
        while !try_host_spin(req.storage()) {
            core::hint::spin_loop();
        }
        SpinState::new(())
    }

    fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
        try_host_spin(req.storage()).then(|| SpinState::new(()))
    }

    unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
        // SAFETY: this provider returns a unit token from each successful
        // acquisition, and the caller supplies the token for this storage.
        unsafe { state.take::<()>() };
        host_spin_word(storage).store(false, Ordering::Release);
    }

    fn is_locked(storage: &SpinStorage) -> bool {
        host_spin_word(storage).load(Ordering::Acquire)
    }

    fn destroy(_: &mut SpinStorage) {}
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

fn try_host_spin(storage: &SpinStorage) -> bool {
    host_spin_word(storage)
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

fn host_spin_word(storage: &SpinStorage) -> &AtomicBool {
    // SAFETY: this binding uses the native atomic from construction and
    // never replaces it with an erased backend.
    unsafe { storage.native() }
}
