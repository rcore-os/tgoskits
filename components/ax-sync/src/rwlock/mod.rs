//! Spin read/write locking and static backend interfaces.

use core::{
    cell::UnsafeCell,
    fmt,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    panic::Location,
    sync::atomic::AtomicUsize,
};

use trait_ffi::def_extern_trait;

#[cfg(feature = "context")]
use crate::context::PreemptIrqSaveGuard;
use crate::inline_backend::{acquisition_state, lock_request, lock_storage};
pub use crate::{context_state::ContextState, metadata::LockMetadata};

/// The execution-context policy selected by the calling entry point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RwLockPolicy {
    /// The provider prevents preemption as part of the acquisition.
    Preempt,
    /// The wrapper already prevents preemption and masks local interrupts.
    /// Any additional provider context must nest inside that scope.
    IrqSave,
    /// The caller supplies the required exclusion; do not alter its context.
    Raw,
}

/// A non-sleeping multiple-reader, single-writer spin backend.
///
/// # Safety
/// Acquisitions must enforce shared or exclusive ownership as requested
/// with Acquire/Release ordering. No path may sleep. In `Preempt` mode this
/// provider prevents preemption until release. `IrqSave` mode already has an
/// outer IRQ/preemption scope. Never consume a token twice or restore someone
/// else's state. Failed or unwinding attempts must roll back any new context
/// or diagnostic state and leave the lock unacquired. Unique storage movement
/// and destruction must remain sound even after a guard was forgotten.
#[def_extern_trait(mod_path = "rwlock")]
pub unsafe trait RwLockOps {
    /// Initializes storage under exclusive access. Repeat is a no-op.
    fn init(storage: &mut RwLockStorage);
    /// Acquires the requested mode and returns its owned token.
    fn read(req: RwLockRequest<'_>) -> ReadState;
    /// Attempts the requested mode without waiting.
    fn try_read(req: RwLockRequest<'_>) -> Option<ReadState>;
    /// Releases this acquisition before restoring context.
    ///
    /// # Safety
    /// `state` must be the live token of this acquisition of `storage`
    /// on the original execution context.
    unsafe fn read_unlock(storage: &RwLockStorage, state: ReadState);
    /// Acquires the requested mode and returns its owned token.
    fn write(req: RwLockRequest<'_>) -> WriteState;
    /// Attempts the requested mode without waiting.
    fn try_write(req: RwLockRequest<'_>) -> Option<WriteState>;
    /// Releases this acquisition before restoring context.
    ///
    /// # Safety
    /// `state` must be the live token of this acquisition of `storage`
    /// on the original execution context.
    unsafe fn write_unlock(storage: &RwLockStorage, state: WriteState);
    /// Reports an advisory snapshot, false before initialization.
    fn is_locked(storage: &RwLockStorage) -> bool;
    /// Reports whether a writer appears to hold the lock.
    fn is_locked_exclusive(storage: &RwLockStorage) -> bool;
    /// Destroys storage under exclusive access.
    fn destroy(storage: &mut RwLockStorage);
}

/// Explicit raw acquisitions, independent of the normal spin interface.
///
/// # Safety
/// This must extend the same `RwLockOps` binding. Preserve its locking and
/// ordering guarantees but do not change the caller's context. Never route
/// raw acquisition through an ordinary implementation that changes context.
#[def_extern_trait(mod_path = "rwlock")]
pub unsafe trait RawRwLockOps {
    /// Acquires without changing context.
    ///
    /// # Safety
    /// The caller must prevent preemption and IRQ re-entry as required by all
    /// uses of this lock. It must permit the current holder to make progress.
    unsafe fn read_raw(req: RwLockRequest<'_>) -> ReadState;
    /// Attempts raw acquisition once without changing context.
    ///
    /// # Safety
    /// The caller supplies execution-context exclusion for any successful guard.
    unsafe fn try_read_raw(req: RwLockRequest<'_>) -> Option<ReadState>;
    /// Releases a raw acquisition without changing context.
    ///
    /// # Safety
    /// The token must be the live acquisition of `storage`, and the caller's
    /// exclusion must remain active until release completes.
    unsafe fn read_unlock_raw(storage: &RwLockStorage, state: ReadState);
    /// Acquires without changing context.
    ///
    /// # Safety
    /// The caller must prevent preemption and IRQ re-entry as required by all
    /// uses of this lock. It must permit the current holder to make progress.
    unsafe fn write_raw(req: RwLockRequest<'_>) -> WriteState;
    /// Attempts raw acquisition once without changing context.
    ///
    /// # Safety
    /// The caller supplies execution-context exclusion for any successful guard.
    unsafe fn try_write_raw(req: RwLockRequest<'_>) -> Option<WriteState>;
    /// Releases a raw acquisition without changing context.
    ///
    /// # Safety
    /// The token must be the live acquisition of `storage`, and the caller's
    /// exclusion must remain active until release completes.
    unsafe fn write_unlock_raw(storage: &RwLockStorage, state: WriteState);
    /// Removes one deliberately forgotten raw read acquisition.
    ///
    /// # Safety
    /// The caller owns the forgotten raw reader and retains its exclusion;
    /// no live references from that guard may remain.
    unsafe fn force_read_decrement_raw(storage: &RwLockStorage, lock_addr: usize);
}

lock_storage!(
    /// Fixed inline storage sized for the native atomic lock word.
    RwLockStorage,
    AtomicUsize,
    AtomicUsize::new(0)
);
lock_request!(RwLockRequest, RwLockStorage, RwLockPolicy);
acquisition_state!(
    /// Owned token for one successful read acquisition.
    ReadState
);
acquisition_state!(
    /// Owned token for one successful write acquisition.
    WriteState
);

/// A non-sleeping, non-recursive multiple-reader, single-writer lock.
///
/// Ordinary acquisitions prevent preemption; use IRQ-save when local
/// interrupt handlers can access the lock. Raw paths require the caller to
/// protect the context. Holding **any** guard forbids sleeping, yielding,
/// and blocking callbacks. Successful acquisition is Acquire, release is
/// Release, and no fairness or scheduling guarantee is implied. Guards may
/// not cross threads or CPUs.
pub struct RawSpinRwLock<T: ?Sized> {
    core: LockCore,
    data: UnsafeCell<T>,
}

// SAFETY: the provider permits unique movement, and the protected value is Send.
unsafe impl<T: ?Sized + Send + Sync> Send for RawSpinRwLock<T> {}
// SAFETY: the provider serializes writes and excludes all concurrent readers while writing.
unsafe impl<T: ?Sized + Send + Sync> Sync for RawSpinRwLock<T> {}

impl<T> RawSpinRwLock<T> {
    /// Constructs a const-ready native lock. Preheat an erased backend before publication.
    #[track_caller]
    pub const fn new(value: T) -> Self {
        Self {
            core: LockCore {
                storage: RwLockStorage::new(),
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

impl<T: ?Sized> RawSpinRwLock<T> {
    /// Preheats an erased backend while the lock is uniquely borrowed.
    pub fn init_backend(&mut self) {
        rw_lock_ops::init(&mut self.core.storage);
    }

    /// Accesses the protected value through an exclusive borrow of the lock.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Returns a momentary snapshot of lock ownership.
    pub fn is_locked(&self) -> bool {
        rw_lock_ops::is_locked(&self.core.storage)
    }

    /// Returns a momentary snapshot of writer ownership.
    pub fn is_locked_exclusive(&self) -> bool {
        rw_lock_ops::is_locked_exclusive(&self.core.storage)
    }

    /// Acquires after preventing preemption. Spins rather than sleeping.
    ///
    /// Local IRQs remain unchanged; the caller must exclude interrupt re-entry.
    #[track_caller]
    pub fn read(&self) -> RawSpinRwLockReadGuard<'_, T> {
        let state = rw_lock_ops::read(self.core.request(RwLockPolicy::Preempt, 0));
        RawSpinRwLockReadGuardBase::new(self, state, rw_lock_ops::read_unlock, ())
    }

    /// Tries once without sleeping or waiting; failure restores preemption.
    #[track_caller]
    pub fn try_read(&self) -> Option<RawSpinRwLockReadGuard<'_, T>> {
        let state = rw_lock_ops::try_read(self.core.request(RwLockPolicy::Preempt, 0))?;
        Some(RawSpinRwLockReadGuardBase::new(
            self,
            state,
            rw_lock_ops::read_unlock,
            (),
        ))
    }

    /// Masks local IRQs and prevents preemption before acquiring without sleep.
    /// Drop releases the lock before restoring the prior IRQ and preemption state.
    #[cfg(feature = "context")]
    #[track_caller]
    pub fn read_irqsave(&self) -> RawSpinRwLockIrqSaveReadGuard<'_, T> {
        let scope = PreemptIrqSaveGuard::new();
        let state = rw_lock_ops::read(self.core.request(RwLockPolicy::IrqSave, 0));
        RawSpinRwLockReadGuardBase::new(self, state, rw_lock_ops::read_unlock, scope)
    }

    /// Tries once with local IRQs masked; failure restores the entry context.
    #[cfg(feature = "context")]
    #[track_caller]
    pub fn try_read_irqsave(&self) -> Option<RawSpinRwLockIrqSaveReadGuard<'_, T>> {
        let scope = PreemptIrqSaveGuard::new();
        let state = rw_lock_ops::try_read(self.core.request(RwLockPolicy::IrqSave, 0))?;
        Some(RawSpinRwLockReadGuardBase::new(
            self,
            state,
            rw_lock_ops::read_unlock,
            scope,
        ))
    }

    /// Acquires without sleeping or altering the execution context.
    ///
    /// # Safety
    /// The caller must ensure progress without sleeping; prevent preemption,
    /// migration and interrupt re-entry as required until the guard is released.
    #[track_caller]
    pub unsafe fn read_raw(&self) -> RawSpinRwLockUnpinnedReadGuard<'_, T> {
        // SAFETY: the caller provides the raw acquisition's execution context.
        let state = unsafe { raw_rw_lock_ops::read_raw(self.core.request(RwLockPolicy::Raw, 0)) };
        RawSpinRwLockReadGuardBase::new(
            self,
            state,
            raw_rw_lock_ops::read_unlock_raw,
            RawGuardScope,
        )
    }

    /// Attempts raw acquisition once, without waiting or changing context.
    ///
    /// # Safety
    /// The caller must provide the exclusion required for raw acquisition
    /// until any resulting guard is released.
    #[track_caller]
    pub unsafe fn try_read_raw(&self) -> Option<RawSpinRwLockUnpinnedReadGuard<'_, T>> {
        // SAFETY: the caller provides the raw acquisition's execution context.
        let state =
            unsafe { raw_rw_lock_ops::try_read_raw(self.core.request(RwLockPolicy::Raw, 0)) }?;
        Some(RawSpinRwLockReadGuardBase::new(
            self,
            state,
            raw_rw_lock_ops::read_unlock_raw,
            RawGuardScope,
        ))
    }

    /// Acquires after preventing preemption. Spins rather than sleeping.
    ///
    /// Local IRQs remain unchanged; the caller must exclude interrupt re-entry.
    #[track_caller]
    pub fn write(&self) -> RawSpinRwLockWriteGuard<'_, T> {
        let state = rw_lock_ops::write(self.core.request(RwLockPolicy::Preempt, 0));
        RawSpinRwLockWriteGuardBase::new(self, state, rw_lock_ops::write_unlock, ())
    }

    /// Tries once without sleeping or waiting; failure restores preemption.
    #[track_caller]
    pub fn try_write(&self) -> Option<RawSpinRwLockWriteGuard<'_, T>> {
        let state = rw_lock_ops::try_write(self.core.request(RwLockPolicy::Preempt, 0))?;
        Some(RawSpinRwLockWriteGuardBase::new(
            self,
            state,
            rw_lock_ops::write_unlock,
            (),
        ))
    }

    /// Masks local IRQs and prevents preemption before acquiring without sleep.
    /// Drop releases the lock before restoring the prior IRQ and preemption state.
    #[cfg(feature = "context")]
    #[track_caller]
    pub fn write_irqsave(&self) -> RawSpinRwLockIrqSaveWriteGuard<'_, T> {
        let scope = PreemptIrqSaveGuard::new();
        let state = rw_lock_ops::write(self.core.request(RwLockPolicy::IrqSave, 0));
        RawSpinRwLockWriteGuardBase::new(self, state, rw_lock_ops::write_unlock, scope)
    }

    /// Tries once with local IRQs masked; failure restores the entry context.
    #[cfg(feature = "context")]
    #[track_caller]
    pub fn try_write_irqsave(&self) -> Option<RawSpinRwLockIrqSaveWriteGuard<'_, T>> {
        let scope = PreemptIrqSaveGuard::new();
        let state = rw_lock_ops::try_write(self.core.request(RwLockPolicy::IrqSave, 0))?;
        Some(RawSpinRwLockWriteGuardBase::new(
            self,
            state,
            rw_lock_ops::write_unlock,
            scope,
        ))
    }

    /// Acquires without sleeping or altering the execution context.
    ///
    /// # Safety
    /// The caller must ensure progress without sleeping; prevent preemption,
    /// migration and interrupt re-entry as required until the guard is released.
    #[track_caller]
    pub unsafe fn write_raw(&self) -> RawSpinRwLockUnpinnedWriteGuard<'_, T> {
        // SAFETY: the caller provides the raw acquisition's execution context.
        let state = unsafe { raw_rw_lock_ops::write_raw(self.core.request(RwLockPolicy::Raw, 0)) };
        RawSpinRwLockWriteGuardBase::new(
            self,
            state,
            raw_rw_lock_ops::write_unlock_raw,
            RawGuardScope,
        )
    }

    /// Attempts raw acquisition once, without waiting or changing context.
    ///
    /// # Safety
    /// The caller must provide the exclusion required for raw acquisition
    /// until any resulting guard is released.
    #[track_caller]
    pub unsafe fn try_write_raw(&self) -> Option<RawSpinRwLockUnpinnedWriteGuard<'_, T>> {
        // SAFETY: the caller provides the raw acquisition's execution context.
        let state =
            unsafe { raw_rw_lock_ops::try_write_raw(self.core.request(RwLockPolicy::Raw, 0)) }?;
        Some(RawSpinRwLockWriteGuardBase::new(
            self,
            state,
            raw_rw_lock_ops::write_unlock_raw,
            RawGuardScope,
        ))
    }

