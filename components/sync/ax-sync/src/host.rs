//! Explicit hosted synchronization without static provider exports.
//!
//! These types serve standalone host tools. They do not model kernel
//! scheduling, PI, IRQ masking, or preemption.

#[cfg(feature = "mutex")]
extern crate std;

#[cfg(feature = "mutex")]
pub use self::mutex::{Mutex, MutexGuard};

#[cfg(feature = "mutex")]
mod mutex {
    use super::std::sync::{
        Mutex as StdMutex, MutexGuard as StdMutexGuard, PoisonError, TryLockError,
    };

    /// Hosted, task-only, non-recursive, non-poisoning mutex.
    ///
    /// Waiting can block the current host thread. It is not IRQ safe.
    /// Acquire and release order protected data; the guard cannot be sent
    /// to a different thread for release.
    pub struct Mutex<T: ?Sized>(StdMutex<T>);

    /// Hosted acquisition guard. Drop releases on the originating thread.
    pub type MutexGuard<'a, T> = StdMutexGuard<'a, T>;

    impl<T> Mutex<T> {
        /// Constructs an already initialized host mutex.
        pub const fn new(value: T) -> Self {
            Self(StdMutex::new(value))
        }

        /// Constructs an already initialized host mutex.
        pub const fn new_initialized(value: T) -> Self {
            Self::new(value)
        }

