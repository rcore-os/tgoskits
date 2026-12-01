//! Host synchronization provider for the unit and integration test binaries.

use core::{
    panic::Location,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::{
    collections::BTreeMap,
    sync::{Condvar, Mutex},
    thread::{self, ThreadId},
};

use ax_sync::interface::{AcquireResult, ContextState, LockMetadata, MutexStorage};

struct HostSpinOps;

#[ax_crate_interface::impl_interface]
impl ax_sync::interface::SpinOps for HostSpinOps {
    fn acquire(
        locked: &AtomicBool,
        _metadata: &LockMetadata,
        _lock_addr: usize,
        _context: u8,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) -> ContextState {
        while locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        ContextState::new(0, 0)
    }

    fn try_acquire(
        locked: &AtomicBool,
        _metadata: &LockMetadata,
        _lock_addr: usize,
        _context: u8,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) -> AcquireResult {
        AcquireResult::new(
            locked
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok(),
            ContextState::new(0, 0),
        )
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

// The mutex borrow keeps the storage at a stable address while an owner or
// waiter is present. Released locks leave no entries behind.
static OWNERS: Mutex<BTreeMap<usize, ThreadId>> = Mutex::new(BTreeMap::new());
static RELEASED: Condvar = Condvar::new();

struct HostMutexOps;

impl HostMutexOps {
    fn release_owner(storage: &MutexStorage) {
        let key = core::ptr::from_ref(storage).addr();
        let mut owners = OWNERS.lock().unwrap();
        assert_eq!(owners.remove(&key), Some(thread::current().id()));
        drop(owners);
        RELEASED.notify_all();
    }
}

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
        let key = core::ptr::from_ref(storage).addr();
        let current = thread::current().id();
        let mut owners = OWNERS.lock().unwrap();
        while let Some(owner) = owners.get(&key) {
            if *owner == current {
                drop(owners);
                panic!("host mutex recursive acquisition");
            }
            owners = RELEASED.wait(owners).unwrap();
        }
        owners.insert(key, current);
    }

    fn try_acquire(
        storage: &MutexStorage,
        _next_waiter_sequence: &AtomicU64,
        _metadata: &LockMetadata,
        _lock_addr: usize,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) -> bool {
        let key = core::ptr::from_ref(storage).addr();
        let mut owners = OWNERS.lock().unwrap();
        let std::collections::btree_map::Entry::Vacant(slot) = owners.entry(key) else {
            return false;
        };
        slot.insert(thread::current().id());
        true
    }

    fn release(storage: &MutexStorage, _lock_addr: usize) {
        Self::release_owner(storage);
    }

    fn force_release(storage: &MutexStorage, _lock_addr: usize) {
        Self::release_owner(storage);
    }

    fn is_owned_by_current(storage: &MutexStorage) -> bool {
        let key = core::ptr::from_ref(storage).addr();
        OWNERS.lock().unwrap().get(&key) == Some(&thread::current().id())
    }

    fn is_locked(storage: &MutexStorage) -> bool {
        let key = core::ptr::from_ref(storage).addr();
        OWNERS.lock().unwrap().contains_key(&key)
    }

    fn destroy(_storage: &mut MutexStorage) {}
}