    /// Releases a deliberately forgotten raw read guard.
    ///
    /// # Safety
    /// The caller must own the forgotten acquisition and ensure there are no
    /// live references derived from its guard. The caller must maintain its
    /// required execution context through the release.
    pub unsafe fn force_read_decrement_raw(&self) {
        // SAFETY: the caller proves forgotten ownership and retained exclusion.
        unsafe { raw_rw_lock_ops::force_read_decrement_raw(&self.core.storage, self.core.addr()) };
    }
}

impl<T: Default> Default for RawSpinRwLock<T> {
    #[track_caller]
    fn default() -> Self {
        Self::new_initialized(T::default())
    }
}

impl<T> From<T> for RawSpinRwLock<T> {
    #[track_caller]
    fn from(value: T) -> Self {
        Self::new_initialized(value)
    }
}

impl<T: fmt::Debug> fmt::Debug for RawSpinRwLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.try_read() {
            Some(guard) => f
                .debug_struct("RawSpinRwLock")
                .field("data", &&*guard)
                .finish(),
            None => f.debug_struct("RawSpinRwLock").finish_non_exhaustive(),
        }
    }
}

/// Type marker for a guard whose caller manages the execution context.
#[doc(hidden)]
pub struct RawGuardScope;

/// Ordinary acquisition guard. Cannot be moved to another thread or CPU.
pub type RawSpinRwLockReadGuard<'a, T> = RawSpinRwLockReadGuardBase<'a, (), T>;
/// IRQ-save acquisition guard. Releases the lock before restoring context.
#[cfg(feature = "context")]
pub type RawSpinRwLockIrqSaveReadGuard<'a, T> =
    RawSpinRwLockReadGuardBase<'a, PreemptIrqSaveGuard, T>;
