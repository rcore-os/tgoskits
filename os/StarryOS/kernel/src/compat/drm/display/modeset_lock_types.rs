// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Modeset locks and the transaction that owns their intrusive links.

use core::sync::atomic::AtomicBool;

#[cfg(any(not(test), axtest))]
use ax_task::sync::WaitQueue;

use crate::compat::drm::runtime::types::{ListHead, Mutex};

#[derive(Default)]
pub struct DrmModesetAcquireCtx {
    pub(crate) stamp: u64,
    pub(crate) wounded: AtomicBool,
    pub(crate) next: *mut DrmModesetAcquireCtx,
    pub(crate) contended: *mut DrmModesetLock,
    pub(crate) locked: ListHead,
    pub(crate) interruptible: bool,
}

#[derive(Default)]
pub(crate) struct Contention {
    pub owner: *mut DrmModesetAcquireCtx,
    pub waiters: *mut DrmModesetAcquireCtx,
}

#[repr(C)]
pub struct DrmModesetLock {
    pub(crate) mutex: Mutex,
    pub(crate) state: ax_task::sync::RawSpinLock<Contention>,
    pub(crate) head: ListHead,
    #[cfg(any(not(test), axtest))]
    pub(crate) waiters: WaitQueue,
}

impl Default for DrmModesetLock {
    fn default() -> Self {
        Self {
            mutex: Mutex::new(),
            state: ax_task::sync::RawSpinLock::new(Contention::default()),
            head: ListHead::default(),
            #[cfg(any(not(test), axtest))]
            waiters: WaitQueue::new(),
        }
    }
}
