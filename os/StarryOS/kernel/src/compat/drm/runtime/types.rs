// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Internal records shared by the DRM translations. Only explicitly asserted
// protocol fragments keep Linux UAPI layouts; native lock and work storage has
// no Linux kernel ABI. Internal container_of users use the actual offset_of!.

use core::{
    ffi::{c_char, c_ulong, c_void},
    mem::{ManuallyDrop, MaybeUninit},
    sync::atomic::{AtomicI32, AtomicI64},
};

// Host fixtures use the blocking provider. Kernel tests exercise native PI.
#[cfg(all(test, not(axtest)))]
pub(crate) use ax_sync::{Mutex as PiMutex, Mutex as RtSpinLock};
use ax_task::sync::WaitQueue;
#[cfg(any(not(test), axtest))]
pub(crate) use ax_task::sync::{Mutex as PiMutex, RtSpinLock};

/// Internal DRM mutex storage, not a userspace ABI. The kernel and axtest
/// use scheduler PI; host tests only model mutual exclusion.
#[repr(transparent)]
pub struct Mutex {
    pub(crate) inner: PiMutex<()>,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ListHead {
    pub next: *mut ListHead,
    pub prev: *mut ListHead,
}

#[repr(C)]
#[derive(Default)]
pub struct AtomicT {
    pub counter: AtomicI32,
}

/// `struct atomic64_t` (include/linux/atomic/atomic-long.h): one s64 counter.
#[repr(C, align(8))]
pub struct AtomicT64 {
    pub counter: AtomicI64,
}
const _: [(); 8] = [(); core::mem::size_of::<AtomicT64>()];

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Seqcount {
    pub sequence: u32,
}

/// `rwlock_t` storage for the non-RT, non-debug x86_64 configuration
/// (asserted against the reference DWARF size of 8 bytes, align 4).
#[repr(C, align(4))]
#[derive(Clone, Copy)]
pub struct Rwlock {
    _opaque: [u8; 8],
}
const _: [(); 8] = [(); core::mem::size_of::<Rwlock>()];

/// `seqlock_t` (include/linux/seqlock_types.h): a seqcount plus a spinlock.
#[repr(C, align(4))]
pub struct Seqlock {
    pub seqcount: Seqcount,
    pub lock: RawLock,
}

/// DRM-internal raw lock storage, initialized before its containing record is published.
#[repr(transparent)]
pub struct RawLock {
    inner: MaybeUninit<ax_task::sync::RawSpinLock<()>>,
}

impl RawLock {
    #[track_caller]
    pub const fn new() -> Self {
        Self {
            inner: MaybeUninit::new(ax_task::sync::RawSpinLock::new(())),
        }
    }

    /// # Safety
    /// This field has been initialized and its containing record remains live
    /// and stationary throughout the returned guard's borrow.
    #[track_caller]
    pub unsafe fn lock(&self) -> ax_task::sync::RawSpinLockGuard<'_, ()> {
        // SAFETY: The caller proves initialization and the borrowed lifetime.
        unsafe { self.inner.assume_init_ref() }.lock()
    }

    /// # Safety
    /// The same initialized, stationary storage contract as `Self::lock` applies.
    #[track_caller]
    pub unsafe fn lock_irqsave(&self) -> ax_task::sync::RawSpinLockIrqSaveGuard<'_, ()> {
        // SAFETY: The caller proves initialization and the borrowed lifetime.
        unsafe { self.inner.assume_init_ref() }.lock_irqsave()
    }

    #[cfg(all(test, not(axtest)))]
    pub(crate) fn is_locked(&self) -> bool {
        // SAFETY: Host fixtures initialize their locks before publication.
        unsafe { self.inner.assume_init_ref() }.is_locked()
    }
}

impl Default for RawLock {
    #[track_caller]
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(not(test), axtest))]
type TaskLock = ax_task::sync::RtSpinLock<()>;
#[cfg(all(test, not(axtest)))]
type TaskLock = Mutex;
#[cfg(any(not(test), axtest))]
pub type TaskSpinLockGuard<'a> = ax_task::sync::RtSpinLockGuard<'a, ()>;
#[cfg(all(test, not(axtest)))]
pub type TaskSpinLockGuard<'a> = super::mutex::MutexGuard<'a>;

/// Task-only lock storage for zero-allocated DRM records.
/// The owning record explicitly destroys it during exclusive teardown.
#[repr(transparent)]
pub struct TaskSpinLock {
    inner: MaybeUninit<TaskLock>,
}

