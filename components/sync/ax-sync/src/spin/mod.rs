//! Exclusive spin locking and static backend interfaces.

use core::{
    cell::UnsafeCell,
    fmt,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    panic::Location,
    sync::atomic::AtomicBool,
};

use trait_ffi::def_extern_trait;

#[cfg(feature = "context")]
use crate::context::PreemptIrqSaveGuard;
use crate::inline_backend::{acquisition_state, lock_request, lock_storage};
pub use crate::{context_state::ContextState, metadata::LockMetadata};

/// The execution-context policy selected by the calling entry point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpinPolicy {
    /// The provider prevents preemption as part of the acquisition.
    Preempt,
    /// The wrapper already prevents preemption and masks local interrupts.
    /// Any additional provider context must nest inside that scope.
    IrqSave,
    /// The caller supplies the required exclusion; do not alter its context.
    Raw,
}

/// A non-sleeping exclusive spin backend.
///
/// # Safety
/// Acquisitions must enforce exclusive ownership
/// with Acquire/Release ordering. No path may sleep. In `Preempt` mode this
/// provider prevents preemption until release. `IrqSave` mode already has an
/// outer IRQ/preemption scope. Never consume a token twice or restore someone
/// else's state. Failed or unwinding attempts must roll back any new context
/// or diagnostic state and leave the lock unacquired. Unique storage movement
/// and destruction must remain sound even after a guard was forgotten.
#[def_extern_trait(mod_path = "spin")]
pub unsafe trait SpinOps {
    /// Initializes storage under exclusive access. Repeat is a no-op.
    fn init(storage: &mut SpinStorage);
    /// Acquires the requested mode and returns its owned token.
    fn lock(req: SpinRequest<'_>) -> SpinState;
    /// Attempts the requested mode without waiting.
    fn try_lock(req: SpinRequest<'_>) -> Option<SpinState>;
    /// Releases this acquisition before restoring context.
    ///
    /// # Safety
    /// `state` must be the live token of this acquisition of `storage`
    /// on the original execution context.
    unsafe fn unlock(storage: &SpinStorage, state: SpinState);
    /// Reports an advisory snapshot, false before initialization.
    fn is_locked(storage: &SpinStorage) -> bool;
    /// Destroys storage under exclusive access.
    fn destroy(storage: &mut SpinStorage);
}

/// Explicit raw acquisitions, independent of the normal spin interface.
///
/// # Safety
/// This must extend the same `SpinOps` binding. Preserve its locking and
/// ordering guarantees but do not change the caller's context. Never route
/// raw acquisition through an ordinary implementation that changes context.
#[def_extern_trait(mod_path = "spin")]
pub unsafe trait RawSpinOps {
    /// Acquires without changing context.
    ///
    /// # Safety
    /// The caller must prevent preemption and IRQ re-entry as required by all
    /// uses of this lock. It must permit the current holder to make progress.
    unsafe fn lock_raw(req: SpinRequest<'_>) -> SpinState;
    /// Attempts raw acquisition once without changing context.
    ///
    /// # Safety
    /// The caller supplies execution-context exclusion for any successful guard.
    unsafe fn try_lock_raw(req: SpinRequest<'_>) -> Option<SpinState>;
    /// Releases a raw acquisition without changing context.
    ///
    /// # Safety
    /// The token must be the live acquisition of `storage`, and the caller's
    /// exclusion must remain active until release completes.
    unsafe fn unlock_raw(storage: &SpinStorage, state: SpinState);
}

/// Native support for releasing a deliberately forgotten spin guard.
///
/// # Safety
/// This binding must use the same backend as `SpinOps` and release a
/// forgotten ordinary acquisition using that backend's recovery protocol.
#[def_extern_trait(mod_path = "spin")]
pub unsafe trait SpinForceOps {
    /// Releases a deliberately forgotten ordinary acquisition.
    ///
    /// # Safety
    /// Exactly one forgotten ordinary guard belongs to the caller and no
    /// references derived from that guard remain live.
    unsafe fn force_unlock(storage: &SpinStorage, lock_addr: usize);
}

lock_storage!(
    /// Fixed inline storage sized for the native atomic lock word.
    SpinStorage,
    AtomicBool,
    AtomicBool::new(false)
);
lock_request!(SpinRequest, SpinStorage, SpinPolicy);
acquisition_state!(
    /// Owned token for one successful spin acquisition.
    SpinState
);

/// A non-sleeping, non-recursive exclusive lock.
///
/// Ordinary acquisitions prevent preemption; use IRQ-save when local
/// interrupt handlers can access the lock. Raw paths require the caller to
/// protect the context. Holding **any** guard forbids sleeping, yielding,
/// and blocking callbacks. Successful acquisition is Acquire, release is
/// Release, and no fairness or scheduling guarantee is implied. Guards may
/// not cross threads or CPUs.
pub struct RawSpinLock<T: ?Sized> {
    core: LockCore,
    data: UnsafeCell<T>,
}

// SAFETY: the provider permits unique movement, and the protected value is Send.
unsafe impl<T: ?Sized + Send> Send for RawSpinLock<T> {}
// SAFETY: the provider serializes writes and excludes all concurrent access.
unsafe impl<T: ?Sized + Send> Sync for RawSpinLock<T> {}

impl<T> RawSpinLock<T> {
    /// Constructs a const-ready native lock. Preheat an erased backend before publication.
    #[track_caller]
    pub const fn new(value: T) -> Self {
        Self {
            core: LockCore {
                storage: SpinStorage::new(),
                metadata: LockMetadata::new(),
            },
            data: UnsafeCell::new(value),
        }
    }

    /// Constructs and initializes the lock before sharing it.
    #[track_caller]
    pub fn new_initialized(value: T) -> Self {
        let mut lock = Self::new(value);
        lock.init_backend();
        lock
    }

    /// Consumes the lock and returns the protected value.
    pub fn into_inner(self) -> T {
        let Self { core, data } = self;
        drop(core);
        data.into_inner()
    }
}

impl<T: ?Sized> RawSpinLock<T> {
    /// Preheats an erased backend while the lock is uniquely borrowed.
    pub fn init_backend(&mut self) {
        spin_ops::init(&mut self.core.storage);
    }

    /// Accesses the protected value through an exclusive borrow of the lock.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Returns a momentary snapshot of lock ownership.
    pub fn is_locked(&self) -> bool {
        spin_ops::is_locked(&self.core.storage)
    }

    /// Acquires after preventing preemption. Spins rather than sleeping.
    ///
    /// Local IRQs remain unchanged; the caller must exclude interrupt re-entry.
    #[track_caller]
    pub fn lock(&self) -> RawSpinLockGuard<'_, T> {
        self.lock_nested(0)
    }

    /// Acquires an independently classified nested lock, without sleeping.
    #[track_caller]
    pub fn lock_nested(&self, subclass: u32) -> RawSpinLockGuard<'_, T> {
        let state = spin_ops::lock(self.core.request(SpinPolicy::Preempt, subclass));
        RawSpinLockGuardBase::new(self, state, spin_ops::unlock, ())
    }

    /// Tries once without sleeping or waiting; failure restores preemption.
    #[track_caller]
    pub fn try_lock(&self) -> Option<RawSpinLockGuard<'_, T>> {
        let state = spin_ops::try_lock(self.core.request(SpinPolicy::Preempt, 0))?;
        Some(RawSpinLockGuardBase::new(self, state, spin_ops::unlock, ()))
    }

    /// Masks local IRQs and prevents preemption before acquiring without sleep.
    /// Drop releases the lock before restoring the prior IRQ and preemption state.
    #[cfg(feature = "context")]
    #[track_caller]
    pub fn lock_irqsave(&self) -> RawSpinLockIrqSaveGuard<'_, T> {
        self.lock_irqsave_nested(0)
    }

