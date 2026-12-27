//! Objects, acquisition tokens, and the minimum exclusive lock interface.

use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    mem::MaybeUninit,
    ops::{Deref, DerefMut},
    panic::Location,
    sync::atomic::AtomicU8,
};

use trait_ffi::def_extern_trait;

pub use crate::metadata::LockMetadata;
use crate::{
    atomic::AtomicU64,
    inline_backend::{InlineState, lock_request, lock_storage},
};

/// A lockdep subclass identifier.
pub type LockSubclass = u32;

/// A minimal exclusive lock backend.
///
/// A standalone final program can bind only this interface:
///
/// ```
/// use core::sync::atomic::{AtomicBool, Ordering};
///
/// use ax_sync::{
///     impl_extern_trait,
///     mutex::{Mutex, MutexOps, MutexRequest, MutexState, MutexStorage},
/// };
///
/// struct BoardMutex;
///
/// // SAFETY: this single-threaded example runs outside interrupts, the
/// // critical section cannot re-enter, and the atomic owns exclusive access.
/// #[impl_extern_trait]
/// unsafe impl MutexOps for BoardMutex {
///     fn init(storage: &mut MutexStorage) {
///         // SAFETY: this binding uses exactly AtomicBool for its whole lifetime.
///         unsafe { storage.init_backend(|| AtomicBool::new(false)) };
///     }
///
///     fn lock(req: MutexRequest<'_>) -> MutexState {
///         // SAFETY: the binding initialized this storage as AtomicBool.
///         let flag = unsafe { req.storage().backend::<AtomicBool>() }.expect("preheat first");
///         while flag.swap(true, Ordering::Acquire) {
///             core::hint::spin_loop();
///         }
///         MutexState::new(())
///     }
///
///     fn try_lock(req: MutexRequest<'_>) -> Option<MutexState> {
///         // SAFETY: the binding initialized this storage as AtomicBool.
///         let flag = unsafe { req.storage().backend::<AtomicBool>() }?;
///         flag.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
///             .ok()
///             .map(|_| MutexState::new(()))
///     }
///
///     unsafe fn unlock(storage: &MutexStorage, state: MutexState) {
///         // SAFETY: this provider produced the unit token for this live acquisition.
///         unsafe { state.take::<()>() };
///         // SAFETY: the live acquisition borrows its initialized AtomicBool.
///         unsafe { storage.backend::<AtomicBool>() }
///             .unwrap()
///             .store(false, Ordering::Release);
///     }
///
///     fn is_locked(storage: &MutexStorage) -> bool {
///         // SAFETY: this binding uses the same AtomicBool installed by init.
///         unsafe { storage.backend::<AtomicBool>() }
///             .is_some_and(|flag| flag.load(Ordering::Relaxed))
///     }
///
///     fn destroy(storage: &mut MutexStorage) {
///         // SAFETY: the AtomicBool installed by init is now uniquely borrowed.
///         unsafe { storage.destroy_backend::<AtomicBool>() };
///     }
/// }
///
/// let lock = Mutex::new_initialized(41);
/// *lock.lock() += 1;
/// assert_eq!(*lock.try_lock().unwrap(), 42);
/// ```
///
/// # Safety
/// A binding must enforce non-recursive exclusion, Acquire/Release ordering
/// and same-acquisition release. `try_lock` never waits. Failed or unwinding
/// acquisition must leave no new ownership or context or diagnostic state.
/// Unlock releases before restoring the execution context, including on panic.
/// Unique destruction and movement must remain memory-safe after forgotten
/// guards. Backends must document where they may sleep and ensure progress.
#[def_extern_trait(mod_path = "mutex")]
pub unsafe trait MutexOps {
    /// Initializes backend storage under exclusive access; repeat is a no-op.
    fn init(storage: &mut MutexStorage);
    /// Acquires the lock and returns this acquisition's state.
    fn lock(req: MutexRequest<'_>) -> MutexState;
    /// Tries once without waiting, returning no state on contention.
    fn try_lock(req: MutexRequest<'_>) -> Option<MutexState>;
    /// Releases the matching acquisition before restoring backend context.
    ///
    /// # Safety
    /// `state` must belong to a live acquisition of `storage` on this task.
    unsafe fn unlock(storage: &MutexStorage, state: MutexState);
    /// Takes an advisory snapshot, false before initialization.
    fn is_locked(storage: &MutexStorage) -> bool;
    /// Destroys backend storage under exclusive access.
    fn destroy(storage: &mut MutexStorage);
}

/// Task ownership and explicit recovery for native mutexes.
///
/// # Safety
/// This must extend the same `MutexOps` backend. It must report real current
/// task ownership and release a forgotten guard exactly as its backend would.
#[def_extern_trait(mod_path = "mutex")]
pub unsafe trait MutexOwnerOps {
    /// Reports whether the current task owns this mutex.
    fn is_owned_by_current(storage: &MutexStorage) -> bool;
    /// Releases an acquisition whose guard has been forgotten.
    ///
    /// # Safety
    /// The caller owns one forgotten acquisition at `lock_addr` and no
    /// references obtained through the guard remain live.
    unsafe fn force_unlock(storage: &MutexStorage, lock_addr: usize);
}

lock_storage!(
    /// Fixed inline storage sized and aligned for the native PI backend.
    MutexStorage,
    NativeMutexStorage,
    NativeMutexStorage::new()
);
lock_request!(MutexRequest, MutexStorage);
/// The exact, owned token from one successful mutex acquisition.
pub struct MutexState(InlineState);

impl MutexState {
    /// Checks the size and alignment of a provider's acquisition token.
    #[doc(hidden)]
    pub const fn check_layout<S: 'static>() {
        InlineState::check_layout::<S>();
    }

    /// Packages the exact per-acquisition token for later release.
    pub fn new<S: 'static>(token: S) -> Self {
        Self(InlineState::new(token))
    }

