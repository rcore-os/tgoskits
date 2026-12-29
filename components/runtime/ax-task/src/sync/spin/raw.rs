//! Native locks for foreign interfaces with separate acquire/release calls.

use core::cell::UnsafeCell;

use super::base::{BaseSpinLock, BaseSpinLockGuard};
use crate::sync::context::{GuardState, PreemptIrqSaveState};

/// Split-phase lock for an adapter that cannot store a borrowing guard.
/// The native lock owns the lock word and lockdep state, even on one CPU.
pub struct BaseRawSpinLock<G: GuardState> {
    lock: BaseSpinLock<G, ()>,
    state: UnsafeCell<Option<G::State>>,
}

// SAFETY: Only the exclusive owner can install or consume the saved CPU state.
// The adapter requires release on the acquiring CPU and in the same context.
unsafe impl<G: GuardState> Sync for BaseRawSpinLock<G> {}

impl<G: GuardState> BaseRawSpinLock<G> {
    /// Creates an unlocked backend at the adapter's class declaration.
    #[track_caller]
    pub const fn new() -> Self {
        Self {
            lock: BaseSpinLock::new(()),
            state: UnsafeCell::new(None),
        }
    }

    fn retain(&self, guard: BaseSpinLockGuard<'_, G, ()>) {
        // SAFETY: only this private method receives the native owner guard.
        unsafe { *self.state.get() = Some(guard.into_state()) };
    }

    /// Acquires and retains the context until the matching release.
    #[track_caller]
    pub fn lock(&self) {
        self.retain(self.lock.lock());
    }

    /// Attempts acquisition without changing the live owner's state on failure.
    #[track_caller]
    pub fn try_lock(&self) -> bool {
        let Some(guard) = self.lock.try_lock() else {
            return false;
        };
        self.retain(guard);
        true
    }

    /// Returns an advisory snapshot.
    pub fn is_locked(&self) -> bool {
        self.lock.is_locked()
    }

    /// Releases ownership before restoring the saved execution context.
    ///
    /// # Safety
    /// Call once per successful acquisition on the acquiring CPU and task,
    /// in reverse acquisition order, after all protected borrows have ended.
    pub unsafe fn unlock(&self) {
        // SAFETY: this owner exclusively consumes its saved state before
        // publishing the unlocked word to the next owner.
        let state = unsafe { (*self.state.get()).take() }.expect("missing owner state");
        // SAFETY: retain transferred exactly one native guard to this caller.
        unsafe { self.lock.force_unlock() };
        G::release(state);
    }
}

impl<G: GuardState> Default for BaseRawSpinLock<G> {
    #[track_caller]
    fn default() -> Self {
        Self::new()
    }
}

/// Split-phase IRQ-save protocol for trap and hard-IRQ integrations.
/// Ordinary callers should use the scoped guard of [`super::RawSpinLock::lock_irqsave`].
pub type RawSpinLockIrqSaveBackend = BaseRawSpinLock<PreemptIrqSaveState>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::context::RawState;

    #[test]
    fn failed_try_preserves_exclusive_owner_on_every_cpu_count() {
        let lock = BaseRawSpinLock::<RawState>::new();
        lock.lock();
        assert!(
            !lock.try_lock(),
            "a second owner would overwrite the saved context"
        );
        // SAFETY: the only successful acquisition belongs to this thread.
        unsafe { lock.unlock() };
        assert!(lock.try_lock());
        // SAFETY: release the successful retry above.
        unsafe { lock.unlock() };
    }
}
