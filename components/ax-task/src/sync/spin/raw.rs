//! Raw spin locks that implement [`lock_api::RawMutex`].
//!
//! Unlike [`BaseSpinLock`](super::base::BaseSpinLock), these locks do not own the
//! protected data; they only provide the lock/unlock primitive so they can be
//! plugged into foreign generic code that is parameterised over
//! `lock_api::RawMutex` (for example the `kprobe` crate's `ProbeManager`).
//!
//! The guard semantics still come from a [`GuardState`]: acquiring the lock
//! runs `G::acquire()` (e.g. disabling preemption and local IRQs) *before*
//! spinning, and releasing it restores that state. This matches the behaviour
//! of [`RawSpinLock::lock_irqsave`](super::RawSpinLock::lock_irqsave) and is what makes the lock safe to take
//! from contexts that may be re-entered by interrupts or trap handlers.

#[cfg(feature = "smp")]
use core::sync::atomic::AtomicBool;
use core::{cell::UnsafeCell, marker::PhantomData};

use crate::sync::context::{GuardState, PreemptIrqSaveState};

/// A raw spin lock implementing [`lock_api::RawMutex`], whose critical-section
/// guard behaviour is determined by the [`GuardState`] type parameter `G`.
///
/// On a single-core build (without the `smp` feature) the atomic flag is
/// elided, but `G::acquire()`/`G::release()` are still run so preemption and
/// IRQ state are managed correctly.
pub struct BaseRawSpinLock<G: GuardState> {
    _phantom: PhantomData<G>,

    #[cfg(feature = "smp")]
    locked: AtomicBool,

    // Saved guard state from `G::acquire()`. Only the lock owner writes or
    // reads this slot while the lock is held, so the lack of synchronisation
    // is sound.
    state: UnsafeCell<Option<G::State>>,
}

// The `UnsafeCell<Option<G::State>>` is only ever touched by the thread that
// owns the lock, so the lock as a whole is `Sync`.
unsafe impl<G: GuardState> Sync for BaseRawSpinLock<G> {}

impl<G: GuardState> BaseRawSpinLock<G> {
    /// Creates a new, unlocked raw spin lock.
    pub const fn new() -> Self {
        Self {
            _phantom: PhantomData,
            #[cfg(feature = "smp")]
            locked: AtomicBool::new(false),
            state: UnsafeCell::new(None),
        }
    }

    #[inline]
    fn save_state(&self, state: G::State) {
        // SAFETY: called only by the thread that just acquired the lock.
        unsafe {
            *self.state.get() = Some(state);
        }
    }

    #[inline]
    fn take_state(&self) -> G::State {
        // SAFETY: called only by the thread that currently holds the lock,
        // which is the same thread that stored the state in `lock()`.
        unsafe {
            (*self.state.get())
                .take()
                .expect("raw spinlock unlocked without saved guard state")
        }
    }
}

impl<G: GuardState> Default for BaseRawSpinLock<G> {
    fn default() -> Self {
        Self::new()
    }
}

unsafe impl<G: GuardState + Send + Sync + 'static> lock_api::RawMutex for BaseRawSpinLock<G> {
    const INIT: Self = Self::new();

    type GuardMarker = lock_api::GuardNoSend;

    fn lock(&self) {
        let state = G::acquire();

        #[cfg(feature = "smp")]
        {
            super::atomic::spin_acquire(&self.locked, || {
                super::atomic::spin_try_acquire_weak(&self.locked)
            });
        }

        self.save_state(state);
    }

    fn try_lock(&self) -> bool {
        let state = G::acquire();

        #[cfg(feature = "smp")]
        {
            if !super::atomic::spin_try_acquire_strong(&self.locked) {
                G::release(state);
                return false;
            }
        }

        self.save_state(state);
        true
    }

    unsafe fn unlock(&self) {
        let state = self.take_state();

        #[cfg(feature = "smp")]
        super::atomic::spin_release(&self.locked);

        G::release(state);
    }
}

/// A raw spin lock that disables kernel preemption and local IRQs while held,
/// mirroring [`RawSpinLock::lock_irqsave`](super::RawSpinLock::lock_irqsave) but exposed as a
/// [`lock_api::RawMutex`] for use with foreign generic code.
pub type RawSpinLockIrqSaveBackend = BaseRawSpinLock<PreemptIrqSaveState>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::context::RawState;
    use lock_api::RawMutex;

    #[test]
    fn failed_try_preserves_exclusive_owner_on_every_cpu_count() {
        let lock = BaseRawSpinLock::<RawState>::new();
        lock.lock();
        assert!(!lock.try_lock(), "a second owner would overwrite the saved context");
        // SAFETY: the only successful acquisition belongs to this thread.
        unsafe { lock.unlock() };
        assert!(lock.try_lock());
        // SAFETY: release the successful retry above.
        unsafe { lock.unlock() };
    }
}
