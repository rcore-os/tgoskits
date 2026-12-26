//! Host-test `ax_sync` lock provider for this crate's own unit tests.
//!
//! Production links the x86 vLAPIC against the native ArceOS scheduler
//! provider through `ax_sync`'s portable `ContextOps`/`SpinOps`/`MutexOps`
//! interfaces. Host unit tests cannot use that provider, so this fixture
//! implements the same external interfaces: short IRQ-safe spin state with host
//! atomics and the sleepable mutex with real `std` blocking + condvar.
//!
//! It validates only the non-hardware part of the contract: mutual exclusion,
//! the acquisition context the production lock requests, balanced guard
//! release, and blocking mutual exclusion for the sleepable mutex. Physical
//! local-IRQ save/restore is a native-runtime property and is deliberately not
//! claimed here.

extern crate std;

use core::sync::atomic::{AtomicBool, Ordering};
use std::cell::Cell;

use ax_sync::{context::ContextState, host::bind_host_mutex};

/// Sentinel recorded before the first acquisition on a host test thread.
pub(crate) const NO_ACQUIRE: u8 = u8::MAX;

std::thread_local! {
    static LAST_ACQUIRE: Cell<u8> = const { Cell::new(NO_ACQUIRE) };
    static LAST_ACQUIRE_STATE: Cell<Option<ContextState>> = const { Cell::new(None) };
    static LAST_RELEASE_STATE: Cell<Option<ContextState>> = const { Cell::new(None) };
    static ACQUIRES: Cell<usize> = const { Cell::new(0) };
    static RELEASES: Cell<usize> = const { Cell::new(0) };
}

/// Acquisition context requested by the most recent acquisition on this thread.
pub(crate) fn last_acquire_context() -> u8 {
    LAST_ACQUIRE.with(|slot| slot.get())
}

/// Opaque context the most recent acquisition on this thread returned, which a
/// matching guard release must hand back unchanged.
pub(crate) fn last_acquire_state() -> Option<ContextState> {
    LAST_ACQUIRE_STATE.with(|slot| slot.get())
}

/// Context the most recent release on this thread received from its guard.
pub(crate) fn last_release_state() -> Option<ContextState> {
    LAST_RELEASE_STATE.with(|slot| slot.get())
}

/// Number of spin acquisitions observed on this thread.
pub(crate) fn acquire_count() -> usize {
    ACQUIRES.with(|slot| slot.get())
}

/// Number of spin releases observed on this thread.
pub(crate) fn release_count() -> usize {
    RELEASES.with(|slot| slot.get())
}

struct TestContextOps;

// SAFETY: this host fixture does not run kernel preemption or IRQ handling.
// No external CPU state is changed; every simulated enter has a paired exit.
#[ax_sync::impl_extern_trait]
unsafe impl ax_sync::context::ContextOps for TestContextOps {
    fn enter(_context: u8) -> ax_sync::context::ContextState {
        ax_sync::context::ContextState::new(0, 0)
    }

    unsafe fn exit(_context: u8, _state: ax_sync::context::ContextState) {}
}

struct TestSpinOps;

use ax_sync::spin::{SpinOps, SpinPolicy, SpinRequest, SpinState, SpinStorage};

// SAFETY: this host fixture uses atomics for exclusive access and supplies
// no kernel scheduling or IRQ operations. Every success is paired with one
// Release store, using the same originating host thread's acquisition token.
#[ax_sync::impl_extern_trait]
unsafe impl SpinOps for TestSpinOps {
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

fn host_spin_state(req: &SpinRequest<'_>) -> SpinState {
    let context = match req.policy() {
        SpinPolicy::Raw => ax_sync::context::CONTEXT_RAW,
        SpinPolicy::Preempt => ax_sync::context::CONTEXT_PREEMPT,
        SpinPolicy::IrqSave => ax_sync::context::CONTEXT_PREEMPT_IRQSAVE,
    };
    LAST_ACQUIRE.with(|slot| slot.set(context));
    let state = ContextState::new(0x5a5a, 0xa5a5);
    LAST_ACQUIRE_STATE.with(|slot| slot.set(Some(state)));
    ACQUIRES.with(|slot| slot.set(slot.get() + 1));
    SpinState::new(state)
}

fn release_host_spin(storage: &SpinStorage, state: SpinState) {
    // SAFETY: this provider always returns its simulated restore token.
    let context = unsafe { state.take::<ContextState>() };
    LAST_RELEASE_STATE.with(|slot| slot.set(Some(context)));
    host_spin_word(storage).store(false, Ordering::Release);
    RELEASES.with(|slot| slot.set(slot.get() + 1));
}

// SAFETY: this host process does not require kernel scheduling or IRQ rules.
bind_host_mutex!(unsafe || {});
