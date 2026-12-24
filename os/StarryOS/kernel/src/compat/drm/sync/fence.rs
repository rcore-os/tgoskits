// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Owned DMA fences, timeline chains and completion callbacks.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    ffi::c_int,
    mem::size_of,
    ptr,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use ax_task::sync::{RawSpinLock, WaitQueueWakeToken};

use crate::compat::drm::{
    runtime::{
        config::{EINVAL, ENOENT, ENOMEM, GFP_KERNEL},
        memory::{kfree, kmalloc},
        types::{DmaFence, DmaFenceCb, DmaFenceChain, DmaFenceOps, ListHead},
        workqueue::{WorkItem, queue_work},
    },
    session::descriptor::PendingFd,
    sync::{
        dma_fence::{
            dma_fence_add_callback, dma_fence_context_alloc, dma_fence_default_wait, dma_fence_get,
            dma_fence_init, dma_fence_is_signaled, dma_fence_put, dma_fence_set_deadline,
            dma_fence_signal, dma_fence_wait,
        },
        dma_fence_array::dma_fence_array_create_owned,
        dma_fence_chain::{
            DMA_FENCE_CHAIN_OPS, dma_fence_chain_alloc, dma_fence_chain_find_seqno,
            dma_fence_chain_init, dma_fence_chain_walk,
        },
        sync_file::{sync_file_create, sync_file_get_fence},
    },
};

/// An owned reference to the Linux `dma_fence` ABI.
pub struct FenceRef(*mut DmaFence);

// SAFETY: FenceRef owns a strong reference count on a `DmaFence`. In the DRM fence model,
// `DmaFence` is thread-safe and protected by an internal spinlock and atomic reference counts,
// allowing owned references to be transferred across threads.
unsafe impl Send for FenceRef {}
// SAFETY: Concurrent operations on `DmaFence` (such as signaling, waiting, and reference acquisition)
// are serialized by the fence's internal lock and atomics, making shared references safe across threads.
unsafe impl Sync for FenceRef {}

impl FenceRef {
    pub(in crate::compat::drm) fn watch(
        &self,
        deadline_hint: Option<i64>,
        wake: &Arc<SyncobjWaitWake>,
    ) -> Result<Option<FenceCallbackRegistration>, i32> {
        // SAFETY: This reference pins the fence through registration.
        if unsafe { dma_fence_is_signaled(self.0) } {
            return Ok(None);
        }
        if let Some(deadline) = deadline_hint {
            // SAFETY: The fence remains live while its deadline is set.
            unsafe { dma_fence_set_deadline(self.0, deadline) };
        }
        FenceCallbackRegistration::new(self, wake)
    }

    /// A chain cannot be embedded as a child of another timeline chain.
    pub fn flatten(&self) -> Result<Self, i32> {
        unwrap_merge_fence(self.0)
    }

    /// Take ownership of one reference, or return None for a null allocation.
    ///
    /// # Safety
    /// A non-null pointer must transfer a live, initialized fence reference.
    pub unsafe fn from_owned(fence: *mut DmaFence) -> Option<Self> {
        if fence.is_null() {
            None
        } else {
            Some(Self(fence))
        }
    }

    /// Borrow the underlying fence for a driver call.
    pub fn as_ptr(&self) -> *mut DmaFence {
        self.0
    }

    /// Retain the input fence even if another thread closes the descriptor.
    pub fn from_sync_file(fd: c_int) -> Result<Self, i32> {
        // SAFETY: The provider validates the fd and returns one owned reference or null.
        unsafe { Self::from_owned(sync_file_get_fence(fd)) }.ok_or(-EINVAL)
    }

    /// Wait interruptibly for completion.
    pub fn wait(&self) -> Result<(), i32> {
        // SAFETY: This reference pins the fence through the wait.
        let status = unsafe { dma_fence_wait(self.0, true) };
        if status == 0 { Ok(()) } else { Err(status) }
    }

