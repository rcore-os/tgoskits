//! Bidirectional interoperation with `lock_api` 0.5.
//!
//! Binding macros install only the named lock family. They do not choose a
//! backend, bind context hooks, or manufacture raw or ownership operations.
//! A lock bound this way must be initialized before it is shared.

#[cfg(any(feature = "mutex", feature = "spin"))]
pub use ::lock_api::RawMutex;
#[cfg(feature = "rwlock")]
pub use ::lock_api::RawRwLock;

/// Binds one `lock_api` 0.5 `RawMutex` implementation as the mutex backend.
///
/// ```
/// use core::sync::atomic::{AtomicBool, Ordering};
/// use ax_sync::{lock_api::{RawMutex, bind_mutex}, Mutex};
///
/// struct BoardRawMutex(AtomicBool);
///
/// // SAFETY: the atomic flag gives exclusive Acquire/Release ownership;
/// // unlock is passed exactly the state associated with that acquisition.
/// unsafe impl RawMutex for BoardRawMutex {
///     const INIT: Self = Self(AtomicBool::new(false));
///     type Guard = ();
///
///     fn lock(&self) {
///         while self.try_lock().is_none() {
///             core::hint::spin_loop();
///         }
///     }
///
///     fn try_lock(&self) -> Option<Self::Guard> {
///         self.0.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
///             .ok().map(|_| ())
///     }
///
///     unsafe fn unlock(&self, (): Self::Guard) {
///         self.0.store(false, Ordering::Release);
///     }
///
///     fn is_locked(&self) -> bool {
///         self.0.load(Ordering::Relaxed)
///     }
/// }
///
/// // SAFETY: this example has no interrupt entry or recursive acquisition,
/// // and its one caller does not block while holding the guard.
/// bind_mutex!(unsafe BoardRawMutex);
///
/// let lock = Mutex::new_initialized(42);
/// assert_eq!(*lock.lock(), 42);
/// ```
///
/// # Safety
/// Use `unsafe Type` only after reviewing every call site and critical section.
/// The provider owns any preemption or IRQ state; the mutex wrapper does\n/// not add another context scope.
/// Check allocator and callback blocking, lock order, interrupt re-entry,
/// holder progress including on one CPU, and maximum time spent with IRQs
/// disabled. Nested context scopes must restore their own state inside-out.
/// The macro checks the raw object and token layouts, trait bounds, and token
/// types. It cannot prove scheduling or execution-context compatibility.
#[cfg(feature = "mutex")]
#[macro_export]
macro_rules! bind_mutex {
    (unsafe $raw:ty) => {
        const _: () = {
            use $crate::{
                lock_api::RawMutex,
                mutex::{MutexOps, MutexRequest, MutexState, MutexStorage},
            };

            MutexStorage::check_layout::<$raw>();
            MutexState::check_layout::<<$raw as RawMutex>::Guard>();

            struct Provider;

            // SAFETY: the binding site accepts the context and progress
            // obligations; the Raw trait supplies locking and guard pairing.
            #[$crate::impl_extern_trait]
            unsafe impl MutexOps for Provider {
                fn init(storage: &mut MutexStorage) {
                    // SAFETY: only this provider interprets the erased value.
                    unsafe { storage.init_backend(|| <$raw as RawMutex>::INIT) };
                }

                fn lock(req: MutexRequest<'_>) -> MutexState {
                    // SAFETY: this provider uses the same raw type as init.
                    let raw = unsafe { req.storage().backend::<$raw>() }.expect(
                        "ax-sync backend is not initialized; call init_backend before publication",
                    );
                    MutexState::new(<$raw as RawMutex>::lock(raw))
                }

                fn try_lock(req: MutexRequest<'_>) -> Option<MutexState> {
                    // SAFETY: this provider uses the same raw type as init.
                    let raw = unsafe { req.storage().backend::<$raw>() }?;
                    <$raw as RawMutex>::try_lock(raw).map(MutexState::new)
                }

                unsafe fn unlock(storage: &MutexStorage, state: MutexState) {
                    // SAFETY: this provider installed $raw, and only its
                    // matching acquisition may return this token for release.
                    unsafe {
                        let raw = storage
                            .backend::<$raw>()
                            .expect("a live guard has an initialized backend");
                        <$raw as RawMutex>::unlock(raw, state.take());
                    }
                }

                fn is_locked(storage: &MutexStorage) -> bool {
                    // SAFETY: the live backend type matches this provider.
                    unsafe { storage.backend::<$raw>() }.is_some_and(<$raw as RawMutex>::is_locked)
                }

                fn destroy(storage: &mut MutexStorage) {
                    // SAFETY: this provider writes exactly this raw type,
                    // whose Raw trait permits unique destruction after forget.
                    unsafe { storage.destroy_backend::<$raw>() };
                }
            }
        };
    };
    ($($invalid:tt)*) => {
        compile_error!("use bind_mutex!(unsafe Type) after reviewing the backend safety contract");
    };
}

