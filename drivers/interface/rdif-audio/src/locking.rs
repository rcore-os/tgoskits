//! Task-side serialization for shared PCM state.

use core::ops::DerefMut;

/// Selects the platform's mutex for the private state of each audio driver.
///
/// Only task owners issue control and data operations. Hardware IRQ handlers
/// must acknowledge events without acquiring any of these mutexes.
pub trait AudioLocks: 'static {
    /// A non-recursive, sleepable mutex. Its guard stays with the acquiring task.
    type Mutex<T: Send + 'static>: TaskMutex<T>;
}

/// Exclusive access to state shared between control and data owners.
///
/// Unlock on guard drop must publish mutations to the next successful locker.
/// Keep construction and acquisition locations intact for lock diagnostics.
pub trait TaskMutex<T>: Send + Sync + 'static {
    /// Scoped access to the protected value.
    type Guard<'a>: DerefMut<Target = T>
    where
        Self: 'a;

    /// Takes ownership of the initial state.
    #[track_caller]
    fn new(value: T) -> Self;

    /// Acquires the mutex in a context that permits blocking.
    #[track_caller]
    fn lock(&self) -> Self::Guard<'_>;

    /// Returns immediately when another owner is active, without waiting or
    /// changing the current owner's state.
    #[track_caller]
    fn try_lock(&self) -> Option<Self::Guard<'_>>;
}

#[cfg(all(feature = "host-test", not(target_os = "none")))]
mod host {
    extern crate std;

    use std::sync::{Mutex, MutexGuard, TryLockError};

    use super::{AudioLocks, TaskMutex};

    /// Blocking host mutexes for driver tests without a kernel scheduler.
    pub struct HostAudioLocks;

    impl AudioLocks for HostAudioLocks {
        type Mutex<T: Send + 'static> = Mutex<T>;
    }

    impl<T: Send + 'static> TaskMutex<T> for Mutex<T> {
        type Guard<'a> = MutexGuard<'a, T>;

        fn new(value: T) -> Self {
            Mutex::new(value)
        }

        fn lock(&self) -> Self::Guard<'_> {
            Mutex::lock(self).expect("audio task mutex poisoned")
        }

        fn try_lock(&self) -> Option<Self::Guard<'_>> {
            match Mutex::try_lock(self) {
                Ok(guard) => Some(guard),
                Err(TryLockError::WouldBlock) => None,
                Err(TryLockError::Poisoned(_)) => panic!("audio task mutex poisoned"),
            }
        }
    }
}

#[cfg(all(feature = "host-test", not(target_os = "none")))]
pub use host::HostAudioLocks;