    /// Publish a sync file in a slot reserved before driver submission.
    pub fn install(&self, slot: PendingFd) -> Option<c_int> {
        // SAFETY: The reference pins the fence until the sync file retains it.
        let sync_file = unsafe { sync_file_create(self.0) };
        if sync_file.is_null() {
            return None;
        }
        let fd = slot.fd();
        // SAFETY: Installation consumes the newly created file reference.
        unsafe { slot.install((*sync_file).file) };
        Some(fd)
    }

    fn get(fence: *mut DmaFence) -> Option<Self> {
        if fence.is_null() {
            None
        } else {
            // SAFETY: `fence` is verified non-null and points to a live `DmaFence`;
            // dma_fence_get increments its reference count for the new FenceRef owner.
            Some(Self(unsafe { dma_fence_get(fence) }))
        }
    }

    fn into_raw(self) -> *mut DmaFence {
        let fence = self.0;
        core::mem::forget(self);
        fence
    }
}

impl Clone for FenceRef {
    fn clone(&self) -> Self {
        // SAFETY: `self.0` is an owned, valid `DmaFence` pointer; dma_fence_get increments its reference count.
        Self(unsafe { dma_fence_get(self.0) })
    }
}

impl Drop for FenceRef {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned, valid `DmaFence` pointer; dma_fence_put decrements its reference count and frees it if zero.
        unsafe { dma_fence_put(self.0) };
    }
}

/// A retained notification target independent of the original descriptor.
pub trait EventSignal: Send + Sync {
    /// Deliver one notification. This may run in a fence callback.
    fn signal(&self);
}

// A registration owns one allocation from ioctl until notification or
// cancellation. Only the pending list or the fence can own it at a time.
#[repr(C)]
struct EventWaiter {
    callback: DmaFenceCb,
    target: Arc<dyn EventSignal>,
    point: u64,
    available: bool,
    next: Option<Box<EventWaiter>>,
    fence: Option<FenceRef>,
    cleanup_work: WorkItem,
}

// SAFETY: Only unlinked event records can be stored in the mutex. Once linked
// to a fence, ownership transfers to its callback and the record leaves the list.
unsafe impl Send for EventWaiter {}

/// A batch of one-shot notifications, prepared before taking the publisher lock.
#[derive(Default)]
pub struct FenceEvents(Option<Box<EventWaiter>>);

/// One notification allocated before taking the publisher lock.
pub struct FenceEvent(Box<EventWaiter>);

impl FenceEvent {
    pub fn new(target: Arc<dyn EventSignal>, point: u64, available: bool) -> Result<Self, i32> {
        EventWaiter::new(target, point, available).map(Self)
    }
}

impl FenceEvents {
    /// Bind to the current point or enqueue until it is submitted.
    #[must_use = "deliver ready events after releasing the publisher lock"]
    pub fn register(&mut self, event: FenceEvent, head: Option<FenceRef>) -> Self {
        let mut waiter = event.0;
        if waiter.bind(head) {
            Self(Some(waiter))
        } else {
            waiter.next = self.0.take();
            self.0 = Some(waiter);
            Self::default()
        }
    }

    pub fn deliver(mut self) {
        while let Some(mut waiter) = self.0.take() {
            self.0 = waiter.next.take();
            waiter.schedule();
        }
    }

    // Bind every reached point while publishing the new fence. A concurrent
    // reset must not change which submission a pending notification observes.
    pub fn take_ready(&mut self, head: Option<FenceRef>) -> Self {
        let mut ready = None;
        let mut link = &mut self.0;
        while let Some(mut waiter) = link.take() {
            if waiter.bind(head.clone()) {
                *link = waiter.next.take();
                waiter.next = ready;
                ready = Some(waiter);
            } else {
                link = &mut link.insert(waiter).next;
            }
        }
        Self(ready)
    }
}

impl Drop for FenceEvents {
    fn drop(&mut self) {
        // A user-controlled number of pending notifications must not recurse.
        while let Some(mut waiter) = self.0.take() {
            self.0 = waiter.next.take();
        }
    }
}

pub enum SubmittedPoint {
    Fence(FenceRef),
    AlreadySignaled,
}

