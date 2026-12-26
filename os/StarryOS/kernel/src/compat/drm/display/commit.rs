// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Ownership of a modeset transaction, including deferred completion.

use alloc::sync::Arc;
use core::{cell::UnsafeCell, mem::offset_of};

use crate::compat::drm::{
    display::{
        atomic::{drm_atomic_check_only, drm_atomic_commit_clear},
        atomic_helper::commit_tail,
        atomic_types::DrmAtomicCommit,
    },
    runtime::{
        config::EOPNOTSUPP,
        workqueue::{WorkItem, queue_work},
    },
    session::{
        device_types::DrmDevice,
        drv::{drm_dev_get, drm_dev_put},
    },
};

/// Keeps the transaction and device alive through validation and submission.
/// Only a nonblocking commit transfers a second reference to the work queue.
pub struct Commit(Arc<Storage>);

struct Storage {
    state: UnsafeCell<DrmAtomicCommit>,
    work: UnsafeCell<WorkItem>,
}

impl Commit {
    /// Allocate fixed plane and CRTC slots. Connector slots grow on hotplug.
    ///
    /// # Safety
    /// The caller holds a live device with a stable plane and CRTC topology.
    pub unsafe fn new(dev: *mut DrmDevice) -> Option<Self> {
        // SAFETY: The caller retains the device throughout initialization.
        let config = unsafe { &dev.as_ref()?.mode_config };
        let crtcs = usize::try_from(config.num_crtc).ok()?;
        let planes = usize::try_from(config.num_total_plane).ok()?;
        let mut state = DrmAtomicCommit::new(dev);
        state.crtcs.try_reserve_exact(crtcs).ok()?;
        state.planes.try_reserve_exact(planes).ok()?;
        state.crtcs.resize_with(crtcs, Default::default);
        state.planes.resize_with(planes, Default::default);
        // SAFETY: Storage releases the reference even if Arc allocation fails.
        unsafe { drm_dev_get(dev) };
        let storage = Storage {
            state: UnsafeCell::new(state),
            work: UnsafeCell::new(WorkItem::new(complete)),
        };
        Arc::try_new(storage).ok().map(Self)
    }

    /// A borrowed pointer for callbacks. Mutation requires modeset ownership
    /// before submission or exclusive access by the completion worker.
    pub fn as_ptr(&self) -> *mut DrmAtomicCommit {
        self.0.state.get()
    }

    /// Validate and submit the prepared transaction.
    ///
    /// # Safety
    /// The caller holds the relevant modeset locks and has not yet published
    /// this commit. After successful submission the caller may only release it.
    pub unsafe fn submit(&self, nonblock: bool) -> i32 {
        let state = self.as_ptr();
        // SAFETY: Validation runs under the caller's modeset locks. Storage
        // keeps the device and driver callbacks live across the call.
        unsafe {
            let ret = drm_atomic_check_only(state);
            if ret != 0 {
                return ret;
            }
            let dev = (*state).dev;
            let Some(submit) = (*dev)
                .mode_config
                .funcs
                .as_ref()
                .and_then(|f| f.atomic_commit)
            else {
                return -EOPNOTSUPP;
            };
            submit(self, nonblock)
        }
    }

    /// # Safety
    /// Called once after state publication. The worker owns completion from
    /// this point, even if it runs before the submitting thread returns.
    pub(crate) unsafe fn queue(&self) {
        let storage = Arc::into_raw(Arc::clone(&self.0));
        // SAFETY: The transferred reference pins the embedded work item until
        // complete takes it back. No other producer can queue this commit.
        if !unsafe { queue_work(UnsafeCell::raw_get(core::ptr::addr_of!((*storage).work))) } {
            // SAFETY: An already queued item retains its own reference. The
            // queue did not accept this one.
            unsafe { drop(Arc::from_raw(storage)) };
        }
    }
}

/// # Safety
/// The work queue detached this item and transferred its reference to us.
unsafe fn complete(work: *mut WorkItem) {
    // SAFETY: UnsafeCell is transparent. This reverses the projection in
    // Commit::queue and consumes exactly one Arc::into_raw reference.
    let storage =
        unsafe { Arc::from_raw(work.byte_sub(offset_of!(Storage, work)).cast::<Storage>()) };
    // SAFETY: The submitter published the swapped state before queueing.
    unsafe { commit_tail(storage.state.get()) };
}

impl Drop for Storage {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        let dev = state.dev;
        // SAFETY: Neither the submitter nor the worker retains this storage.
        // Destroy the object states while their device is still live.
        unsafe {
            drm_atomic_commit_clear(state);
            drm_dev_put(dev);
        }
    }
}
