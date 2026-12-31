//! Complete external PI-mutex transactions backed by native scheduler state.

use core::panic::Location;

#[cfg(feature = "lockdep")]
use {
    crate::sync::lockdep::LockdepMapView, crate::sync::mutex::lockdep::LockdepAcquire,
    crate::sync::mutex::lockdep::LockdepAcquireRequest,
};

use super::{Cleanup, lockdep::LockClass};
pub use crate::sync::mutex::MutexStorage;

/// One complete external PI-mutex acquisition request.
pub struct MutexAcquireRequest<'lock> {
    /// Borrowed inline storage for this external PI mutex.
    pub storage: &'lock MutexStorage,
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
    request.storage.algorithm().lock_pi();
    finish_acquire(request.storage, lockdep, true);
}

/// Tries to acquire an external PI mutex without blocking.
///
/// # Safety
/// The request must refer to one native PI mutex and its matching static
/// lock-class metadata, as required by [`mutex_acquire`].
pub unsafe fn mutex_try_acquire(request: MutexAcquireRequest<'_>) -> bool {
    let lockdep = prepare_lockdep(&request, true);
    let acquired = request.storage.algorithm().try_lock_pi();
    finish_acquire(request.storage, lockdep, acquired);
    acquired
}

/// Releases an external PI mutex and completes any scheduler-owned handoff.
///
/// # Safety
/// The current task owns the native mutex and its matching diagnostic
/// acquisition at `lock_addr`. Access through the guard has already ended.
pub unsafe fn mutex_release(storage: &MutexStorage, lock_addr: usize) {
    let _release = Cleanup::new(|| {
        // SAFETY: the current task retains authority through the complete
        // native PI unlock or handoff, even if diagnostics unwind.
        unsafe { storage.algorithm().unlock_pi() };
    });
    release_lockdep(lock_addr);
}

/// Releases one deliberately leaked external PI-mutex guard.
///
/// # Safety
/// The current task owns the forgotten guard and no references from it
/// remain live. `lock_addr` identifies its original diagnostic registration.
pub unsafe fn mutex_force_release(storage: &MutexStorage, lock_addr: usize) {
    // SAFETY: the forgotten guard gives the caller the same release authority.
    unsafe { mutex_release(storage, lock_addr) };
}

/// Returns whether the current task owns an external PI mutex.
pub fn mutex_is_owned_by_current(storage: &MutexStorage) -> bool {
    storage.algorithm().is_owned_by_current()
}

/// Returns whether an external PI mutex has an owner or pending handoff.
pub fn mutex_is_locked(storage: &MutexStorage) -> bool {
    storage.algorithm().is_locked()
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

fn finish_acquire(storage: &MutexStorage, lockdep: LockdepAcquire, acquired: bool) {
    let rollback = acquired.then(|| {
        Cleanup::new(move || {
            // SAFETY: only a successful native acquisition arms this action.
            // Lockdep validates before pushing a held record. Use the physical
            // PI unlock path, not a diagnostic pop of an uncommitted record.
            unsafe { storage.algorithm().unlock_pi() };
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