/// One park token shared by a syncobj wait's submission and completion sources.
/// Sources publish their state before notifying; the waiter rechecks it after
/// installing the token, so a source that saw an empty slot cannot lose a wake.
#[derive(Default)]
pub(in crate::compat::drm) struct SyncobjWaitWake {
    token: RawSpinLock<Option<WaitQueueWakeToken>>,
}

impl SyncobjWaitWake {
    pub(in crate::compat::drm) fn register(
        &self,
        token: WaitQueueWakeToken,
    ) -> SyncobjWaitRegistration<'_> {
        let previous = self.token.lock_irqsave().replace(token);
        debug_assert!(previous.is_none());
        SyncobjWaitRegistration(self)
    }

    pub(in crate::compat::drm) fn notify(&self) {
        // Borrow through the IRQ-safe wake: cancellation cannot remove/drop
        // this slot until the guard exits. No last Arc is created in a notifier
        // which can itself be running under an outer fence lock.
        let slot = self.token.lock_irqsave();
        if let Some(token) = slot.as_ref() {
            let _ = token.notify();
        }
    }
}

pub(in crate::compat::drm) struct SyncobjWaitRegistration<'a>(&'a SyncobjWaitWake);

impl Drop for SyncobjWaitRegistration<'_> {
    fn drop(&mut self) {
        let token = self.0.token.lock_irqsave().take();
        drop(token);
    }
}

#[repr(C)]
struct FenceWaiter {
    callback: UnsafeCell<DmaFenceCb>,
    woken: AtomicBool,
    wake: Arc<SyncobjWaitWake>,
}

// SAFETY: the callback list is protected by the owning fence lock; the wake
// flag is atomic and notification uses the shared scheduler queue.
unsafe impl Send for FenceWaiter {}
// SAFETY: concurrent access is limited to the fence-locked callback record,
// and the atomic wake flag.
unsafe impl Sync for FenceWaiter {}

pub struct FenceCallbackRegistration {
    fence: FenceRef,
    waiter: Arc<FenceWaiter>,
    callback_owner: *const FenceWaiter,
}

impl FenceCallbackRegistration {
    pub fn completed(&self) -> bool {
        self.waiter.woken.load(Ordering::Acquire)
    }

    fn new(fence: &FenceRef, wake: &Arc<SyncobjWaitWake>) -> Result<Option<Self>, i32> {
        let waiter = Arc::try_new(FenceWaiter {
            callback: UnsafeCell::new(DmaFenceCb {
                node: ListHead {
                    next: ptr::null_mut(),
                    prev: ptr::null_mut(),
                },
                func: None,
            }),
            woken: AtomicBool::new(false),
            wake: Arc::clone(wake),
        })
        .map_err(|_| -ENOMEM)?;
        let callback_owner = Arc::into_raw(Arc::clone(&waiter));
        let callback = waiter.callback.get();
        // SAFETY: `fence.0` is a valid DmaFence; `callback` is a valid pointer to waiter.callback;
        // `fence_waiter_callback` is an extern C callback expecting a FenceWaiter.
        let result = unsafe {
            crate::compat::drm::sync::dma_fence::dma_fence_add_callback(
                fence.0,
                callback,
                fence_waiter_callback,
            )
        };
        if result == 0 {
            Ok(Some(Self {
                fence: fence.clone(),
                waiter,
                callback_owner,
            }))
        } else {
            // SAFETY: A failed registration never publishes the callback.
            unsafe { drop(Arc::from_raw(callback_owner)) };
            if result == -ENOENT {
                Ok(None)
            } else {
                Err(result)
            }
        }
    }
}

impl Drop for FenceCallbackRegistration {
    fn drop(&mut self) {
        // SAFETY: The owned fence and waiter stay live until removal finishes.
        if unsafe {
            crate::compat::drm::sync::dma_fence::dma_fence_remove_callback(
                self.fence.0,
                self.waiter.callback.get(),
            )
        } {
            // SAFETY: Successful removal leaves this reference with the registration.
            unsafe { drop(Arc::from_raw(self.callback_owner)) };
        }
    }
}

