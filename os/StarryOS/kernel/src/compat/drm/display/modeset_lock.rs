// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Wound-wait acquisition for modeset transactions.

use core::{
    mem::offset_of,
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(any(not(test), axtest))]
use crate::compat::drm::runtime::locks::NoPreempt;
#[cfg(all(test, not(axtest)))]
use crate::compat::drm::test_support::{host_wait_timeout_until, host_wake_all};
use crate::compat::drm::{
    display::{
        crtc_types::DrmCrtc,
        mode_object::drm_drv_uses_atomic_modeset,
        modeset_lock_types::{Contention, DrmModesetAcquireCtx, DrmModesetLock},
        plane_types::DrmPlane,
    },
    runtime::{
        assert::warn_on,
        config::{EDEADLK, EINTR},
        list::{init_list_head, list_add, list_del_init, list_empty},
        mutex::{mutex_is_locked, mutex_lock, mutex_trylock, mutex_unlock},
        types::ListHead,
    },
    session::device_types::DrmDevice,
};

const DRM_MODESET_ACQUIRE_INTERRUPTIBLE: u32 = 1;
static NEXT_STAMP: AtomicU64 = AtomicU64::new(1);

impl Contention {
    /// # Safety
    /// Both contexts are retained by the caller or by this lock's metadata.
    unsafe fn wound_if_older(request: *mut DrmModesetAcquireCtx, owner: *mut DrmModesetAcquireCtx) {
        // SAFETY: Stamps are immutable until all acquisitions have ended.
        unsafe {
            if !owner.is_null() && ((*owner).stamp.wrapping_sub((*request).stamp) as i64) > 0 {
                (*owner).wounded.store(true, Ordering::Release);
            }
        }
    }

    /// # Safety
    /// Only a transaction already holding locks registers. It must remain
    /// stationary until the matching removal from this same list.
    unsafe fn enqueue(&mut self, ctx: *mut DrmModesetAcquireCtx) {
        // SAFETY: One task drives each context, so it waits on at most one lock.
        unsafe {
            Self::wound_if_older(ctx, self.owner);
            (*ctx).next = self.waiters;
            self.waiters = ctx;
        }
    }

    /// # Safety
    /// This list contains the live context exactly once.
    unsafe fn remove(&mut self, ctx: *mut DrmModesetAcquireCtx) {
        let mut link = &raw mut self.waiters;
        // SAFETY: The contention guard keeps the entire list stable.
        unsafe {
            while *link != ctx {
                assert!(!(*link).is_null());
                link = &raw mut (**link).next;
            }
            *link = core::mem::take(&mut (*ctx).next);
        }
    }

    /// # Safety
    /// The new owner holds the underlying mutex until it clears this slot.
    unsafe fn publish(&mut self, ctx: *mut DrmModesetAcquireCtx) {
        self.owner = ctx;
        // A younger task may have acquired the mutex before an older waiter
        // got to run. Account for those waiters on every ownership change.
        let mut waiter = self.waiters;
        while !waiter.is_null() {
            // SAFETY: Registration and removal use this same guard.
            unsafe {
                Self::wound_if_older(waiter, ctx);
                waiter = (*waiter).next;
            }
        }
    }
}

/// # Safety
/// The caller retains the initialized lock. No blocking or callbacks are
/// permitted while accessing contention metadata.
unsafe fn inspect<T>(lock: *mut DrmModesetLock, f: impl FnOnce(&mut Contention) -> T) -> T {
    #[cfg(any(not(test), axtest))]
    let _guard = NoPreempt::new();
    // SAFETY: The modeset object stays live during the operation.
    let mut state = unsafe { (*lock).state.lock() };
    f(&mut state)
}

/// # Safety
/// The context remains stationary and exclusively driven by this task until
/// all acquired locks have been released and the context finalized.
pub unsafe fn drm_modeset_acquire_init(ctx: *mut DrmModesetAcquireCtx, flags: u32) {
    // SAFETY: The caller supplied exclusive, unlinked storage.
    unsafe {
        ctx.write(DrmModesetAcquireCtx {
            stamp: NEXT_STAMP.fetch_add(1, Ordering::Relaxed),
            interruptible: flags & DRM_MODESET_ACQUIRE_INTERRUPTIBLE != 0,
            ..Default::default()
        });
        init_list_head(&raw mut (*ctx).locked);
    }
}