    /// Acquires in IRQ-save mode using a distinct lockdep subclass.
    #[cfg(feature = "context")]
    #[track_caller]
    pub fn lock_irqsave_nested(&self, subclass: u32) -> RawSpinLockIrqSaveGuard<'_, T> {
        let scope = PreemptIrqSaveGuard::new();
        let state = spin_ops::lock(self.core.request(SpinPolicy::IrqSave, subclass));
        RawSpinLockGuardBase::new(self, state, spin_ops::unlock, scope)
    }

    /// Tries once with local IRQs masked; failure restores the entry context.
    #[cfg(feature = "context")]
    #[track_caller]
    pub fn try_lock_irqsave(&self) -> Option<RawSpinLockIrqSaveGuard<'_, T>> {
        let scope = PreemptIrqSaveGuard::new();
        let state = spin_ops::try_lock(self.core.request(SpinPolicy::IrqSave, 0))?;
        Some(RawSpinLockGuardBase::new(
            self,
            state,
            spin_ops::unlock,
            scope,
        ))
    }

    /// Acquires without sleeping or altering the execution context.
    ///
    /// # Safety
    /// The caller must ensure progress without sleeping; prevent preemption,
    /// migration and interrupt re-entry as required until the guard is released.
    #[track_caller]
    pub unsafe fn lock_raw(&self) -> RawSpinLockUnpinnedGuard<'_, T> {
        // SAFETY: the caller provides the raw acquisition's execution context.
        let state = unsafe { raw_spin_ops::lock_raw(self.core.request(SpinPolicy::Raw, 0)) };
        RawSpinLockGuardBase::new(self, state, raw_spin_ops::unlock_raw, RawGuardScope)
    }

    /// Attempts raw acquisition once, without waiting or changing context.
    ///
    /// # Safety
    /// The caller must provide the exclusion required for raw acquisition
    /// until any resulting guard is released.
    #[track_caller]
    pub unsafe fn try_lock_raw(&self) -> Option<RawSpinLockUnpinnedGuard<'_, T>> {
        // SAFETY: the caller provides the raw acquisition's execution context.
        let state = unsafe { raw_spin_ops::try_lock_raw(self.core.request(SpinPolicy::Raw, 0)) }?;
        Some(RawSpinLockGuardBase::new(
            self,
            state,
            raw_spin_ops::unlock_raw,
            RawGuardScope,
        ))
    }

    /// Releases a deliberately forgotten ordinary guard.
    ///
    /// # Safety
    /// The caller must own the forgotten acquisition and ensure there are no
    /// live references derived from its guard. The caller must maintain its
    /// required execution context through the release.
    pub unsafe fn force_unlock(&self) {
        // SAFETY: the caller proves forgotten ownership and retained exclusion.
        unsafe { spin_force_ops::force_unlock(&self.core.storage, self.core.addr()) };
    }
}