/// Fence signaling callback invoked by the Linux dma-fence subsystem when a fence signals.
///
/// # Safety
/// `callback` must point to the `DmaFenceCb` embedded as the first field of a live `FenceWaiter`,
/// for which one retained `Arc` reference was given to `dma_fence_add_callback`.
unsafe extern "C" fn fence_waiter_callback(_fence: *mut DmaFence, callback: *mut DmaFenceCb) {
    // SAFETY: callback records are the first repr(C) field and dma_fence_add_callback
    // retains exactly one Arc reference for this callback invocation.
    // Registration retains a distinct Arc until remove_callback returns. Its
    // Drop waits on this same fence lock, so this callback's Arc cannot be the
    // final owner while the producer's guard is live (including during new()).
    let waiter = unsafe { Arc::from_raw(callback.cast::<FenceWaiter>()) };
    waiter.woken.store(true, Ordering::Release);
    waiter.wake.notify();
}

pub fn resolve_point(head: Option<FenceRef>, point: u64) -> Option<SubmittedPoint> {
    let head = head?;
    if point == 0 {
        return Some(SubmittedPoint::Fence(head));
    }
    let mut raw = head.into_raw();
    // SAFETY: `raw` is an owned `DmaFence` reference from `head.into_raw()`.
    // `dma_fence_chain_find_seqno` walks the chain and assigns `raw` to the matching point fence.
    let result = unsafe { dma_fence_chain_find_seqno(&mut raw, point) };
    if result != 0 {
        if !raw.is_null() {
            // SAFETY: `raw` was returned by `dma_fence_chain_find_seqno` and must be released on failure.
            unsafe { dma_fence_put(raw) };
        }
        None
    } else if raw.is_null() {
        Some(SubmittedPoint::AlreadySignaled)
    } else {
        Some(SubmittedPoint::Fence(FenceRef(raw)))
    }
}

impl EventWaiter {
    fn new(target: Arc<dyn EventSignal>, point: u64, available: bool) -> Result<Box<Self>, i32> {
        // Host fixtures instantiate events without the native device boot.
        #[cfg(all(test, not(axtest)))]
        crate::compat::drm::runtime::workqueue::init_workqueue_executor()
            .expect("host fence cleanup executor");
        Box::try_new(Self {
            callback: DmaFenceCb {
                node: ListHead {
                    next: ptr::null_mut(),
                    prev: ptr::null_mut(),
                },
                func: None,
            },
            target,
            point,
            available,
            next: None,
            fence: None,
            cleanup_work: WorkItem::new(eventfd_cleanup_work),
        })
        .map_err(|_| -ENOMEM)
    }

    fn bind(&mut self, head: Option<FenceRef>) -> bool {
        match resolve_point(head, self.point) {
            None => return false,
            Some(SubmittedPoint::AlreadySignaled) => {}
            Some(SubmittedPoint::Fence(fence)) => self.fence = Some(fence),
        }
        true
    }

    fn schedule(self: Box<Self>) {
        let Some(fence) = self.fence.as_ref() else {
            return self.target.signal();
        };
        if self.available {
            return self.target.signal();
        }
        let raw = fence.0;
        let completion = Box::into_raw(self);
        // SAFETY: The box retains the fence and has an unlinked callback as
        // its first field. Success transfers sole ownership to the callback.
        let ret = unsafe { dma_fence_add_callback(raw, completion.cast(), eventfd_fence_callback) };
        if ret != 0 {
            // SAFETY: A completed fence rejects registration without linking
            // the callback, leaving us the unique owner of the allocation.
            let completion = unsafe { Box::from_raw(completion) };
            completion.target.signal();
        }
    }
}

/// # Safety
/// The fence must invoke this once after unlinking the callback registered
/// by `EventWaiter::schedule`.
unsafe extern "C" fn eventfd_fence_callback(_fence: *mut DmaFence, callback: *mut DmaFenceCb) {
    // SAFETY: The first repr(C) field shares the allocation address. Successful
    // registration transferred the box to this one-shot callback.
    let completion = callback.cast::<EventWaiter>();
    // SAFETY: Registration owns this stable box. Notification stays synchronous;
    // the raw-locked producer transfers only disposal to the one-shot work.
    unsafe {
        (*completion).target.signal();
        assert!(queue_work(ptr::addr_of_mut!((*completion).cleanup_work)));
    }
}