/// # Safety
/// The context is initialized and no longer acquiring locks.
pub unsafe fn drm_modeset_acquire_fini(ctx: *mut DrmModesetAcquireCtx) {
    // SAFETY: Only this task mutates its held-lock list.
    assert!(
        unsafe { list_empty(&(*ctx).locked) },
        "modeset context still owns locks"
    );
}

/// # Safety
/// The caller owns the context and all locks in its held list.
pub unsafe fn drm_modeset_drop_locks(ctx: *mut DrmModesetAcquireCtx) {
    // SAFETY: Each entry is the head of a lock retained by this transaction.
    unsafe {
        let head = &raw mut (*ctx).locked;
        while !list_empty(&*head) {
            drm_modeset_unlock(entry_of((*head).next, offset_of!(DrmModesetLock, head)));
        }
    }
}

/// # Safety
/// The caller owns unshared lock storage at its permanent address.
pub unsafe fn drm_modeset_lock_init(lock: *mut DrmModesetLock) {
    // SAFETY: No task can reach this lock until initialization finishes.
    unsafe {
        lock.write(DrmModesetLock::default());
        init_list_head(&raw mut (*lock).head);
    }
}

/// # Safety
/// The lock remains live throughout acquisition and ownership. A non-null
/// context is driven by this task only and remains stationary until release.
pub unsafe fn drm_modeset_lock(lock: *mut DrmModesetLock, ctx: *mut DrmModesetAcquireCtx) -> i32 {
    // SAFETY: The caller pins both objects. Cross-task accesses to owner and
    // wait links are protected by the per-lock guard, wounds are atomic.
    unsafe {
        let mutex = &raw const (*lock).mutex;
        if ctx.is_null() {
            mutex_lock(mutex);
            return 0;
        }
        if inspect(lock, |state| state.owner == ctx) {
            return 0;
        }
        let holding = !list_empty(&(*ctx).locked);
        if !holding {
            (*ctx).wounded.store(false, Ordering::Release);
        }
        if !mutex_trylock(mutex) {
            if holding {
                inspect(lock, |state| state.enqueue(ctx));
                #[cfg(any(not(test), axtest))]
                (*lock).waiters.notify_all();
                #[cfg(all(test, not(axtest)))]
                host_wake_all();
            }
            let interruptible = (*ctx).interruptible;
            let abort = || holding && (*ctx).wounded.load(Ordering::Acquire);
            let interrupted =
                || interruptible && crate::compat::drm::runtime::signal::signal_pending_current();
            let status = loop {
                if mutex_trylock(mutex) {
                    break 0;
                }
                if abort() {
                    (*ctx).contended = lock;
                    break -EDEADLK;
                }
                if interrupted() {
                    break -EINTR;
                }
                let ready = || !mutex_is_locked(mutex) || abort() || interrupted();
                #[cfg(any(not(test), axtest))]
                if interruptible {
                    (*lock)
                        .waiters
                        .wait_timeout_until(core::time::Duration::from_nanos(10_000_000), ready);
                } else {
                    (*lock).waiters.wait_until(ready);
                }
                #[cfg(all(test, not(axtest)))]
                host_wait_timeout_until(interruptible.then_some(10_000_000), &ready);
            };
            if holding {
                inspect(lock, |state| state.remove(ctx));
            }
            if status != 0 {
                return status;
            }
        }
        inspect(lock, |state| state.publish(ctx));
        list_add(&raw mut (*lock).head, &raw mut (*ctx).locked);
    }
    0
}

/// # Safety
/// The context and its contended lock remain live throughout the retry.
pub unsafe fn drm_modeset_backoff(ctx: *mut DrmModesetAcquireCtx) -> i32 {
    // SAFETY: Only this task records contention and walks its own lock list.
    unsafe {
        let lock = core::mem::take(&mut (*ctx).contended);
        if warn_on(lock.is_null()) {
            return 0;
        }
        drm_modeset_drop_locks(ctx);
        drm_modeset_lock(lock, ctx)
    }
}

/// # Safety
/// The current task owns the lock and the associated context, if any.
pub unsafe fn drm_modeset_unlock(lock: *mut DrmModesetLock) {
    // SAFETY: Unlink before allowing another task to acquire the same object.
    unsafe {
        list_del_init(&raw mut (*lock).head);
        inspect(lock, |state| state.owner = ptr::null_mut());
        mutex_unlock(&raw const (*lock).mutex);
    }
}

