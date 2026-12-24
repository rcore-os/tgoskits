//! Sleeping mutex adapter for third-party crates parameterized by [`RawMutex`].
//!
//! Use this only in a preemptible task context with a runtime installed.
//! Both acquisition and release can interact with the scheduler. A foreign
//! library that acquires locks in IRQ context needs its own integration.
//!
//! ```
//! use core::panic::Location;
//!
//! use ax_lock_api::{MutexClass, RawMutex, SleepingMutexAdapter};
//!
//! enum Queue {}
//! impl MutexClass for Queue {
//!     const SITE: &'static Location<'static> = Location::caller();
//! }
//!
//! // A generic library accepts the adapter without knowing about ax-sync.
//! fn check_backend<R: RawMutex>() {}
//! check_backend::<SleepingMutexAdapter<Queue>>();
//! ```

#![no_std]

use core::{marker::PhantomData, mem, panic::Location};

pub use lock_api::RawMutex;

/// A logical lock class for libraries whose constructors use [`RawMutex::INIT`].
///
/// Define the site on a distinct line for each independently nested role.
/// All instances of the same role share its key. If a library uses one raw
/// type for multiple nested roles it must first expose separate constructors
/// or type parameters for them.
pub trait MutexClass {
    /// Use `Location::caller()` at the class declaration, never the first lock.
    const SITE: &'static Location<'static>;
}

/// A third-party mutex bound to the sleeping PI backend for class `C`.
pub type Mutex<C, T> = lock_api::Mutex<SleepingMutexAdapter<C>, T>;

/// A non-recursive, task-owned sleeping mutex for a foreign library.
/// The class marker has no runtime storage and grants no access to the data.
pub struct SleepingMutexAdapter<C> {
    owner: ax_sync::Mutex<()>,
    class: PhantomData<fn() -> C>,
}

// SAFETY: The native mutex grants one owner. A successful acquisition transfers
// its guard's release obligation to the foreign mutex's non-Send guard.
unsafe impl<C: MutexClass> RawMutex for SleepingMutexAdapter<C> {
    const INIT: Self = Self {
        owner: ax_sync::Mutex::new_with_class((), C::SITE),
        class: PhantomData,
    };

    type GuardMarker = lock_api::GuardNoSend;

    #[track_caller]
    fn lock(&self) {
        mem::forget(self.owner.lock());
    }

    #[track_caller]
    fn try_lock(&self) -> bool {
        let Some(guard) = self.owner.try_lock() else {
            return false;
        };
        mem::forget(guard);
        true
    }

    unsafe fn unlock(&self) {
        // SAFETY: RawMutex pairs this call on the owning task with exactly
        // one forgotten native guard. No references to the unit value escape.
        unsafe { self.owner.force_unlock() };
    }

    fn is_locked(&self) -> bool {
        self.owner.is_locked()
    }
}