/// # Safety
/// Successful callback dispatch transferred the unique EventWaiter box here.
unsafe fn eventfd_cleanup_work(work: *mut WorkItem) {
    // SAFETY: The box retains its target and fence even if this task starts
    // before the producer has returned from the callback.
    let completion = unsafe {
        Box::from_raw(
            work.byte_sub(core::mem::offset_of!(EventWaiter, cleanup_work))
                .cast::<EventWaiter>(),
        )
    };
    if let Some(fence) = &completion.fence {
        // SAFETY: The owned fence pins the exact inline/external lock. It is
        // unlocked before the final fence/target/box drops can run.
        unsafe { super::dma_fence::dma_fence_synchronize_callbacks(fence.0) };
    }
    drop(completion);
}

impl FenceRef {
    /// Create a pending software completion with one owned reference.
    pub fn software() -> Result<Self, i32> {
        let fence = kmalloc(size_of::<DmaFence>(), GFP_KERNEL).cast::<DmaFence>();
        if fence.is_null() {
            return Err(-ENOMEM);
        }
        // SAFETY: `fence` was allocated via kmalloc with `size_of::<DmaFence>()` and checked non-null.
        // `write_bytes` zero-initializes the fence structure; `dma_fence_init` initializes its ops,
        // inline lock, context, and sequence number.
        unsafe {
            ptr::write_bytes(fence.cast::<u8>(), 0, size_of::<DmaFence>());
            dma_fence_init(
                fence,
                &SOFTWARE_FENCE_OPS,
                ptr::null_mut(),
                dma_fence_context_alloc(1),
                NEXT_FENCE_SEQNO.fetch_add(1, Ordering::Relaxed) as u64,
            );
        }
        Ok(Self(fence))
    }
}

static NEXT_FENCE_SEQNO: AtomicU32 = AtomicU32::new(1);

/// # Safety
/// Callable from C ABI for DmaFenceOps; `_` must be null or point to a valid `DmaFence`.
unsafe extern "C" fn software_fence_driver_name(_: *mut DmaFence) -> *const core::ffi::c_char {
    c"drm-syncobj".as_ptr()
}

/// # Safety
/// Callable from C ABI for DmaFenceOps; `_` must be null or point to a valid `DmaFence`.
unsafe extern "C" fn software_fence_timeline_name(_: *mut DmaFence) -> *const core::ffi::c_char {
    c"software".as_ptr()
}

/// # Safety
/// Callable from C ABI for DmaFenceOps; `_` must be null or point to a valid `DmaFence`.
unsafe extern "C" fn software_fence_enable_signaling(_: *mut DmaFence) -> bool {
    true
}

static SOFTWARE_FENCE_OPS: DmaFenceOps = DmaFenceOps {
    get_driver_name: Some(software_fence_driver_name),
    get_timeline_name: Some(software_fence_timeline_name),
    enable_signaling: Some(software_fence_enable_signaling),
    signaled: None,
    wait: Some(dma_fence_default_wait),
    release: None,
    set_deadline: None,
};

/// Create a new signaled Linux fence for DRM's signaled-stub semantics.
pub fn signaled_stub() -> Result<FenceRef, i32> {
    let fence = FenceRef::software()?;
    // SAFETY: This new software fence is exclusively owned until publication.
    unsafe { dma_fence_signal(fence.as_ptr()) };
    Ok(fence)
}