/// `DRM_MODESET_LOCK_ALL_BEGIN()` / `DRM_MODESET_LOCK_ALL_END()` (drm_modeset_lock.h).
/// The C macros bracket a `goto`-based retry loop; `body` runs the code between
/// BEGIN and END and returns the value of `ret` it would leave behind.
// upstream: include/drm/drm_modeset_lock.h DRM_MODESET_LOCK_ALL_BEGIN/END
/// # Safety
/// `dev` must point to an initialized `DrmDevice` configured for modesetting.
pub(crate) unsafe fn with_modeset_lock_all(
    dev: *mut DrmDevice,
    flags: u32,
    mut body: impl FnMut(*mut DrmModesetAcquireCtx) -> i32,
) -> i32 {
    // SAFETY: Stack-allocated `ctx` is initialized via `drm_modeset_acquire_init`. `dev` is valid
    // and live. Modeset locks are acquired and safely dropped/cleaned up via `drm_modeset_drop_locks`
    // and `drm_modeset_acquire_fini` before returning, matching the DRM locking unwind protocol.
    unsafe {
        let mut ctx: DrmModesetAcquireCtx = core::mem::zeroed();
        let ctx_ptr: *mut DrmModesetAcquireCtx = &mut ctx;
        let uses_atomic = drm_drv_uses_atomic_modeset(dev);
        if !uses_atomic {
            mutex_lock(core::ptr::addr_of_mut!((*dev).mode_config.mutex));
        }
        drm_modeset_acquire_init(ctx_ptr, flags);
        let mut ret;
        loop {
            ret = drm_modeset_lock_all_ctx(dev, ctx_ptr);
            if ret == 0 {
                ret = body(ctx_ptr);
            }
            // modeset_lock_fail:
            if ret == -EDEADLK {
                ret = drm_modeset_backoff(ctx_ptr);
                if ret == 0 {
                    continue;
                }
            }
            break;
        }
        drm_modeset_drop_locks(ctx_ptr);
        drm_modeset_acquire_fini(ctx_ptr);
        if !uses_atomic {
            mutex_unlock(core::ptr::addr_of_mut!((*dev).mode_config.mutex));
        }
        ret
    }
}

// Recover the containing object from an embedded list link (container_of).
#[inline]
/// # Safety
/// `link` must point to the `ListHead` embedded at `offset` bytes within a valid, live instance of `T`.
unsafe fn entry_of<T>(link: *mut ListHead, offset: usize) -> *mut T {
    // SAFETY: Pointer arithmetic subtracts the member offset from 'link' to recover the containing structure pointer.
    unsafe { link.cast::<u8>().sub(offset) as *mut T }
}

