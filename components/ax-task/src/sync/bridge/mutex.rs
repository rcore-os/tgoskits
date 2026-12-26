//! Complete external PI-mutex transactions backed by native scheduler state.

use core::{cell::UnsafeCell, mem::MaybeUninit, panic::Location, sync::atomic::AtomicU8};

#[cfg(feature = "lockdep")]
use {
    crate::sync::lockdep::LockdepMapView, crate::sync::mutex::lockdep::LockdepAcquire,
    crate::sync::mutex::lockdep::LockdepAcquireRequest,
};

use super::lockdep::LockClass;
use crate::{
    atomic::AtomicU64,
    sync::mutex::{
        PI_MUTEX_WAIT_STORAGE_WORDS, PiMutexAlgorithm, PiMutexCoreView, destroy_pi_mutex_storage,
    },
};

/// Borrowed fixed storage for one external PI mutex.
#[derive(Clone, Copy)]
pub struct MutexStorage<'lock> {
    /// Atomic owner word used by the scheduler priority-inheritance state.
    pub owner: &'lock AtomicU64,
    /// Generation counter used to reject stale waiters and handoffs.
    pub generation: &'lock AtomicU64,
    /// Atomic waiter-state word for the mutex protocol.
    pub wait_state: &'lock AtomicU8,
    /// Inline fixed storage for scheduler-owned waiter records.
    pub wait_words: &'lock UnsafeCell<[MaybeUninit<usize>; PI_MUTEX_WAIT_STORAGE_WORDS]>,
}

impl<'lock> MutexStorage<'lock> {
    fn core(self) -> PiMutexCoreView<'lock> {
        PiMutexCoreView::from_parts(
            self.owner,
            self.generation,
            self.wait_state,
            self.wait_words,
        )
    }
}

/// Exclusive fixed storage borrowed while an external PI mutex is destroyed.
pub struct MutexStorageMut<'lock> {
    /// Exclusive reference to the atomic owner word.
    pub owner: &'lock mut AtomicU64,
    /// Exclusive reference to the waiter generation counter.
    pub generation: &'lock mut AtomicU64,
    /// Exclusive reference to the atomic waiter-state word.
    pub wait_state: &'lock mut AtomicU8,
    /// Exclusive reference to the inline waiter storage.
    pub wait_words: &'lock mut UnsafeCell<[MaybeUninit<usize>; PI_MUTEX_WAIT_STORAGE_WORDS]>,
}

/// One complete external PI-mutex acquisition request.
pub struct MutexAcquireRequest<'lock> {
    /// Borrowed inline storage for this external PI mutex.
    pub storage: MutexStorage<'lock>,
    /// Shared monotonic sequence used to assign waiter identities.
    pub next_waiter_sequence: &'lock AtomicU64,
    /// Lockdep class metadata for dependency tracking.
    pub class: LockClass<'lock>,
    /// Lock address used as the lockdep instance key.
    pub lock_addr: usize,
    /// Lockdep subclass index for this acquisition.
    pub subclass: u32,
    /// Caller location attributed to this acquisition in diagnostics.
    pub caller: &'static Location<'static>,
}

/// Acquires an external PI mutex through the native Linux-RT-style blocking path.
pub fn mutex_acquire(request: MutexAcquireRequest<'_>) {
    let lockdep = prepare_lockdep(&request, false);
    let algorithm = PiMutexAlgorithm::new(request.storage.core(), request.next_waiter_sequence);
    algorithm.lock_pi();
    finish_lockdep(lockdep, true);
}

/// Tries to acquire an external PI mutex without blocking.
pub fn mutex_try_acquire(request: MutexAcquireRequest<'_>) -> bool {
    let lockdep = prepare_lockdep(&request, true);
    let algorithm = PiMutexAlgorithm::new(request.storage.core(), request.next_waiter_sequence);
    let acquired = algorithm.try_lock_pi();
    finish_lockdep(lockdep, acquired);
    acquired
}

/// Releases an external PI mutex and completes any scheduler-owned handoff.
pub fn mutex_release(storage: MutexStorage<'_>, lock_addr: usize) {
    release_lockdep(lock_addr);
    unsafe {
        // SAFETY: the external raw-mutex guard proves current owns this lock
        // through the complete scheduler handoff transaction.
        PiMutexAlgorithm::unlock_core(storage.core());
    }
}

/// Releases one deliberately leaked external PI-mutex guard.
pub fn mutex_force_release(storage: MutexStorage<'_>, lock_addr: usize) {
    mutex_release(storage, lock_addr);
}

/// Returns whether the current task owns an external PI mutex.
pub fn mutex_is_owned_by_current(storage: MutexStorage<'_>) -> bool {
    PiMutexAlgorithm::core_is_owned_by_current(storage.core())
}

/// Returns whether an external PI mutex has an owner or pending handoff.
pub fn mutex_is_locked(storage: MutexStorage<'_>) -> bool {
    PiMutexAlgorithm::core_is_locked(storage.core())
}

/// Destroys scheduler-owned inline waiter state after the wrapper is unique.
pub fn mutex_destroy(storage: MutexStorageMut<'_>) {
    destroy_pi_mutex_storage(
        storage.owner,
        storage.generation,
        storage.wait_state,
        storage.wait_words,
    );
}

#[cfg(feature = "lockdep")]
fn prepare_lockdep<'lock>(
    request: &MutexAcquireRequest<'lock>,
    is_try: bool,
) -> LockdepAcquire<'lock> {
    LockdepAcquire::prepare_view(LockdepAcquireRequest {
        map: LockdepMapView::new(request.class.class_id, request.class.class_key),
        addr: request.lock_addr,
        subclass: request.subclass,
        is_try,
        caller: request.caller,
    })
}

#[cfg(not(feature = "lockdep"))]
#[derive(Clone, Copy)]
struct LockdepAcquire;

#[cfg(not(feature = "lockdep"))]
fn prepare_lockdep(request: &MutexAcquireRequest<'_>, is_try: bool) -> LockdepAcquire {
    let _ = (request, is_try);
    LockdepAcquire
}

fn finish_lockdep(lockdep: LockdepAcquire, acquired: bool) {
    #[cfg(feature = "lockdep")]
    lockdep.finish(acquired);

    #[cfg(not(feature = "lockdep"))]
    let _ = (lockdep, acquired);
}

fn release_lockdep(lock_addr: usize) {
    #[cfg(feature = "lockdep")]
    crate::sync::mutex::lockdep::release_external(lock_addr);

    #[cfg(not(feature = "lockdep"))]
    let _ = lock_addr;
}