        /// Consumes the mutex and returns the protected value.
        pub fn into_inner(self) -> T {
            self.0.into_inner().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl<T: ?Sized> Mutex<T> {
        /// Does nothing: host mutexes are ready even from const construction.
        pub fn init_backend(&mut self) {}

        /// Waits for exclusive access, possibly blocking the host thread.
        pub fn lock(&self) -> MutexGuard<'_, T> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Attempts acquisition once without waiting.
        pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
            match self.0.try_lock() {
                Ok(guard) => Some(guard),
                Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            }
        }

        /// Returns exclusive access without acquiring the lock.
        pub fn get_mut(&mut self) -> &mut T {
            self.0.get_mut().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl<T: Default> Default for Mutex<T> {
        fn default() -> Self {
            Self::new_initialized(T::default())
        }
    }
}

/// Explicitly binds a real blocking host mutex for a test binary.
///
/// The hook observes an actual contended wait and is invoked before parking.
/// It is not invoked by `try_lock`, which performs only atomic acquisition.
///
/// # Safety
/// Bind only in a hosted environment where blocking is allowed, and never
/// alongside another mutex provider. The hook must not block, acquire a lock,
/// or call back into this provider while the shared wait gate is held.
#[cfg(feature = "mutex")]
#[macro_export]
macro_rules! bind_host_mutex {
    (unsafe $on_wait:expr) => {
        const _: () = {
            use $crate::{
                host::blocking_mutex,
                mutex::{MutexOps, MutexOwnerOps, MutexRequest, MutexState, MutexStorage},
            };

            struct Provider;

            // SAFETY: the binding site uses a host scheduler; the blocking
            // engine keeps ownership in a const-ready atomic, with no retained
            // registration or backend pointers after unique destruction.
            #[$crate::impl_extern_trait]
            unsafe impl MutexOps for Provider {
                fn init(_: &mut MutexStorage) {}

                fn lock(req: MutexRequest<'_>) -> MutexState {
                    // SAFETY: this binding owns the native representation.
                    unsafe { blocking_mutex::lock(req.storage(), $on_wait) };
                    MutexState::new(())
                }

                fn try_lock(req: MutexRequest<'_>) -> Option<MutexState> {
                    // SAFETY: this binding owns the native representation.
                    unsafe { blocking_mutex::try_lock(req.storage()) }.then(|| MutexState::new(()))
                }

                unsafe fn unlock(storage: &MutexStorage, state: MutexState) {
                    // SAFETY: both successful paths install a unit token, and
                    // release is paired with the original owning host thread.
                    unsafe {
                        state.take::<()>();
                        blocking_mutex::unlock(storage);
                    }
                }

                fn is_locked(storage: &MutexStorage) -> bool {
                    // SAFETY: this binding always uses the native owner word.
                    unsafe { blocking_mutex::is_locked(storage) }
                }

                fn destroy(_: &mut MutexStorage) {}
            }

            // SAFETY: the extension uses the same owner word and checks the
            // actual current host thread for both ownership and release.
            #[$crate::impl_extern_trait]
            unsafe impl MutexOwnerOps for Provider {
                fn is_owned_by_current(storage: &MutexStorage) -> bool {
                    // SAFETY: this binding always uses the native owner word.
                    unsafe { blocking_mutex::is_owned_by_current(storage) }
                }

                unsafe fn force_unlock(storage: &MutexStorage, _: usize) {
                    // SAFETY: the caller owns exactly one forgotten acquisition.
                    unsafe { blocking_mutex::unlock(storage) };
                }
            }
        };
    };
}

#[cfg(feature = "mutex")]
pub use bind_host_mutex;

#[cfg(feature = "mutex")]
#[doc(hidden)]
pub mod blocking_mutex {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::std::{
        self,
        sync::{Condvar, Mutex, PoisonError},
    };
    use crate::mutex::MutexStorage;

    // A single gate closes the race between the last predicate check and
    // parking. The owner word is stored inline, so a forgotten guard leaves no
    // address registry or dangling pointer and moving a unique object is safe.
    static WAIT_GATE: Mutex<()> = Mutex::new(());
    static AVAILABLE: Condvar = Condvar::new();
    static NEXT_OWNER: AtomicUsize = AtomicUsize::new(1);

    std::thread_local! {
        static OWNER: usize = NEXT_OWNER
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("host thread identity space exhausted");
    }

    /// Acquires with a genuine host wait if contended.
    ///
    /// # Safety
    /// This storage must use the host atomic representation; the hook must
    /// not block, lock, or re-enter this provider under the wait gate.
    pub unsafe fn lock(storage: &MutexStorage, on_wait: impl FnOnce()) {
        // SAFETY: this storage is bound to the host atomic representation.
        let word = unsafe { owner_word(storage) };
        let owner = OWNER.with(|id| *id);
        if claim(word, owner) {
            return;
        }
        assert_ne!(
            word.load(Ordering::Relaxed),
            owner,
            "host mutex recursive acquisition"
        );
        let mut gate = WAIT_GATE.lock().unwrap_or_else(PoisonError::into_inner);
        let mut on_wait = Some(on_wait);
        while !claim(word, owner) {
            if let Some(notify) = on_wait.take() {
                notify();
            }
            gate = AVAILABLE.wait(gate).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Tries the host owner word once, without consulting the wait gate.
    ///
    /// # Safety
    /// This storage must use the host atomic representation.
    pub unsafe fn try_lock(storage: &MutexStorage) -> bool {
        // SAFETY: this storage is bound to the host atomic representation.
        claim(unsafe { owner_word(storage) }, OWNER.with(|id| *id))
    }

    /// Releases the owner and wakes waiters to recheck their own predicates.
    ///
    /// # Safety
    /// The storage must use the host atomic representation and the current
    /// thread must own the corresponding acquisition.
    pub unsafe fn unlock(storage: &MutexStorage) {
        let gate = WAIT_GATE.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: this storage is bound to the host atomic representation.
        let word = unsafe { owner_word(storage) };
        let released = word.compare_exchange(
            OWNER.with(|id| *id),
            0,
            Ordering::Release,
            Ordering::Relaxed,
        );
        drop(gate);
        assert!(released.is_ok(), "host mutex released by a non-owner");
        AVAILABLE.notify_all();
    }

    /// Reports whether the host owner word currently appears occupied.
    ///
    /// # Safety
    /// This storage must use the host atomic representation.
    pub unsafe fn is_locked(storage: &MutexStorage) -> bool {
        // SAFETY: this storage is bound to the host atomic representation.
        unsafe { owner_word(storage) }.load(Ordering::Acquire) != 0
    }

    /// Reports whether the current thread owns the host mutex.
    ///
    /// # Safety
    /// This storage must use the host atomic representation.
    pub unsafe fn is_owned_by_current(storage: &MutexStorage) -> bool {
        // SAFETY: this storage is bound to the host atomic representation.
        unsafe { owner_word(storage) }.load(Ordering::Acquire) == OWNER.with(|id| *id)
    }

    fn claim(word: &AtomicUsize, owner: usize) -> bool {
        word.compare_exchange(0, owner, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    unsafe fn owner_word(storage: &MutexStorage) -> &AtomicUsize {
        // SAFETY: the host binding exclusively uses one AtomicUsize. Zero
        // means unlocked and checked allocation never recycles an owner ID.
        unsafe { storage.zeroed_backend::<AtomicUsize>() }
    }
}