impl<T: Default> Default for RawSpinLock<T> {
    #[track_caller]
    fn default() -> Self {
        Self::new_initialized(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for RawSpinLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.try_lock() {
            Some(guard) => f
                .debug_struct("RawSpinLock")
                .field("data", &&*guard)
                .finish(),
            None => f.debug_struct("RawSpinLock").finish_non_exhaustive(),
        }
    }
}

/// Type marker for a guard whose caller manages the execution context.
#[doc(hidden)]
pub struct RawGuardScope;

/// Ordinary acquisition guard. Cannot be moved to another thread or CPU.
pub type RawSpinLockGuard<'a, T> = RawSpinLockGuardBase<'a, (), T>;
/// IRQ-save acquisition guard. Releases the lock before restoring context.
#[cfg(feature = "context")]
pub type RawSpinLockIrqSaveGuard<'a, T> = RawSpinLockGuardBase<'a, PreemptIrqSaveGuard, T>;
/// Raw acquisition guard. The caller continues to supply context exclusion.
pub type RawSpinLockUnpinnedGuard<'a, T> = RawSpinLockGuardBase<'a, RawGuardScope, T>;

/// Owned RAII acquisition, with a path-specific context scope.
pub struct RawSpinLockGuardBase<'a, C, T: ?Sized> {
    lock: &'a RawSpinLock<T>,
    state: Option<SpinState>,
    unlock: unsafe fn(&SpinStorage, SpinState),
    // This drops after the Drop body, including if provider unlock unwinds.
    _scope: C,
    _not_send: PhantomData<*mut ()>,
}

impl<'a, C, T: ?Sized> RawSpinLockGuardBase<'a, C, T> {
    fn new(
        lock: &'a RawSpinLock<T>,
        state: SpinState,
        unlock: unsafe fn(&SpinStorage, SpinState),
        scope: C,
    ) -> Self {
        Self {
            lock,
            state: Some(state),
            unlock,
            _scope: scope,
            _not_send: PhantomData,
        }
    }
}

impl<C, T: ?Sized> Drop for RawSpinLockGuardBase<'_, C, T> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            // SAFETY: only the matching acquisition creates this guard and
            // selects its release function; the context scope is still live.
            unsafe { (self.unlock)(&self.lock.core.storage, state) };
        }
    }
}

impl<C, T: ?Sized> Deref for RawSpinLockGuardBase<'_, C, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this live guard excludes concurrent writers.
        unsafe { &*self.lock.data.get() }
    }
}

impl<C, T: ?Sized> DerefMut for RawSpinLockGuardBase<'_, C, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the bound provider grants unique access for this acquisition.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl SpinStorage {
    /// Borrows the native atomic word.
    ///
    /// # Safety
    /// The active provider must use the const-ready native representation
    /// and must never install an erased backend in this object.
    #[doc(hidden)]
    pub unsafe fn native(&self) -> &AtomicBool {
        // SAFETY: the native provider preserves the const-ready atomic.
        unsafe { self.0.native() }
    }
}

struct LockCore {
    storage: SpinStorage,
    metadata: LockMetadata,
}

impl LockCore {
    fn addr(&self) -> usize {
        core::ptr::from_ref(self).addr()
    }

    #[track_caller]
    fn request(&self, policy: SpinPolicy, subclass: u32) -> SpinRequest<'_> {
        SpinRequest {
            storage: &self.storage,
            metadata: &self.metadata,
            lock_addr: self.addr(),
            policy,
            subclass,
            caller: Location::caller(),
        }
    }
}

impl Drop for LockCore {
    fn drop(&mut self) {
        spin_ops::destroy(&mut self.storage);
    }
}