#[cfg(feature = "mutex")]
pub use bind_mutex;

/// Binds one `lock_api` 0.5 `RawMutex` implementation as the spin backend.
///
/// # Safety
/// Use `unsafe Type` only after reviewing every call site and critical section.
/// The provider must not sleep and must prevent preemption for ordinary\n/// acquisitions. It does not provide the unsafe raw path.
/// Check allocator and callback blocking, lock order, interrupt re-entry,
/// holder progress including on one CPU, and maximum time spent with IRQs
/// disabled. Nested context scopes must restore their own state inside-out.
/// The macro checks the raw object and token layouts, trait bounds, and token
/// types. It cannot prove scheduling or execution-context compatibility.
#[cfg(feature = "spin")]
#[macro_export]
macro_rules! bind_spin_lock {
    (unsafe $raw:ty) => {
        const _: () = {
            use $crate::{
                lock_api::RawMutex,
                spin::{SpinOps, SpinRequest, SpinState, SpinStorage},
            };

            SpinStorage::check_layout::<$raw>();
            SpinState::check_layout::<<$raw as RawMutex>::Guard>();

            struct Provider;

            // SAFETY: the binding site accepts the context and progress
            // obligations; the Raw trait supplies locking and guard pairing.
            #[$crate::impl_extern_trait]
            unsafe impl SpinOps for Provider {
                fn init(storage: &mut SpinStorage) {
                    // SAFETY: only this provider interprets the erased value.
                    unsafe { storage.init_backend(|| <$raw as RawMutex>::INIT) };
                }

                fn lock(req: SpinRequest<'_>) -> SpinState {
                    // SAFETY: this provider uses the same raw type as init.
                    let raw = unsafe { req.storage().backend::<$raw>() }.expect(
                        "ax-sync backend is not initialized; call init_backend before publication",
                    );
                    SpinState::new(<$raw as RawMutex>::lock(raw))
                }

                fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
                    // SAFETY: this provider uses the same raw type as init.
                    let raw = unsafe { req.storage().backend::<$raw>() }?;
                    <$raw as RawMutex>::try_lock(raw).map(SpinState::new)
                }

                unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
                    // SAFETY: this provider installed $raw, and only its
                    // matching acquisition may return this token for release.
                    unsafe {
                        let raw = storage
                            .backend::<$raw>()
                            .expect("a live guard has an initialized backend");
                        <$raw as RawMutex>::unlock(raw, state.take());
                    }
                }

                fn is_locked(storage: &SpinStorage) -> bool {
                    // SAFETY: the live backend type matches this provider.
                    unsafe { storage.backend::<$raw>() }.is_some_and(<$raw as RawMutex>::is_locked)
                }

                fn destroy(storage: &mut SpinStorage) {
                    // SAFETY: this provider writes exactly this raw type,
                    // whose Raw trait permits unique destruction after forget.
                    unsafe { storage.destroy_backend::<$raw>() };
                }
            }
        };
    };
    ($($invalid:tt)*) => {
        compile_error!(
            "use bind_spin_lock!(unsafe Type) after reviewing the backend safety contract"
        );
    };
}

#[cfg(feature = "spin")]
pub use bind_spin_lock;

