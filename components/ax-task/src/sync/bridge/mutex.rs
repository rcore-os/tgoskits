//! Complete external PI-mutex transactions backed by native scheduler state.

use core::{cell::UnsafeCell, mem::MaybeUninit, panic::Location, sync::atomic::AtomicU8};

#[cfg(feature = "lockdep")]
use {
    crate::sync::lockdep::LockdepMapView, crate::sync::mutex::lockdep::LockdepAcquire,
    crate::sync::mutex::lockdep::LockdepAcquireRequest,
};

use super::{Cleanup, lockdep::LockClass};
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
///
/// # Safety
/// The request must refer to one native PI mutex and its matching lock class.
/// Any non-null class key must point to a live static `Location`.
pub unsafe fn mutex_acquire(request: MutexAcquireRequest<'_>) {
    let lockdep = prepare_lockdep(&request, false);
    let algorithm = PiMutexAlgorithm::new(request.storage.core(), request.next_waiter_sequence);
    algorithm.lock_pi();
    finish_acquire(request.storage, lockdep, true);
}

/// Tries to acquire an external PI mutex without blocking.
///
/// # Safety
/// The request must refer to one native PI mutex and its matching static
/// lock-class metadata, as required by [`mutex_acquire`].
pub unsafe fn mutex_try_acquire(request: MutexAcquireRequest<'_>) -> bool {
    let lockdep = prepare_lockdep(&request, true);
    let algorithm = PiMutexAlgorithm::new(request.storage.core(), request.next_waiter_sequence);
    let acquired = algorithm.try_lock_pi();
    finish_acquire(request.storage, lockdep, acquired);
    acquired
}

/// Releases an external PI mutex and completes any scheduler-owned handoff.
///
/// # Safety
/// The current task owns the native mutex and its matching diagnostic
/// acquisition at `lock_addr`. Access through the guard has already ended.
pub unsafe fn mutex_release(storage: MutexStorage<'_>, lock_addr: usize) {
    let _release = Cleanup::new(|| {
        // SAFETY: the current task retains authority through the complete
        // native PI unlock or handoff, even if diagnostics unwind.
        unsafe { PiMutexAlgorithm::unlock_core(storage.core()) };
    });
    release_lockdep(lock_addr);
}

/// Releases one deliberately leaked external PI-mutex guard.
///
/// # Safety
/// The current task owns the forgotten guard and no references from it
/// remain live. `lock_addr` identifies its original diagnostic registration.
pub unsafe fn mutex_force_release(storage: MutexStorage<'_>, lock_addr: usize) {
    // SAFETY: the forgotten guard gives the caller the same release authority.
    unsafe { mutex_release(storage, lock_addr) };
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
///
/// # Safety
/// All fields must belong to the same native PI mutex. The waiter state and
/// inline buffer must be a matching pair maintained by the PI algorithm.
pub unsafe fn mutex_destroy(storage: MutexStorageMut<'_>) {
    destroy_pi_mutex_storage(
        storage.owner,
        storage.generation,
        storage.wait_state,
        storage.wait_words,
    );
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

fn finish_acquire(storage: MutexStorage<'_>, lockdep: LockdepAcquire, acquired: bool) {
    let rollback = acquired.then(|| {
        Cleanup::new(move || {
            // SAFETY: only a successful native acquisition arms this action.
            // Lockdep validates before pushing a held record. Use the physical
            // PI unlock path, not a diagnostic pop of an uncommitted record.
            unsafe { PiMutexAlgorithm::unlock_core(storage.core()) };
        })
    });
    #[cfg(feature = "lockdep")]
    lockdep.finish(acquired);

    #[cfg(not(feature = "lockdep"))]
    let _ = (lockdep, acquired);

    if let Some(rollback) = rollback {
        rollback.disarm();
    }
}

fn release_lockdep(lock_addr: usize) {
    #[cfg(feature = "lockdep")]
    crate::sync::mutex::lockdep::release_external(lock_addr);

    #[cfg(not(feature = "lockdep"))]
    let _ = lock_addr;
}