/// Raw acquisition guard. The caller continues to supply context exclusion.
pub type RawSpinRwLockUnpinnedReadGuard<'a, T> = RawSpinRwLockReadGuardBase<'a, RawGuardScope, T>;

/// Owned RAII acquisition, with a path-specific context scope.
pub struct RawSpinRwLockReadGuardBase<'a, C, T: ?Sized> {
    lock: &'a RawSpinRwLock<T>,
    state: Option<ReadState>,
    unlock: unsafe fn(&RwLockStorage, ReadState),
    // This drops after the Drop body, including if provider unlock unwinds.
    _scope: C,
    _not_send: PhantomData<*mut ()>,
}

impl<'a, C, T: ?Sized> RawSpinRwLockReadGuardBase<'a, C, T> {
    fn new(
        lock: &'a RawSpinRwLock<T>,
        state: ReadState,
        unlock: unsafe fn(&RwLockStorage, ReadState),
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

impl<C, T: ?Sized> Drop for RawSpinRwLockReadGuardBase<'_, C, T> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            // SAFETY: only the matching acquisition creates this guard and
            // selects its release function; the context scope is still live.
            unsafe { (self.unlock)(&self.lock.core.storage, state) };
        }
    }
}

impl<C, T: ?Sized> Deref for RawSpinRwLockReadGuardBase<'_, C, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this live guard excludes concurrent writers.
        unsafe { &*self.lock.data.get() }
    }
}

