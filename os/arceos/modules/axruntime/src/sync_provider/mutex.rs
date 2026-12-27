//! Native PI lifecycle, ownership and scheduler request translation.

use ax_sync::{
    impl_extern_trait,
    mutex::{
        MutexOps, MutexOwnerOps, MutexRequest, MutexState, MutexStorage, NativeMutexStorage,
        PI_MUTEX_WAIT_STORAGE_WORDS,
    },
};
use ax_task::runtime::sync as native;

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
        // SAFETY: these fields are uniquely borrowed from one native PI
        // backing object, and only its PI algorithm writes the waiter state.
        unsafe {
            let storage = storage.native_mut();
            native::mutex_destroy(native::MutexStorageMut {
                owner: &mut storage.owner_word,
                generation: &mut storage.generation,
                wait_state: &mut storage.wait_state,
                wait_words: &mut storage.wait_storage,
            });
        }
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

// Check the waiter-buffer capacity where the two physical layouts meet.
const _: () = assert!(PI_MUTEX_WAIT_STORAGE_WORDS == native::PI_MUTEX_WAIT_STORAGE_WORDS);

fn native_request<'a>(req: &MutexRequest<'a>) -> native::MutexAcquireRequest<'a> {
    native::MutexAcquireRequest {
        storage: native_storage(req.storage()),
        // SAFETY: this provider always uses the native PI representation.
        next_waiter_sequence: &unsafe { req.storage().native() }.next_waiter_sequence,
        class: native::LockClass {
            class_id: req.metadata().class_id(),
            class_key: req.metadata().class_key(),
        },
        lock_addr: req.lock_addr(),
        subclass: req.subclass(),
        caller: req.caller(),
    }
}

fn native_storage(storage: &MutexStorage) -> native::MutexStorage<'_> {
    // SAFETY: the native PI provider never installs an erased backend.
    let NativeMutexStorage {
        owner_word,
        generation,
        wait_state,
        wait_storage,
        ..
    } = unsafe { storage.native() };
    native::MutexStorage {
        owner: owner_word,
        generation,
        wait_state,
        wait_words: wait_storage,
    }
}