// upstream: drm_modeset_lock.c drm_modeset_lock_all_ctx()
/// # Safety
/// `dev` must be a valid, properly aligned, live pointer to an initialized `DrmDevice`.
/// `ctx` must be a valid, properly aligned, live pointer to an initialized `DrmModesetAcquireCtx`.
pub unsafe extern "C" fn drm_modeset_lock_all_ctx(
    dev: *mut DrmDevice,
    ctx: *mut DrmModesetAcquireCtx,
) -> i32 {
    // SAFETY: 'dev' and 'ctx' are valid; locking dev.mode_config.connection_mutex.
    let ret = unsafe {
        drm_modeset_lock(
            core::ptr::addr_of_mut!((*dev).mode_config.connection_mutex),
            ctx,
        )
    };
    if ret != 0 {
        return ret;
    }

    // drm_for_each_crtc()
    // SAFETY: 'dev' points to an initialized DrmDevice; taking crtc_list address within mode_config.
    let head = unsafe { core::ptr::addr_of_mut!((*dev).mode_config.crtc_list) };
    // SAFETY: 'head' points to the circular crtc_list.
    let mut link = unsafe { (*head).next };
    while link != head {
        // SAFETY: 'link' is embedded at offset_of!(DrmCrtc, head) within a valid DrmCrtc.
        let crtc = unsafe { entry_of::<DrmCrtc>(link, offset_of!(DrmCrtc, head)) };
        // SAFETY: Locking crtc.mutex under ctx.
        let ret = unsafe { drm_modeset_lock(core::ptr::addr_of_mut!((*crtc).mutex), ctx) };
        if ret != 0 {
            return ret;
        }
        // SAFETY: Advancing to next crtc node.
        link = unsafe { (*link).next };
    }

    // drm_for_each_plane()
    // SAFETY: 'dev' points to an initialized DrmDevice; taking plane_list address within mode_config.
    let head = unsafe { core::ptr::addr_of_mut!((*dev).mode_config.plane_list) };
    // SAFETY: 'head' points to the circular plane_list.
    let mut link = unsafe { (*head).next };
    while link != head {
        // SAFETY: 'link' is embedded at offset_of!(DrmPlane, head) within a valid DrmPlane.
        let plane = unsafe { entry_of::<DrmPlane>(link, offset_of!(DrmPlane, head)) };
        // SAFETY: Locking plane.mutex under ctx.
        let ret = unsafe { drm_modeset_lock(core::ptr::addr_of_mut!((*plane).mutex), ctx) };
        if ret != 0 {
            return ret;
        }
        // SAFETY: Advancing to next plane node.
        link = unsafe { (*link).next };
    }

    0
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn interrupted_transaction_unlinks_before_its_context_is_released() {
        use core::sync::atomic::AtomicPtr;
        use std::{sync::Barrier, thread};

        let mut shared = DrmModesetLock::default();
        let mut local = DrmModesetLock::default();
        let mut older = DrmModesetAcquireCtx::default();
        let shared = AtomicPtr::new(&raw mut shared);
        let local = &raw mut local;
        let older = &raw mut older;
        let ready = Barrier::new(2);
        // SAFETY: Storage outlives both scoped tasks. Each task exclusively
        // drives its own context. The barriers keep the owner in place while
        // the waiter is interrupted and removed from the shared lock.
        unsafe {
            drm_modeset_lock_init(shared.load(Ordering::Relaxed));
            drm_modeset_lock_init(local);
            drm_modeset_acquire_init(older, DRM_MODESET_ACQUIRE_INTERRUPTIBLE);
            assert_eq!(drm_modeset_lock(local, older), 0);
            thread::scope(|scope| {
                scope.spawn(|| {
                    let mut younger = DrmModesetAcquireCtx::default();
                    let younger = &raw mut younger;
                    drm_modeset_acquire_init(younger, 0);
                    let result = drm_modeset_lock(shared.load(Ordering::Relaxed), younger);
                    ready.wait();
                    ready.wait();
                    assert_eq!(result, 0);
                    assert!((*younger).wounded.load(Ordering::Acquire));
                    drm_modeset_drop_locks(younger);
                    drm_modeset_acquire_fini(younger);
                });
                ready.wait();
                let lock = shared.load(Ordering::Relaxed);
                let result =
                    crate::compat::drm::test_support::with_task_policy(false, true, || {
                        drm_modeset_lock(lock, older)
                    });
                let empty = inspect(lock, |state| state.waiters.is_null());
                ready.wait();
                assert_eq!(result, -EINTR);
                assert!(empty);
            });
            let lock = shared.load(Ordering::Relaxed);
            assert_eq!(drm_modeset_lock(lock, older), 0);
            assert_eq!(drm_modeset_lock(lock, older), 0);
            drm_modeset_drop_locks(older);
            drm_modeset_acquire_fini(older);
        }
    }

    #[test]
    fn older_waiter_wounds_a_younger_owner_even_after_handoff() {
        let mut state = Contention::default();
        let mut old = DrmModesetAcquireCtx {
            stamp: u64::MAX,
            ..Default::default()
        };
        let mut young = DrmModesetAcquireCtx {
            stamp: 1,
            ..Default::default()
        };
        let mut next = DrmModesetAcquireCtx {
            stamp: 2,
            ..Default::default()
        };
        // SAFETY: The fixture holds all three contexts at stable addresses
        // and exclusively drives the metadata through two ownership changes.
        unsafe {
            state.publish(&raw mut young);
            state.enqueue(&raw mut old);
            assert!(young.wounded.load(Ordering::Acquire));
            state.publish(&raw mut next);
            assert!(next.wounded.load(Ordering::Acquire));
            state.remove(&raw mut old);
            state.publish(&raw mut old);
            assert!(!old.wounded.load(Ordering::Acquire));
            assert!(state.waiters.is_null());
        }
    }
}
