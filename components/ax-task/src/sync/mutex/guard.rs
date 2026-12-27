//! Safe task-owned access to the scheduler's PI mutex.

use core::{
    cell::UnsafeCell,
    fmt,
    marker::PhantomData,
    ops::{Deref, DerefMut},
};

use super::{LockSubclass, MonotonicDeadline, MutexBackend, PiWaitError};

/// A non-recursive sleeping mutex with priority inheritance.
///
/// A blocking acquisition requires sleepable task context. Contention joins
/// the scheduler's PI queue. The initializing call site defines the lock class.
pub struct Mutex<T: ?Sized> {
    gate: MutexBackend,
    data: UnsafeCell<T>,
}

// SAFETY: moving the lock transfers its data; shared access to the data is
// exclusive to the current PI owner. A new owner may run on a different CPU.
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}

/// Exclusive access owned by the acquiring task until the guard is dropped.
///
/// ```compile_fail
/// fn require_send<T: Send>() {}
/// require_send::<ax_task::sync::MutexGuard<'static, ()>>();
/// ```
#[must_use = "dropping the guard immediately releases the mutex"]
pub struct MutexGuard<'a, T: ?Sized> {
    mutex: &'a Mutex<T>,
    _not_send: PhantomData<*mut ()>,
}

impl<T> Mutex<T> {
    /// Creates an unlocked mutex.
    #[track_caller]
    pub const fn new(value: T) -> Self {
        Self {
            gate: MutexBackend::new(),
            data: UnsafeCell::new(value),
        }
    }

    #[track_caller]
    pub(in crate::sync) const fn new_rt(value: T) -> Self {
        Self {
            gate: MutexBackend::new_rt_lock(),
            data: UnsafeCell::new(value),
        }
    }

    /// Consumes this mutex and returns its value.
    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

impl<T: ?Sized> Mutex<T> {
    /// Acquires exclusive access, waiting if necessary.
    #[track_caller]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.lock_nested(0)
    }

    /// Acquires a structurally nested lock in the specified lockdep subclass.
    #[track_caller]
    pub fn lock_nested(&self, subclass: LockSubclass) -> MutexGuard<'_, T> {
        #[cfg(feature = "lockdep")]
        self.gate.lock_nested(subclass);
        #[cfg(not(feature = "lockdep"))]
        {
            let _ = subclass;
            self.gate.lock_pi();
        }
        MutexGuard {
            mutex: self,
            _not_send: PhantomData,
        }
    }

    /// Attempts exclusive access without waiting. Hard IRQs cannot own PI locks.
    #[track_caller]
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        #[cfg(feature = "lockdep")]
        let acquired = self.gate.try_lock_nested(0);
        #[cfg(not(feature = "lockdep"))]
        let acquired = self.gate.try_lock_pi();
        acquired.then(|| MutexGuard {
            mutex: self,
            _not_send: PhantomData,
        })
    }

    /// Acquires until one absolute deadline. An already published handoff wins.
    #[track_caller]
    pub fn lock_until(
        &self,
        deadline: MonotonicDeadline,
    ) -> Result<MutexGuard<'_, T>, PiWaitError> {
        self.lock_interruptible_until(Some(deadline), || false)
    }

    /// Waits until ownership or interruption. An interruption publisher must
    /// wake the sleeping task as well as making the predicate true.
    #[track_caller]
    pub fn lock_interruptible(
        &self,
        should_interrupt: impl FnMut() -> bool,
    ) -> Result<MutexGuard<'_, T>, PiWaitError> {
        self.lock_interruptible_until(None, should_interrupt)
    }

    /// Combines interruptible acquisition with an optional absolute deadline.
    /// A published ownerless handoff wins over interruption or timeout.
    #[track_caller]
    pub fn lock_interruptible_until(
        &self,
        deadline: Option<MonotonicDeadline>,
        should_interrupt: impl FnMut() -> bool,
    ) -> Result<MutexGuard<'_, T>, PiWaitError> {
        #[cfg(feature = "lockdep")]
        self.gate
            .lock_interruptible_nested(deadline, 0, should_interrupt)?;
        #[cfg(not(feature = "lockdep"))]
        self.gate
            .lock_pi_interruptible(deadline, should_interrupt)?;
        Ok(MutexGuard {
            mutex: self,
            _not_send: PhantomData,
        })
    }

    /// Returns whether the calling task owns this mutex.
    pub fn is_owned_by_current(&self) -> bool {
        self.gate.is_owned_by_current()
    }

    /// Returns an advisory snapshot, without attempting acquisition.
    pub fn is_locked(&self) -> bool {
        self.gate.algorithm().is_locked()
    }

    /// Returns exclusive access through an exclusive borrow.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Releases a forgotten guard at a split lock/unlock ABI boundary.
    ///
    /// # Safety
    /// The calling task must own exactly one forgotten acquisition. No
    /// reference derived from that guard may still be live.
    pub unsafe fn force_unlock(&self) {
        #[cfg(feature = "lockdep")]
        super::lockdep::release(&self.gate);
        // SAFETY: the caller transfers its one PI owner token back here.
        unsafe { self.gate.unlock_pi() }
    }
}

impl<T: Default> Default for Mutex<T> {
    #[track_caller]
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for Mutex<T> {
    #[track_caller]
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for Mutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.try_lock() {
            Some(guard) => f.debug_tuple("Mutex").field(&&*guard).finish(),
            None => f.write_str("Mutex(<locked>)"),
        }
    }
}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: this guard retains exclusive ownership for the borrow.
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: there is one guard and it is exclusively borrowed.
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for MutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        // SAFETY: this task-bound guard owns a single acquisition and its
        // borrows have ended. Drop consumes that ownership exactly once.
        unsafe { self.mutex.force_unlock() }
    }
}