    /// Extracts the original token by value.
    ///
    /// # Safety
    /// `S` must be the exact initialized type. The caller must discharge the
    /// release obligation in the original acquisition's execution context.
    pub unsafe fn take<S: 'static>(self) -> S {
        // SAFETY: the provider pairs the extraction with its original token.
        unsafe { self.0.take() }
    }
}

/// A non-poisoning, non-recursive mutex backed by the final program.
///
/// Waiting may sleep. Choose a provider compatible with all call sites and
/// with the whole critical section, including allocation and callbacks.
/// This type does not guarantee IRQ safety, fairness, or priority inheritance.
/// A guard is task-local, acquires with Acquire and releases with Release.
pub struct Mutex<T: ?Sized> {
    raw: MutexBackend,
    data: UnsafeCell<T>,
}

// SAFETY: the backend permits unique movement; the protected T is Send.
unsafe impl<T: ?Sized + Send> Send for Mutex<T> {}
// SAFETY: the one bound provider serializes all access to the protected T.
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    /// Creates an unlocked mutex.
    #[track_caller]
    pub const fn new(value: T) -> Self {
        Self::new_with_class(value, Location::caller())
    }

    /// Creates a mutex for a foreign constructor with a fixed initialization
    /// constant. Use a stable site per logical role, shared by all instances.
    pub const fn new_with_class(value: T, site: &'static Location<'static>) -> Self {
        Self {
            raw: MutexBackend::new(site),
            data: UnsafeCell::new(value),
        }
    }

    /// Creates and initializes an unlocked mutex before sharing it.
    #[track_caller]
    pub fn new_initialized(value: T) -> Self {
        let mut lock = Self::new(value);
        lock.init_backend();
        lock
    }

    /// Consumes the mutex and returns its protected value.
    pub fn into_inner(self) -> T {
        let Self { raw, data } = self;
        drop(raw);
        data.into_inner()
    }
}

impl<T: ?Sized> Mutex<T> {
    /// Preheats an inline backend while the lock is exclusively borrowed.
    ///
    /// Required before publishing an erased backend created with `new`.
    /// A native backend is ready from const construction.
    pub fn init_backend(&mut self) {
        self.raw.init_backend();
    }

    /// Acquires exclusive access, potentially sleeping while contended.
    ///
    /// Call only in a context where the chosen provider and the full
    /// critical section are valid. Never recursively acquire this mutex.
    #[track_caller]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        MutexGuard::new(self, self.raw.lock(0))
    }

    /// Attempts to acquire without blocking, sleeping or allocating.
    #[track_caller]
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        self.raw
            .try_lock()
            .map(|state| MutexGuard::new(self, state))
    }

    /// Releases a mutex whose guard has deliberately been leaked.
    ///
    /// # Safety
    ///
    /// The current task must own exactly one forgotten guard and no references
    /// derived from it may remain live.
    #[doc(hidden)]
    pub unsafe fn force_unlock(&self) {
        // SAFETY: forwarded from this method's contract.
        unsafe { mutex_owner_ops::force_unlock(&self.raw.storage, self.raw.addr()) };
    }

    /// Returns whether the current task owns this mutex.
    pub fn is_owned_by_current(&self) -> bool {
        mutex_owner_ops::is_owned_by_current(&self.raw.storage)
    }

    #[cfg(feature = "lock-api")]
    #[track_caller]
    pub(crate) fn acquire_state(&self) -> MutexState {
        self.raw.lock(0)
    }

    #[cfg(feature = "lock-api")]
    #[track_caller]
    pub(crate) fn try_acquire_state(&self) -> Option<MutexState> {
        self.raw.try_lock()
    }

    #[cfg(feature = "lock-api")]
    pub(crate) unsafe fn release_state(&self, state: MutexState) {
        // SAFETY: the adapter's RawMutex contract owns this acquisition.
        unsafe { self.raw.unlock(state) };
    }

    /// Returns whether the mutex appears locked.
    pub fn is_locked(&self) -> bool {
        self.raw.is_locked()
    }

    /// Returns exclusive access without locking.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Locks a structurally nested instance using its declared subclass.
    #[track_caller]
    pub fn lock_nested(&self, subclass: LockSubclass) -> MutexGuard<'_, T> {
        MutexGuard::new(self, self.raw.lock(subclass))
    }
}