/// Linux `dma_fence_unwrap_merge()` for the transfer-to-timeline path. Chain
/// nodes may not themselves be contained in a new chain node, so flatten the
/// pending contained fences and join them with the Linux fence-array provider.
fn unwrap_merge_fence(fence: *mut DmaFence) -> Result<FenceRef, i32> {
    if fence.is_null() {
        return Err(-EINVAL);
    }
    // SAFETY: `fence` is confirmed non-null; inspecting ops to check if it is a chain node.
    if unsafe { (*fence).ops != ptr::addr_of!(DMA_FENCE_CHAIN_OPS).cast() } {
        return FenceRef::get(fence).ok_or(-EINVAL);
    }

    let mut pending = Vec::<*mut DmaFence>::new();
    // SAFETY: `fence` is a valid DmaFence; dma_fence_get acquires an owned reference.
    let mut current = unsafe { dma_fence_get(fence) };
    while !current.is_null() {
        // SAFETY: `current` is non-null; inspecting ops.
        let chain = unsafe { (*current).ops == ptr::addr_of!(DMA_FENCE_CHAIN_OPS).cast() };
        if chain {
            // SAFETY: `current` is verified as a DmaFenceChain node; accessing its child fence pointer.
            let child = unsafe { (*current.cast::<DmaFenceChain>()).fence };
            // SAFETY: `child` is null or a valid DmaFence; checking signaled status.
            if !child.is_null() && !unsafe { dma_fence_is_signaled(child) } {
                if pending.try_reserve(1).is_err() {
                    // SAFETY: clean up `current` and all pending fence references on allocation failure.
                    unsafe { dma_fence_put(current) };
                    for child in pending.drain(..) {
                        // SAFETY: `child` is an owned reference in `pending`.
                        unsafe { dma_fence_put(child) };
                    }
                    return Err(-ENOMEM);
                }
                // SAFETY: `child` is confirmed non-null and valid; acquiring a reference for `pending`.
                pending.push(unsafe { dma_fence_get(child) });
            }
            // SAFETY: `current` is a valid chain node; dma_fence_chain_walk consumes current and returns previous.
            current = unsafe { dma_fence_chain_walk(current) };
        } else {
            // SAFETY: `current` is non-null and not a chain node; checking signaled status.
            if !unsafe { dma_fence_is_signaled(current) } {
                if pending.try_reserve(1).is_err() {
                    // SAFETY: `current` and pending references must be released on failure.
                    unsafe { dma_fence_put(current) };
                    for child in pending.drain(..) {
                        // SAFETY: `child` is an owned reference in `pending`.
                        unsafe { dma_fence_put(child) };
                    }
                    return Err(-ENOMEM);
                }
                pending.push(current);
            } else {
                // SAFETY: `current` is signaled and not needed; release reference.
                unsafe { dma_fence_put(current) };
            }
            current = ptr::null_mut();
        }
    }

    match pending.len() {
        0 => signaled_stub(),
        1 => Ok(FenceRef(pending.pop().unwrap())),
        _ => {
            // SAFETY: Each pending entry owns one fence reference. The array
            // constructor consumes all of them on both success and failure.
            let array = unsafe {
                dma_fence_array_create_owned(
                    pending,
                    dma_fence_context_alloc(1),
                    NEXT_FENCE_SEQNO.fetch_add(1, Ordering::Relaxed),
                )
            };
            if array.is_null() {
                return Err(-ENOMEM);
            }
            // SAFETY: The constructor returned an owned array with a live base.
            Ok(FenceRef(unsafe { &raw mut (*array).base }))
        }
    }
}

pub fn chain_query_point(fence: Option<FenceRef>, last_submitted: bool) -> u64 {
    let Some(head) = fence else {
        return 0;
    };
    // SAFETY: `head.0` is a valid DmaFence from FenceRef; inspecting ops to check if it is a chain node.
    if unsafe { (*head.0).ops != ptr::addr_of!(DMA_FENCE_CHAIN_OPS).cast() } {
        return 0;
    }
    if last_submitted {
        // SAFETY: `head.0` is a valid chain node; reading seqno.
        return unsafe { (*head.0).seqno };
    }
    // SAFETY: `head.0` is a valid chain node; reading context.
    let context = unsafe { (*head.0).context };
    let mut last = head.clone();
    // SAFETY: `head.0` is a valid DmaFence; dma_fence_get acquires an owned reference for current.
    let mut current = FenceRef(unsafe { dma_fence_get(head.0) });
    loop {
        // SAFETY: `current.0` is a valid DmaFence; comparing context.
        if unsafe { (*current.0).context != context } {
            break;
        }
        last = current.clone();
        // SAFETY: `current.into_raw()` is an owned chain node consumed by dma_fence_chain_walk.
        let previous = unsafe { dma_fence_chain_walk(current.into_raw()) };
        if previous.is_null() {
            break;
        }
        current = FenceRef(previous);
    }
    // SAFETY: `last.0` is a valid DmaFence; checking signaled status.
    if unsafe { dma_fence_is_signaled(last.0) } {
        // SAFETY: `last.0` is valid; reading seqno.
        unsafe { (*last.0).seqno }
    // SAFETY: `last.0` is valid; checking ops.
    } else if unsafe { (*last.0).ops == ptr::addr_of!(DMA_FENCE_CHAIN_OPS).cast() } {
        // SAFETY: `last.0` is a valid DmaFenceChain node; reading prev_seqno.
        unsafe { (*last.0.cast::<DmaFenceChain>()).prev_seqno }
    } else {
        0
    }
}