impl TaskSpinLock {
    #[track_caller]
    pub const fn new() -> Self {
        Self {
            #[cfg(any(not(test), axtest))]
            inner: MaybeUninit::new(TaskLock::new(())),
            #[cfg(all(test, not(axtest)))]
            inner: MaybeUninit::new(TaskLock::new()),
        }
    }

    /// # Safety
    /// The lock is initialized, its record remains live and stationary during
    /// the borrow, and the caller is in preemptible task context.
    #[track_caller]
    pub unsafe fn lock(&self) -> TaskSpinLockGuard<'_> {
        // SAFETY: Initialization and lifetime are established by the caller.
        unsafe { self.inner.assume_init_ref() }.lock()
    }

    /// # Safety
    /// The initialized lock is exclusively owned for teardown, with no guard,
    /// waiter or future acquisition remaining. Invoke exactly once before free.
    pub unsafe fn destroy(&mut self) {
        // SAFETY: Exclusive teardown owns the single initialized native lock.
        unsafe { self.inner.assume_init_drop() };
    }
}

impl Default for TaskSpinLock {
    #[track_caller]
    fn default() -> Self {
        Self::new()
    }
}

#[repr(C)]
#[derive(Default)]
pub struct RefcountT {
    pub refs: AtomicT,
}

#[repr(C)]
#[derive(Default)]
pub struct Kref {
    pub refcount: RefcountT,
}

#[repr(C)]
pub struct DmaFenceLock {
    pub extern_lock: *mut RawLock,
    pub inline_lock: RawLock,
}

#[repr(C)]
pub union DmaFenceTimestamp {
    pub cb_list: ManuallyDrop<ListHead>,
    pub timestamp: i64,
}

#[repr(C)]
pub struct DmaFence {
    pub lock: DmaFenceLock,
    pub ops: *const c_void,
    pub timestamp_union: DmaFenceTimestamp,
    pub context: u64,
    pub seqno: u64,
    pub flags: c_ulong,
    pub refcount: Kref,
    pub error: i32,
    /// Fence waiters are owned by this fence and are notified only on its
    /// state transition.
    pub(crate) waiters: WaitQueue,
    /// Used only when a raw-locked composite traversal relinquishes its last
    /// reference. The unique final owner transfers to the existing executor.
    pub(crate) release_work: crate::compat::drm::runtime::workqueue::WorkItem,
}

impl core::ops::Deref for DmaFence {
    type Target = DmaFenceTimestamp;

    fn deref(&self) -> &Self::Target {
        &self.timestamp_union
    }
}

#[repr(C)]
pub struct DmaFenceCb {
    pub node: ListHead,
    pub func: Option<unsafe extern "C" fn(*mut DmaFence, *mut DmaFenceCb)>,
}

#[repr(C)]
pub struct DmaFenceChain {
    pub base: DmaFence,
    // A live link owns one reference to its non-null predecessor.
    pub(crate) prev: ax_task::sync::RawSpinLock<*mut DmaFence>,
    pub prev_seqno: u64,
    pub fence: *mut DmaFence,
    // A completing child can schedule work before the previous dispatch retires.
    pub(crate) callback: DmaFenceCb,
    pub(crate) work: crate::compat::drm::runtime::workqueue::WorkItem,
    /// One child reference transferred by the currently queued callback.
    pub(crate) callback_fence: core::sync::atomic::AtomicPtr<DmaFence>,
}

/// Layout of `struct dma_fence_ops` (include/linux/dma-fence.h), first two hooks
/// used by this file; the remaining hooks are reserved and left NULL.
#[repr(C)]
pub struct DmaFenceOps {
    pub get_driver_name: Option<unsafe extern "C" fn(*mut DmaFence) -> *const c_char>,
    pub get_timeline_name: Option<unsafe extern "C" fn(*mut DmaFence) -> *const c_char>,
    pub enable_signaling: Option<unsafe extern "C" fn(*mut DmaFence) -> bool>,
    pub signaled: Option<unsafe extern "C" fn(*mut DmaFence) -> bool>,
    pub wait: Option<unsafe extern "C" fn(*mut DmaFence, bool, i64) -> i64>,
    pub release: Option<unsafe extern "C" fn(*mut DmaFence)>,
    pub set_deadline: Option<unsafe extern "C" fn(*mut DmaFence, i64)>,
}
