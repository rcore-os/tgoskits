// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Linux-shaped mutex entry points backed by scheduler PI in the kernel.
//! Host tests use the same acquisition API without requiring kernel tasks.

use core::mem;

#[cfg(any(not(test), axtest))]
use ax_task::sync::{InterruptibleMutexExt, Mutex as PiMutex, PiWaitError};
#[cfg(any(not(test), axtest))]
use lock_api::RawMutex;

use crate::compat::drm::runtime::{signal, types::Mutex};
#[cfg(all(test, not(axtest)))]
use crate::compat::drm::test_support::{host_wait_timeout_until, host_wake_all};

#[cfg(any(not(test), axtest))]
pub type MutexGuard<'a> = ax_task::sync::MutexGuard<'a, ()>;

impl Mutex {
    /// Creates an unlocked mutex for the active runtime.
    pub const fn new() -> Self {
        Self {
            #[cfg(any(not(test), axtest))]
            inner: PiMutex::new(()),
            #[cfg(all(test, not(axtest)))]
            inner: spin::Mutex::new(()),
        }
    }

    /// Acquires this mutex and returns a scoped guard.
    #[cfg(any(not(test), axtest))]
    pub fn lock(&self) -> MutexGuard<'_> {
        self.inner.lock()
    }

    #[cfg(any(not(test), axtest))]
    fn raw(&self) -> &ax_task::sync::MutexBackend {
        // SAFETY: `PiMutex::raw` is used only for the matching ABI operation;
        // the returned backend does not outlive this mutex.
        unsafe { self.inner.raw() }
    }
}

/// Releases a scoped host lock before waking any blocked acquisitions.
#[cfg(all(test, not(axtest)))]
pub struct MutexGuard<'a>(Option<spin::MutexGuard<'a, ()>>);

#[cfg(all(test, not(axtest)))]
impl Drop for MutexGuard<'_> {
    fn drop(&mut self) {
        drop(self.0.take());
        host_wake_all();
    }
}

#[cfg(all(test, not(axtest)))]
impl Mutex {
    /// Acquires this mutex and returns a scoped guard.
    pub fn lock(&self) -> MutexGuard<'_> {
        self.lock_host(|| false)
            .expect("non-interruptible host mutex acquisition")
    }

    fn lock_host(&self, interrupted: impl Fn() -> bool) -> Option<MutexGuard<'_>> {
        loop {
            if let Some(guard) = self.inner.try_lock() {
                return Some(MutexGuard(Some(guard)));
            }
            if interrupted() {
                return None;
            }
            // The host provider rechecks the predicate against its wake
            // generation before parking. Ownership still comes from try_lock.
            host_wait_timeout_until(None, &|| !self.inner.is_locked() || interrupted());
        }
    }
}

impl Default for Mutex {
    fn default() -> Self {
        Self::new()
    }
}

/// # Safety
/// The caller exclusively owns writable mutex storage which has not been
/// published to another task.
pub unsafe fn mutex_init(mutex: *mut Mutex) {
    // SAFETY: initialization is exclusive and replaces the old private state.
    unsafe { mutex.write(Mutex::new()) };
}

/// # Safety
/// `mutex` points to a live initialized mutex.
pub unsafe fn mutex_trylock(mutex: *const Mutex) -> bool {
    #[cfg(any(not(test), axtest))]
    {
        // SAFETY: the caller retains the mutex during the non-blocking attempt.
        unsafe { (*mutex).raw() }.try_lock()
    }
    #[cfg(all(test, not(axtest)))]
    {
        // SAFETY: the initialized mutex remains live across acquisition.
        let Some(guard) = (unsafe { &*mutex }).inner.try_lock() else {
            return false;
        };
        mem::forget(guard);
        true
    }
}

/// # Safety
/// `mutex` points to a live initialized mutex and the caller may block.
pub unsafe fn mutex_lock(mutex: *const Mutex) {
    // SAFETY: the caller retains the lock for the matching unlock.
    let guard = unsafe { &*mutex }.lock();
    mem::forget(guard);
}