/// Owns an unpublished chain allocation until the timeline takes it.
pub struct PendingChain(*mut DmaFenceChain);

impl PendingChain {
    pub fn new() -> Result<Self, i32> {
        let chain = dma_fence_chain_alloc();
        if chain.is_null() {
            Err(-ENOMEM)
        } else {
            Ok(Self(chain))
        }
    }

    /// Link a prepared node to a stable predecessor without allocating.
    pub fn link(self, previous: Option<&FenceRef>, fence: &FenceRef, point: u64) -> FenceRef {
        // SAFETY: The private node takes a reference to each input. The
        // caller retains both originals throughout initialization.
        unsafe {
            dma_fence_chain_init(
                self.0,
                previous.map_or(ptr::null_mut(), |prior| prior.clone().into_raw()),
                fence.clone().into_raw(),
                point,
            )
        };
        // SAFETY: Initialization produced an owned base fence at this address.
        let base = unsafe { &raw mut (*self.0).base };
        core::mem::forget(self);
        FenceRef(base)
    }
}
impl Drop for PendingChain {
    fn drop(&mut self) {
        // SAFETY: successful publication consumes this owner without running Drop.
        unsafe { kfree(self.0) };
    }
}

#[cfg(all(test, axtest))]
mod cleanup_axtests {
    use core::sync::atomic::AtomicUsize;

    use ax_task::{sync::WaitQueue, thread::current::validate_blocking_context};

    use super::*;

    #[axtest::axtest]
    fn eventfd_notification_is_synchronous_but_last_owner_disposal_is_not_raw() {
        #[derive(Default)]
        struct State {
            signals: AtomicUsize,
            drops: AtomicUsize,
            changed: WaitQueue,
        }
        struct Target(Arc<State>);
        impl EventSignal for Target {
            fn signal(&self) {
                assert_eq!(
                    validate_blocking_context(),
                    Err(ax_task::thread::TaskError::UnsafeContext),
                    "the actual fence callback must still run under its raw guard",
                );
                assert_eq!(self.0.signals.fetch_add(1, Ordering::AcqRel), 0);
            }
        }
        impl Drop for Target {
            fn drop(&mut self) {
                assert_eq!(
                    validate_blocking_context(),
                    Ok(()),
                    "last target drop under a guard"
                );
                assert_eq!(self.0.drops.fetch_add(1, Ordering::AcqRel), 0);
                self.0.changed.notify_all();
            }
        }

        crate::compat::drm::runtime::init().unwrap();
        let state = Arc::new(State::default());
        let fence = FenceRef::software().unwrap();
        let mut registration = EventWaiter::new(Arc::new(Target(state.clone())), 0, false).unwrap();
        assert!(registration.bind(Some(fence.clone())));
        registration.schedule();
        // SAFETY: The producer retains this reference across signal and its
        // native guard. The callback's independent reference survives enqueue.
        unsafe { dma_fence_signal(fence.as_ptr()) };
        assert_eq!(state.signals.load(Ordering::Acquire), 1);
        drop(fence);
        state
            .changed
            .wait_until(|| state.drops.load(Ordering::Acquire) == 1);
    }