/// Binds one `lock_api` 0.5 `RawRwLock` implementation as the rwlock backend.
///
/// # Safety
/// Use `unsafe Type` only after reviewing every call site and critical section.
/// The provider must permit concurrent readers, must not sleep, and must\n/// prevent preemption for ordinary acquisitions.
/// Check allocator and callback blocking, lock order, interrupt re-entry,
/// holder progress including on one CPU, and maximum time spent with IRQs
/// disabled. Nested context scopes must restore their own state inside-out.
/// The macro checks the raw object and token layouts, trait bounds, and token
/// types. It cannot prove scheduling or execution-context compatibility.
#[cfg(feature = "rwlock")]
#[macro_export]
macro_rules! bind_rwlock {
    (unsafe $raw:ty) => {
        const _: () = {
            use $crate::{
                lock_api::RawRwLock,
                rwlock::{ReadState, RwLockOps, RwLockRequest, RwLockStorage, WriteState},
            };

            RwLockStorage::check_layout::<$raw>();
            ReadState::check_layout::<<$raw as RawRwLock>::SharedGuard>();
            WriteState::check_layout::<<$raw as RawRwLock>::ExclusiveGuard>();

            struct Provider;

            // SAFETY: the binding site accepts the context and progress
            // obligations; the Raw trait supplies locking and guard pairing.
            #[$crate::impl_extern_trait]
            unsafe impl RwLockOps for Provider {
                fn init(storage: &mut RwLockStorage) {
                    // SAFETY: only this provider interprets the erased value.
                    unsafe { storage.init_backend(|| <$raw as RawRwLock>::INIT) };
                }

                fn read(req: RwLockRequest<'_>) -> ReadState {
                    // SAFETY: this provider uses the same raw type as init.
                    let raw = unsafe { req.storage().backend::<$raw>() }.expect(
                        "ax-sync backend is not initialized; call init_backend before publication",
                    );
                    ReadState::new(<$raw as RawRwLock>::lock_shared(raw))
                }

                fn try_read(req: RwLockRequest<'_>) -> Option<ReadState> {
                    // SAFETY: this provider uses the same raw type as init.
                    let raw = unsafe { req.storage().backend::<$raw>() }?;
                    <$raw as RawRwLock>::try_lock_shared(raw).map(ReadState::new)
                }

                unsafe fn read_unlock(storage: &RwLockStorage, state: ReadState) {
                    // SAFETY: this provider installed $raw, and only its
                    // matching acquisition may return this token for release.
                    unsafe {
                        let raw = storage
                            .backend::<$raw>()
                            .expect("a live guard has an initialized backend");
                        <$raw as RawRwLock>::unlock_shared(raw, state.take());
                    }
                }

                fn write(req: RwLockRequest<'_>) -> WriteState {
                    // SAFETY: this provider uses the same raw type as init.
                    let raw = unsafe { req.storage().backend::<$raw>() }.expect(
                        "ax-sync backend is not initialized; call init_backend before publication",
                    );
                    WriteState::new(<$raw as RawRwLock>::lock_exclusive(raw))
                }

                fn try_write(req: RwLockRequest<'_>) -> Option<WriteState> {
                    // SAFETY: this provider uses the same raw type as init.
                    let raw = unsafe { req.storage().backend::<$raw>() }?;
                    <$raw as RawRwLock>::try_lock_exclusive(raw).map(WriteState::new)
                }

                unsafe fn write_unlock(storage: &RwLockStorage, state: WriteState) {
                    // SAFETY: this provider installed $raw, and only its
                    // matching acquisition may return this token for release.
                    unsafe {
                        let raw = storage
                            .backend::<$raw>()
                            .expect("a live guard has an initialized backend");
                        <$raw as RawRwLock>::unlock_exclusive(raw, state.take());
                    }
                }

                fn is_locked(storage: &RwLockStorage) -> bool {
                    // SAFETY: the live backend type matches this provider.
                    unsafe { storage.backend::<$raw>() }.is_some_and(<$raw as RawRwLock>::is_locked)
                }

                fn is_locked_exclusive(storage: &RwLockStorage) -> bool {
                    // SAFETY: the live backend type matches this provider.
                    unsafe { storage.backend::<$raw>() }
                        .is_some_and(<$raw as RawRwLock>::is_locked_exclusive)
                }

                fn destroy(storage: &mut RwLockStorage) {
                    // SAFETY: this provider writes exactly this raw type,
                    // whose Raw trait permits unique destruction after forget.
                    unsafe { storage.destroy_backend::<$raw>() };
                }
            }
        };
    };
    ($($invalid:tt)*) => {
        compile_error!("use bind_rwlock!(unsafe Type) after reviewing the backend safety contract");
    };
}

