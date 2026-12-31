//! Native PI lifecycle, ownership and scheduler request translation.

use ax_sync::{
    impl_extern_trait,
    mutex::{MutexOps, MutexOwnerOps, MutexRequest, MutexState, MutexStorage},
};
use ax_task::runtime::sync as native;

const _: () = MutexStorage::check_layout::<native::MutexStorage>();

struct RuntimeMutex;

// SAFETY: all ownership, handoff and waiter state stays in the native PI
// algorithm. Its successful acquisition owns the original storage and lockdep
// identity until the paired scheduler release.
#[impl_extern_trait]
unsafe impl MutexOps for RuntimeMutex {
    fn init(_: &mut MutexStorage) {}

    fn lock(req: MutexRequest<'_>) -> MutexState {
        // SAFETY: the request borrows this runtime's native PI fields and
        // matching static class metadata from the ax-sync mutex.
        unsafe { native::mutex_acquire(native_request(&req)) };
        MutexState::new(req.lock_addr())
    }

    fn try_lock(req: MutexRequest<'_>) -> Option<MutexState> {
        // SAFETY: as in lock, both storage and metadata belong to this mutex.
        unsafe { native::mutex_try_acquire(native_request(&req)) }
            .then(|| MutexState::new(req.lock_addr()))
    }

    unsafe fn unlock(storage: &MutexStorage, state: MutexState) {
        // SAFETY: this provider always installs the acquisition's original address.
        let lock_addr = unsafe { state.take::<usize>() };
        // SAFETY: the consumed token proves current owns this same acquisition.
        unsafe { native::mutex_release(native_storage(storage), lock_addr) };
    }

    fn is_locked(storage: &MutexStorage) -> bool {
        native::mutex_is_locked(native_storage(storage))
    }

    fn destroy(storage: &mut MutexStorage) {
        // SAFETY: this provider always uses the same zero-initialized PI
        // storage. The wrapper's final exclusive borrow drops its core once,
        // which releases any initialized waiter tree even after a leaked guard.
        unsafe { storage.destroy_zeroed_backend::<native::MutexStorage>() };
    }
}

// SAFETY: both methods use the same native owner word and scheduler state as
// RuntimeMutex, including its diagnostics and priority inheritance path.
#[impl_extern_trait]
unsafe impl MutexOwnerOps for RuntimeMutex {
    fn is_owned_by_current(storage: &MutexStorage) -> bool {
        native::mutex_is_owned_by_current(native_storage(storage))
    }

    unsafe fn force_unlock(storage: &MutexStorage, lock_addr: usize) {
        // SAFETY: the caller owns the forgotten native acquisition identified
        // by lock_addr and has ended all accesses through its former guard.
        unsafe { native::mutex_force_release(native_storage(storage), lock_addr) };
    }
}

fn native_request<'a>(req: &MutexRequest<'a>) -> native::MutexAcquireRequest<'a> {
    native::MutexAcquireRequest {
        storage: native_storage(req.storage()),
        class: native::LockClass {
            class_id: req.metadata().class_id(),
            class_key: req.metadata().class_key(),
        },
        lock_addr: req.lock_addr(),
        subclass: req.subclass(),
        caller: req.caller(),
    }
}

fn native_storage(storage: &MutexStorage) -> &native::MutexStorage {
    // SAFETY: ax-task defines all-zero as the unlocked state with no waiters.
    // This binding never installs another backend, and all PI access uses this
    // same type up to the exclusive destroy callback.
    unsafe { storage.zeroed_backend::<native::MutexStorage>() }
}