/// # Safety
/// `mutex` points to a live initialized mutex and the caller may block.
pub unsafe fn mutex_lock_interruptible(mutex: *const Mutex) -> i32 {
    #[cfg(any(not(test), axtest))]
    {
        let deadline = None;
        // SAFETY: the caller retains the lock for the matching unlock.
        let result = unsafe { &*mutex }
            .inner
            .lock_interruptible_until(deadline, signal::signal_pending_current);
        match result {
            Ok(guard) => {
                mem::forget(guard);
                0
            }
            Err(PiWaitError::Interrupted) => -crate::compat::drm::runtime::config::EINTR,
            Err(PiWaitError::TimedOut) => -crate::compat::drm::runtime::config::ETIMEDOUT,
            Err(PiWaitError::Task(_)) => -crate::compat::drm::runtime::config::EAGAIN,
        }
    }
    #[cfg(all(test, not(axtest)))]
    {
        // SAFETY: the initialized mutex remains live for the matching unlock.
        match (unsafe { &*mutex }).lock_host(signal::signal_pending_current) {
            Some(guard) => {
                mem::forget(guard);
                0
            }
            None => -crate::compat::drm::runtime::config::EINTR,
        }
    }
}

/// # Safety
/// `mutex` points to a live initialized mutex held by the current task.
pub unsafe fn mutex_unlock(mutex: *const Mutex) {
    #[cfg(any(not(test), axtest))]
    // SAFETY: this is the matching raw release for `mutex_lock`; no guard is
    // constructed or dropped after the raw unlock.
    unsafe {
        <ax_task::sync::MutexBackend as lock_api::RawMutex>::unlock((*mutex).raw())
    };
    #[cfg(all(test, not(axtest)))]
    {
        // SAFETY: the current task owns the leaked ABI acquisition and no
        // scoped guard will release it later.
        unsafe { (*mutex).inner.force_unlock() };
        host_wake_all();
    }
}

/// # Safety
/// `mutex` points to a live initialized mutex.
pub unsafe fn mutex_is_locked(mutex: *const Mutex) -> bool {
    #[cfg(any(not(test), axtest))]
    {
        // SAFETY: diagnostic snapshot of a live lock.
        unsafe { (*mutex).raw() }.is_locked()
    }
    #[cfg(all(test, not(axtest)))]
    {
        // SAFETY: the initialized mutex remains live during this observation.
        unsafe { (*mutex).inner.is_locked() }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use super::{Mutex, mutex_init, mutex_lock_interruptible, mutex_trylock, mutex_unlock};
    use crate::compat::drm::{runtime::config::EINTR, test_support::with_task_policy};

    #[test]
    fn c_entries_share_scoped_mutex_and_cancel_contended_acquisition() {
        let mut mutex = Mutex::new();
        // SAFETY: The test owns the unused mutex exclusively.
        unsafe { mutex_init(&raw mut mutex) };
        let guard = mutex.lock();
        let (send, receive) = mpsc::channel();
        let result = std::thread::scope(|scope| {
            let mutex = &mutex;
            scope.spawn(move || {
                // SAFETY: The scoped thread cannot outlive the initialized
                // mutex. Release the lock on this thread if acquired.
                let result = unsafe {
                    let result = with_task_policy(false, true, || mutex_lock_interruptible(mutex));
                    if result == 0 {
                        mutex_unlock(mutex);
                    }
                    result
                };
                send.send(result).unwrap();
            });
            let result = receive.recv_timeout(Duration::from_secs(2));
            // Release even on timeout so broken interruption does not hang
            // the scoped thread join.
            drop(guard);
            result
        });
        assert_eq!(result, Ok(-EINTR));
        // SAFETY: The lock is still live; a successful trylock is paired
        // with an unlock by this thread.
        unsafe {
            assert!(mutex_trylock(&mutex));
            mutex_unlock(&mutex);
        }
    }
}