/// Ordinary acquisition guard. Cannot be moved to another thread or CPU.
pub type RawSpinRwLockWriteGuard<'a, T> = RawSpinRwLockWriteGuardBase<'a, (), T>;
/// IRQ-save acquisition guard. Releases the lock before restoring context.
#[cfg(feature = "context")]
pub type RawSpinRwLockIrqSaveWriteGuard<'a, T> =
    RawSpinRwLockWriteGuardBase<'a, PreemptIrqSaveGuard, T>;
/// Raw acquisition guard. The caller continues to supply context exclusion.
pub type RawSpinRwLockUnpinnedWriteGuard<'a, T> = RawSpinRwLockWriteGuardBase<'a, RawGuardScope, T>;

/// Owned RAII acquisition, with a path-specific context scope.
pub struct RawSpinRwLockWriteGuardBase<'a, C, T: ?Sized> {
    lock: &'a RawSpinRwLock<T>,
    state: Option<WriteState>,
    unlock: unsafe fn(&RwLockStorage, WriteState),
    // This drops after the Drop body, including if provider unlock unwinds.
    _scope: C,
    _not_send: PhantomData<*mut ()>,
}

impl<'a, C, T: ?Sized> RawSpinRwLockWriteGuardBase<'a, C, T> {
    fn new(
        lock: &'a RawSpinRwLock<T>,
        state: WriteState,
        unlock: unsafe fn(&RwLockStorage, WriteState),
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

impl<C, T: ?Sized> Drop for RawSpinRwLockWriteGuardBase<'_, C, T> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            // SAFETY: only the matching acquisition creates this guard and
            // selects its release function; the context scope is still live.
            unsafe { (self.unlock)(&self.lock.core.storage, state) };
        }
    }
}

impl<C, T: ?Sized> Deref for RawSpinRwLockWriteGuardBase<'_, C, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this live guard excludes concurrent writers.
        unsafe { &*self.lock.data.get() }
    }
}

impl<C, T: ?Sized> DerefMut for RawSpinRwLockWriteGuardBase<'_, C, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the bound provider grants unique access for this acquisition.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl RwLockStorage {
    /// Borrows the native atomic word.
    ///
    /// # Safety
    /// The active provider must use the const-ready native representation
    /// and must never install an erased backend in this object.
    #[doc(hidden)]
    pub unsafe fn native(&self) -> &AtomicUsize {
        // SAFETY: the native provider preserves the const-ready atomic.
        unsafe { self.0.native() }
    }
}

struct LockCore {
    storage: RwLockStorage,
    metadata: LockMetadata,
}

impl LockCore {
    fn addr(&self) -> usize {
        core::ptr::from_ref(self).addr()
    }

    #[track_caller]
    fn request(&self, policy: RwLockPolicy, subclass: u32) -> RwLockRequest<'_> {
        RwLockRequest {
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
        rw_lock_ops::destroy(&mut self.storage);
    }
}