impl<T: Default> Default for Mutex<T> {
    #[track_caller]
    fn default() -> Self {
        Self::new_initialized(T::default())
    }
}

/// An RAII guard returned by [`Mutex::lock`] and [`Mutex::try_lock`].
///
/// ```compile_fail
/// fn require_send<T: Send>() {}
/// require_send::<ax_sync::MutexGuard<'static, ()>>();
/// ```
pub struct MutexGuard<'a, T: ?Sized> {
    mutex: &'a Mutex<T>,
    state: Option<MutexState>,
    _not_send: PhantomData<*mut ()>,
}

impl<'a, T: ?Sized> MutexGuard<'a, T> {
    fn new(mutex: &'a Mutex<T>, state: MutexState) -> Self {
        Self {
            mutex,
            state: Some(state),
            _not_send: PhantomData,
        }
    }
}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the provider granted this guard exclusive ownership.
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: this guard uniquely represents the acquisition.
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            // SAFETY: this guard uniquely owns the matching acquisition.
            unsafe { self.mutex.raw.unlock(state) };
        }
    }
}

/// Number of pointer-sized words reserved for the native PI waiter tree.
#[doc(hidden)]
pub const PI_MUTEX_WAIT_STORAGE_WORDS: usize = 5;

/// Storage interpreted only by a const-ready native mutex provider.
#[repr(C)]
#[doc(hidden)]
pub struct NativeMutexStorage {
    pub owner_word: AtomicU64,
    pub generation: AtomicU64,
    pub wait_state: AtomicU8,
    pub wait_storage: UnsafeCell<[MaybeUninit<usize>; PI_MUTEX_WAIT_STORAGE_WORDS]>,
    pub next_waiter_sequence: AtomicU64,
}

impl NativeMutexStorage {
    const fn new() -> Self {
        Self {
            owner_word: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            wait_state: AtomicU8::new(0),
            wait_storage: UnsafeCell::new([MaybeUninit::uninit(); PI_MUTEX_WAIT_STORAGE_WORDS]),
            next_waiter_sequence: AtomicU64::new(0),
        }
    }
}

impl MutexStorage {
    /// Borrows the native, const-initialized backing fields.
    ///
    /// # Safety
    /// The active provider must use the native representation and must never
    /// install an erased backend in this object.
    #[doc(hidden)]
    pub unsafe fn native(&self) -> &NativeMutexStorage {
        // SAFETY: this provider never reinterprets the native bytes.
        unsafe { self.0.native() }
    }

    /// Exclusively borrows the native fields for destruction.
    ///
    /// # Safety
    /// The active provider must use the native representation.
    #[doc(hidden)]
    pub unsafe fn native_mut(&mut self) -> &mut NativeMutexStorage {
        // SAFETY: the native representation remains initialized.
        unsafe { self.0.native_mut() }
    }
}

struct MutexBackend {
    storage: MutexStorage,
    metadata: LockMetadata,
}

impl MutexBackend {
    const fn new(site: &'static Location<'static>) -> Self {
        Self {
            storage: MutexStorage::new(),
            metadata: LockMetadata::with_class(site),
        }
    }

    fn addr(&self) -> usize {
        core::ptr::from_ref(self).addr()
    }

    #[track_caller]
    fn request(&self, subclass: LockSubclass) -> MutexRequest<'_> {
        MutexRequest {
            storage: &self.storage,
            metadata: &self.metadata,
            lock_addr: self.addr(),
            subclass,
            caller: Location::caller(),
        }
    }

    fn init_backend(&mut self) {
        mutex_ops::init(&mut self.storage);
    }

    #[track_caller]
    fn lock(&self, subclass: LockSubclass) -> MutexState {
        mutex_ops::lock(self.request(subclass))
    }

    #[track_caller]
    fn try_lock(&self) -> Option<MutexState> {
        mutex_ops::try_lock(self.request(0))
    }

    unsafe fn unlock(&self, state: MutexState) {
        // SAFETY: the caller owns the matching acquisition.
        unsafe { mutex_ops::unlock(&self.storage, state) };
    }

    fn is_locked(&self) -> bool {
        mutex_ops::is_locked(&self.storage)
    }
}

impl Drop for MutexBackend {
    fn drop(&mut self) {
        mutex_ops::destroy(&mut self.storage);
    }
}