#[cfg(feature = "rwlock")]
pub use bind_rwlock;
#[cfg(feature = "mutex")]
pub use sleeping::{
    Mutex, MutexClass, SleepingMutexAdapter, SleepingMutexClass, SleepingMutexGuard,
};

#[cfg(feature = "mutex")]
mod sleeping {
    use core::{marker::PhantomData, panic::Location};

    use super::RawMutex;
    use crate::mutex::{Mutex as NativeMutex, MutexState};

    /// A stable lock dependency class for a foreign constructor.
    pub trait MutexClass {
        /// Use `Location::caller()` at the declaration, on a distinct line
        /// for each role whose locks may be nested with one another.
        const SITE: &'static Location<'static>;
    }

    /// Evidence that a specific runtime binds a native task-owned sleeping mutex.
    ///
    /// When used in a kernel providing the native binding, choose a lock class
    /// for the third-party role. This example checks the generic constructor
    /// without acquiring a lock; deployed calls need that runtime provider.
    ///
    /// ```
    /// use core::panic::Location;
    ///
    /// use ax_sync::lock_api::{MutexClass, RawMutex, SleepingMutexAdapter, SleepingMutexClass};
    ///
    /// enum QueueClass {}
    ///
    /// impl MutexClass for QueueClass {
    ///     const SITE: &'static Location<'static> = Location::caller();
    /// }
    ///
    /// // SAFETY: the QueueClass is reserved for a final kernel with native PI
    /// // and task-only call sites. This example does not use the backend.
    /// unsafe impl SleepingMutexClass for QueueClass {}
    ///
    /// fn accepts_raw_backend<R: RawMutex>() {}
    /// accepts_raw_backend::<SleepingMutexAdapter<QueueClass>>();
    /// ```
    ///
    /// # Safety
    /// The runtime must bind the native sleeping backend, including the
    /// scheduler protocol for acquire and release. Every path using this
    /// adapter must allow sleeping and task ownership. Do not bind this
    /// adapter back as the underlying mutex provider.
    pub unsafe trait SleepingMutexClass: MutexClass {}

    /// Native sleeping backend for a `lock_api` generic library.
    ///
    /// Uses the runtime's const-ready native implementation. It is not safe
    /// to choose this for locks acquired from atomic or interrupt contexts.
    pub struct SleepingMutexAdapter<C> {
        native: NativeMutex<()>,
        class: PhantomData<fn() -> C>,
    }

    /// Owned, non-Send token for an adapter acquisition.
    pub struct SleepingMutexGuard(MutexState);

    /// Third-party generic mutex using a native sleeping backend and class.
    pub type Mutex<C, T> = ::lock_api::Mutex<SleepingMutexAdapter<C>, T>;

    // SAFETY: C proves the active backend implements native task-owned release,
    // and the associated token carries the exact acquisition without permitting
    // it to migrate to another thread. Unique destruction uses native storage
    // destruction, not a synthetic release in a potentially different task.
    unsafe impl<C: SleepingMutexClass> RawMutex for SleepingMutexAdapter<C> {
        const INIT: Self = Self {
            native: NativeMutex::new_with_class((), C::SITE),
            class: PhantomData,
        };

        type Guard = SleepingMutexGuard;

        #[track_caller]
        fn lock(&self) -> Self::Guard {
            SleepingMutexGuard(self.native.acquire_state())
        }

        #[track_caller]
        fn try_lock(&self) -> Option<Self::Guard> {
            self.native.try_acquire_state().map(SleepingMutexGuard)
        }

        unsafe fn unlock(&self, guard: Self::Guard) {
            // SAFETY: RawMutex requires the live token from this exact mutex on
            // its owning task. It is consumed by the original backend.
            unsafe { self.native.release_state(guard.0) };
        }

        fn is_locked(&self) -> bool {
            self.native.is_locked()
        }
    }
}