    #[axtest::axtest]
    fn unregister_and_completion_each_release_their_exact_callback_owner() {
        crate::compat::drm::runtime::init().unwrap();
        let fence = FenceRef::software().unwrap();
        let wake = Arc::new(SyncobjWaitWake::default());
        let cancelled = FenceCallbackRegistration::new(&fence, &wake)
            .unwrap()
            .unwrap();
        let cancelled_owner = Arc::downgrade(&cancelled.waiter);
        drop(cancelled);
        assert!(
            cancelled_owner.upgrade().is_none(),
            "unregister leaked its callback reference"
        );
        assert_eq!(Arc::strong_count(&wake), 1);

        let completed = FenceCallbackRegistration::new(&fence, &wake)
            .unwrap()
            .unwrap();
        let completed_owner = Arc::downgrade(&completed.waiter);
        // SAFETY: The producer and registration retain the fence. Notification
        // and unregister use the same real fence callback list and raw lock.
        unsafe { dma_fence_signal(fence.as_ptr()) };
        assert!(completed.completed());
        drop(completed);
        assert!(
            completed_owner.upgrade().is_none(),
            "completion leaked or duplicated its owner"
        );
        assert_eq!(Arc::strong_count(&wake), 1);
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    fn assert_native_inline_fence_lock(fence: *mut DmaFence) {
        // SAFETY: `fence` is a valid, live software or chain fence initialized with inline lock storage.
        unsafe {
            assert_ne!(
                (*fence).flags
                    & (1 << crate::compat::drm::sync::dma_fence::DMA_FENCE_FLAG_INLINE_LOCK_BIT),
                0,
                "fence must select its inline lock"
            );
            let inline_lock = ptr::addr_of_mut!((*fence).lock.inline_lock);
            let selected_lock = crate::compat::drm::sync::dma_fence::dma_fence_spinlock(fence);
            assert_eq!(selected_lock, inline_lock);
            assert!(
                !(*selected_lock).is_locked(),
                "inline lock storage must contain the native unlocked value"
            );
        }
    }

    #[test]
    fn syncobj_software_and_chain_fences_initialize_native_inline_locks() {
        let software = FenceRef::software().unwrap();
        let chain = PendingChain::new().unwrap().link(None, &software, 1);
        for fence in [&software, &chain] {
            assert_native_inline_fence_lock(fence.as_ptr());
            // SAFETY: Both owned fences stay live through signaling and inspection.
            unsafe {
                dma_fence_signal(fence.as_ptr());
                assert!(dma_fence_is_signaled(fence.as_ptr()));
            }
        }
    }

    #[test]
    fn restarting_a_timeline_does_not_report_unfinished_work_as_complete() {
        let first = FenceRef::software().unwrap();
        let head = PendingChain::new().unwrap().link(None, &first, 10);
        let second = FenceRef::software().unwrap();
        let restarted = PendingChain::new().unwrap().link(Some(&head), &second, 5);
        assert_eq!(chain_query_point(Some(restarted.clone()), true), 10);
        assert_eq!(chain_query_point(Some(restarted), false), 0);
    }

    #[test]
    fn pending_signal_interrupts_input_fence_wait_without_signaling_it() {
        let owner = crate::compat::drm::sync::fence::FenceRef::software().unwrap();
        let fence = owner.as_ptr();
        crate::compat::drm::test_support::with_task_policy(false, true, || {
            // SAFETY: The test holds the fence reference until after both waits.
            unsafe {
                assert_eq!(
                    crate::compat::drm::sync::dma_fence::dma_fence_wait_timeout(fence, true, 1),
                    -(crate::compat::drm::runtime::config::ERESTARTSYS as i64)
                );
                assert!(!crate::compat::drm::sync::dma_fence::dma_fence_is_signaled(
                    fence
                ));
            }
        });
        // SAFETY: The test still retains its software fence; completion must
        // win over a zero timeout in both the wrapper and direct default op.
        unsafe {
            crate::compat::drm::sync::dma_fence::dma_fence_signal(fence);
            assert_eq!(
                crate::compat::drm::sync::dma_fence::dma_fence_wait_timeout(fence, false, 0),
                1
            );
            assert_eq!(
                crate::compat::drm::sync::dma_fence::dma_fence_default_wait(fence, false, 0),
                1
            );
        }
    }
}
