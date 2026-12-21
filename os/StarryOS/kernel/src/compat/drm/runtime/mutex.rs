// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Linux-shaped mutex entry points backed by the scheduler PI mutex.
//!
//! The C-shaped entry points deliberately keep no DRM owner word or waiter
//! list. The only lock state is the `ax_task` PI mutex; raw unlock is used only
//! at the ABI boundary where Linux passes a lock pointer instead of a guard.

use core::mem;

use lock_api::RawMutex;

use ax_task::sync::{InterruptibleMutexExt, Mutex as PiMutex, PiWaitError};

use crate::compat::drm::runtime::{signal, types::Mutex};

impl Mutex {
    /// Creates an unlocked scheduler-owned PI mutex.
    pub const fn new() -> Self {
        Self {
            inner: PiMutex::new(()),
        }
    }

    /// Acquires this mutex and returns a scoped guard.
    pub fn lock(&self) -> ax_task::sync::MutexGuard<'_, ()> {
        self.inner.lock()
    }

    fn raw(&self) -> &ax_task::sync::MutexBackend {
        // SAFETY: `PiMutex::raw` is used only for the matching ABI operation;
        // the returned backend does not outlive this mutex.
        unsafe { self.inner.raw() }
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
    // SAFETY: the caller retains the mutex during the non-blocking attempt.
    unsafe { (*mutex).raw() }.try_lock()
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
    let deadline = None;
    // SAFETY: the caller retains the lock for the matching unlock.
    let result = unsafe { &*mutex }.inner.lock_interruptible_until(deadline, signal::signal_pending_current);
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

/// # Safety
/// `mutex` points to a live initialized mutex held by the current task.
pub unsafe fn mutex_unlock(mutex: *const Mutex) {
    // SAFETY: this is the matching raw release for `mutex_lock`; no guard is
    // constructed or dropped after the raw unlock.
    unsafe { <ax_task::sync::MutexBackend as lock_api::RawMutex>::unlock((*mutex).raw()) };
}

/// # Safety
/// `mutex` points to a live initialized mutex.
pub unsafe fn mutex_is_locked(mutex: *const Mutex) -> bool {
    // SAFETY: diagnostic snapshot of a live lock.
    unsafe { (*mutex).raw() }.is_locked()
}
