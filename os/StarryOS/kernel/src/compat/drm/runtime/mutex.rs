// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Task-owned sleepable locks for DRM requests.

use core::{marker::PhantomData, sync::atomic::Ordering};

use crate::compat::drm::runtime::types::Mutex;

fn task_id() -> usize {
    crate::compat::drm::runtime::worker::current_task_id()
        .and_then(|id| usize::try_from(id).ok())
        .filter(|id| *id != 0)
        .expect("mutex requires a current task")
}

/// A scoped acquisition belongs to the current task.
#[must_use]
pub struct MutexGuard<'a> {
    mutex: &'a Mutex,
    local: PhantomData<*mut ()>,
}

impl Drop for MutexGuard<'_> {
    fn drop(&mut self) {
        self.mutex.release();
    }
}

impl Mutex {
    /// Acquire the mutex until the guard leaves scope.
    pub fn lock(&self) -> MutexGuard<'_> {
        self.acquire(false).expect("uninterruptible mutex wait");
        MutexGuard {
            mutex: self,
            local: PhantomData,
        }
    }

    fn acquire(&self, interruptible: bool) -> Result<(), i32> {
        assert!(
            crate::compat::drm::runtime::worker::can_block_current(),
            "mutex wait outside task context"
        );
        let task = task_id();
        let interrupted =
            || interruptible && crate::compat::drm::runtime::signal::signal_pending_current();
        loop {
            match self
                .owner
                .compare_exchange(0, task, Ordering::Acquire, Ordering::Relaxed)
            {
                Ok(_) => return Ok(()),
                Err(owner) if owner == task => panic!("recursive mutex lock"),
                Err(_) if interrupted() => return Err(-crate::compat::drm::runtime::config::EINTR),
                Err(_) => {
                    crate::compat::drm::runtime::wait::wait_timeout_until(
                        interruptible.then_some(10_000_000),
                        &|| self.owner.load(Ordering::Acquire) == 0 || interrupted(),
                    );
                }
            }
        }
    }

    fn release(&self) {
        self.owner
            .compare_exchange(task_id(), 0, Ordering::Release, Ordering::Relaxed)
            .expect("mutex unlocked by a non-owner");
        crate::compat::drm::runtime::wait::wake_all();
    }
}

/// # Safety
/// The caller exclusively owns writable mutex storage.
pub unsafe fn mutex_init(mutex: *mut Mutex) {
    // SAFETY: The mutex has not yet been published.
    unsafe { mutex.write(Mutex::default()) };
}

/// # Safety
/// The initialized mutex remains live through the matching unlock on success.
pub unsafe fn mutex_trylock(mutex: *const Mutex) -> bool {
    let Some(task) = crate::compat::drm::runtime::worker::current_task_id()
        .and_then(|id| usize::try_from(id).ok())
        .filter(|id| *id != 0)
    else {
        return false;
    };
    // SAFETY: The caller retains the mutex throughout acquisition.
    unsafe { &*mutex }
        .owner
        .compare_exchange(0, task, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

/// # Safety
/// The caller retains the initialized mutex through the matching unlock.
pub unsafe fn mutex_lock(mutex: *const Mutex) {
    // SAFETY: The caller keeps the lock alive for the duration of the wait.
    unsafe { &*mutex }
        .acquire(false)
        .expect("uninterruptible mutex wait");
}

/// # Safety
/// The caller retains the initialized mutex through the matching unlock on success.
pub unsafe fn mutex_lock_interruptible(mutex: *const Mutex) -> i32 {
    // SAFETY: The caller keeps the lock alive for the duration of the wait.
    unsafe { &*mutex }.acquire(true).err().unwrap_or(0)
}

/// # Safety
/// The current task holds the live mutex and has finished accessing its data.
pub unsafe fn mutex_unlock(mutex: *const Mutex) {
    // SAFETY: Ownership keeps this mutex alive until it is released.
    unsafe { &*mutex }.release();
}

/// # Safety
/// The mutex remains initialized throughout the query.
pub unsafe fn mutex_is_locked(mutex: *const Mutex) -> bool {
    // SAFETY: The caller retains the mutex until the atomic read completes.
    unsafe { &*mutex }.owner.load(Ordering::Acquire) != 0
}
