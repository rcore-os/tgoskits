// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Modeset locks and the transaction that owns their intrusive links.

use core::sync::atomic::AtomicBool;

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
#[derive(Default)]
pub struct DrmModesetLock {
    pub(crate) mutex: Mutex,
    pub(crate) state: spin::Mutex<Contention>,
    pub(crate) head: ListHead,
}
