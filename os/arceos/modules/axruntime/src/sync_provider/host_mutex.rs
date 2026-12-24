//! Blocking mutex adapter for host component tests.
//!
//! The portable lock calls its normal MutexOps boundary. A host process uses
//! real std blocking and has no scheduler-owned PI state. Native kernel builds
//! select RuntimeMutexOps; this adapter does not model task scheduling or PI.

use core::panic::Location;
use std::sync::{Condvar, Mutex};

#[cfg(not(target_has_atomic = "64"))]
use ax_atomic::AtomicExt;
use ax_atomic::{AtomicU64, Ordering};
use ax_sync::interface::{LockMetadata, MutexStorage};

// The first lock may be taken inside an allocation failure probe. Ownership
// lives in the mutex itself. No lock registry or per-thread set is needed.
static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

std::thread_local! {
    static OWNER: u64 = NEXT_OWNER
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .expect("host thread identity space exhausted");
}

// Only the sleep and notification protocol is shared. Each storage has
// its own predicate, so unrelated mutexes can never grant one another access.
static WAIT_GATE: Mutex<()> = Mutex::new(());
static AVAILABLE: Condvar = Condvar::new();

fn try_acquire(storage: &MutexStorage, owner: u64) -> bool {
    storage
        .owner_word()
        .compare_exchange(0, owner, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

fn release(storage: &MutexStorage) {
    // Serialize publication with the waiter's final check and atomic park.
    // Wake all because the wait set can contain unrelated mutexes.
    let gate = WAIT_GATE.lock().unwrap_or_else(|error| error.into_inner());
    let owner = OWNER.with(|id| *id);
    let released =
        storage
            .owner_word()
            .compare_exchange(owner, 0, Ordering::Release, Ordering::Relaxed);
    drop(gate);
    assert!(released.is_ok(), "host mutex released by a non-owner");
    AVAILABLE.notify_all();
}

struct HostMutexOps;

#[ax_crate_interface::impl_interface]
impl ax_sync::interface::MutexOps for HostMutexOps {
    fn acquire(
        storage: &MutexStorage,
        _next_waiter_sequence: &AtomicU64,
        _metadata: &LockMetadata,
        _lock_addr: usize,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) {
        let owner = OWNER.with(|id| *id);
        if try_acquire(storage, owner) {
            return;
        }
        assert_ne!(
            storage.owner_word().load(Ordering::Relaxed),
            owner,
            "host mutex recursive acquisition"
        );
        let mut gate = WAIT_GATE.lock().unwrap_or_else(|error| error.into_inner());
        while !try_acquire(storage, owner) {
            gate = AVAILABLE
                .wait(gate)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    fn try_acquire(
        storage: &MutexStorage,
        _next_waiter_sequence: &AtomicU64,
        _metadata: &LockMetadata,
        _lock_addr: usize,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) -> bool {
        try_acquire(storage, OWNER.with(|id| *id))
    }

    fn release(storage: &MutexStorage, _lock_addr: usize) {
        release(storage);
    }
    fn force_release(storage: &MutexStorage, _lock_addr: usize) {
        release(storage);
    }
    fn is_owned_by_current(storage: &MutexStorage) -> bool {
        storage.owner_word().load(Ordering::Acquire) == OWNER.with(|id| *id)
    }
    fn is_locked(storage: &MutexStorage) -> bool {
        storage.owner_word().load(Ordering::Acquire) != 0
    }
    fn destroy(storage: &mut MutexStorage) {
        debug_assert_eq!(*storage.parts_mut().owner_word.get_mut(), 0);
    }
}
