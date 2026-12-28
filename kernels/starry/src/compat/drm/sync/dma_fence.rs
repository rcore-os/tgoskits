// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors.
//! Fence core behind the `dma_fence_*` C ABI: reference counting, one-shot
//! signaling with completion callbacks, blocking waits, status and timestamp
//! queries, and the shared default ops table. Fence containers live in
//! `dma_fence_array` and `dma_fence_chain`; reservation objects live in
//! `dma_resv`.
//!
//! The symbols are exported once from this module so that drivers and the
//! kernel side link the same definitions.

#[cfg(any(not(test), axtest))]
use core::time::Duration;
use core::{
    ffi::{c_char, c_int, c_long, c_ulong, c_void},
    mem::{ManuallyDrop, offset_of},
    ptr,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use crate::compat::drm::runtime::{
    config::{CONFIG_HZ, EINVAL, ENOENT, ERESTARTSYS, MAX_SCHEDULE_TIMEOUT},
    list::{init_list_head, list_add_tail, list_del_init, list_empty, list_splice_init},
    memory::{kfree, kref_init, kref_put, kzalloc_obj, refcount_inc_not_zero},
    types::{
        DmaFence, DmaFenceCb, DmaFenceLock, DmaFenceOps, DmaFenceTimestamp, Kref, ListHead, RawLock,
    },
};
#[cfg(all(test, not(axtest)))]
use crate::compat::drm::test_support::{host_wait_timeout_until, host_wake_all};

/// Composite identity is private to the DRM fence protocol, not an ops ABI.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FenceKind {
    Ordinary,
    Array,
    Chain,
}

/// # Safety
/// `fence` is live and retains its immutable operations table.
pub(super) unsafe fn fence_kind(fence: *const DmaFence) -> FenceKind {
    // SAFETY: The caller retains the header and its immutable table.
    let ops = unsafe { (*fence).ops };
    if ops == core::ptr::addr_of!(super::dma_fence_array::DMA_FENCE_ARRAY_OPS).cast() {
        FenceKind::Array
    } else if ops == core::ptr::addr_of!(super::dma_fence_chain::DMA_FENCE_CHAIN_OPS).cast() {
        FenceKind::Chain
    } else {
        FenceKind::Ordinary
    }
}

/// Bit positions of `DmaFence::flags`, matching the layout drivers test directly.
pub const DMA_FENCE_FLAG_INLINE_LOCK_BIT: u32 = 1;
/// Flag bit indicating that the fence has completed signaling.
pub const DMA_FENCE_FLAG_SIGNALED_BIT: u32 = 3;
/// Flag bit indicating that the stored timestamp has been published.
pub const DMA_FENCE_FLAG_TIMESTAMP_BIT: u32 = 4;
/// Monotonic first-arm claim. For composites this does not mean that member
/// subscriptions have all been installed; the claimant owns their progress.
pub const DMA_FENCE_FLAG_ENABLE_SIGNAL_BIT: u32 = 5;

const NANOS_PER_SECOND: u64 = 1_000_000_000;
/// Names reported when a fence has no driver-provided ops or name hook.
static DRIVER_NAME_FALLBACK: &[u8] = b"dma-fence\0";
static TIMELINE_NAME_FALLBACK: &[u8] = b"work\0";

/// Wake every thread blocked on a fence condition after a signal transition.
pub unsafe fn wake_dma_fence_waiters(_fence: *mut DmaFence) {
    // SAFETY: the caller has just published a terminal state for this live
    // fence, so its owner-specific queue can be notified.
    #[cfg(any(not(test), axtest))]
    unsafe {
        (*_fence).waiters.notify_all()
    };
    #[cfg(all(test, not(axtest)))]
    host_wake_all();
}

/// Convert scheduler ticks to nanoseconds at the configured tick rate.
const fn ticks_to_nanos(ticks: u64) -> u64 {
    ticks.saturating_mul(NANOS_PER_SECOND) / CONFIG_HZ as u64
}

/// Convert nanoseconds to whole scheduler ticks at the configured tick rate.
const fn nanos_to_ticks(nanos: u64) -> u64 {
    nanos.saturating_mul(CONFIG_HZ as u64) / NANOS_PER_SECOND
}

/// Mask for one flag bit of `DmaFence::flags`.
const fn flag(bit: u32) -> usize {
    1usize << bit
}

/// Task pointer for the current context, or null when there is none.
fn current_task_ptr() -> *mut c_void {
    match crate::compat::drm::session::descriptor::current_task_id().map(usize::try_from) {
        Some(Ok(id)) if id != 0 => id as *mut c_void,
        _ => ptr::null_mut(),
    }
}

/// Whether a signal is pending for `task`. A null task has nothing pending.
///
/// # Safety
/// `task` must be null or a task pointer valid for the scheduler's signal query.
unsafe fn interrupt_pending(task: *mut c_void) -> bool {
    // SAFETY: the null case is answered locally; any other pointer is forwarded
    // to the scheduler query under this function's contract.
    !task.is_null() && unsafe { crate::compat::drm::runtime::signal::signal_pending_state(1, task) }
}

/// Atomic view of the flags word of a fence.
///
/// # Safety
/// `fence` must point to a live `DmaFence`. Every access to `flags` made while
/// the returned reference is alive must go through this atomic view.
unsafe fn flag_word<'a>(fence: *mut DmaFence) -> &'a AtomicUsize {
    // SAFETY: `flags` is a naturally aligned word inside a live fence, and the
    // atomic view has the same size and alignment on this x86_64-only target.
    unsafe { AtomicUsize::from_ptr(ptr::addr_of_mut!((*fence).flags).cast()) }
}

/// Acquire-load a flag bit.
///
/// # Safety
/// `fence` must point to a live `DmaFence`.
pub(crate) unsafe fn test_flag(fence: *mut DmaFence, bit: u32) -> bool {
    // SAFETY: forwarded to `flag_word`, which has the same liveness requirement.
    unsafe { flag_word(fence).load(Ordering::Acquire) & flag(bit) != 0 }
}

/// Whether the fence is in the signaled state.
///
/// # Safety
/// `fence` must point to a live `DmaFence`.
pub(crate) unsafe fn is_done_flag(fence: *mut DmaFence) -> bool {
    // SAFETY: forwarded to `test_flag` with the same liveness requirement.
    unsafe { test_flag(fence, DMA_FENCE_FLAG_SIGNALED_BIT) }
}

/// The callback list head, which shares storage with the timestamp until the
/// fence signals.
///
/// # Safety
/// `fence` must point to a live `DmaFence` that has not yet signaled.
unsafe fn callback_list(fence: *mut DmaFence) -> *mut ListHead {
    // SAFETY: the union member is a valid list head while the fence is pending.
    unsafe { ptr::addr_of_mut!((*fence).timestamp_union.cb_list).cast::<ListHead>() }
}

/// The lock protecting a fence: its inline lock when the inline bit is set,
/// otherwise the external lock recorded at init.
///
/// # Safety
/// `fence` must point to a live, initialized `DmaFence`.
unsafe fn lock_of(fence: *mut DmaFence) -> *mut RawLock {
    // SAFETY: the inline bit decides which union member is valid, and init
    // writes exactly that member before the fence is published.
    if unsafe { test_flag(fence, DMA_FENCE_FLAG_INLINE_LOCK_BIT) } {
        unsafe { ptr::addr_of_mut!((*fence).lock.inline_lock) }
    } else {
        unsafe { (*fence).lock.extern_lock }
    }
}

/// Retire a producer's locked callback before disposing of callback-owned data.
///
/// # Safety
/// The caller owns a fence reference and retains its external lock owner.
/// It holds no raw/RT guard, in particular not this fence lock.
pub(crate) unsafe fn dma_fence_synchronize_callbacks(fence: *mut DmaFence) {
    // SAFETY: The caller's owned reference and lock owner pin this same lock
    // until its guard has released both IRQ and preemption state.
    let lock = unsafe { &*lock_of(fence) };
    // SAFETY: The lock is initialized and lives for this local borrow.
    let guard = unsafe { lock.lock_irqsave() };
    drop(guard);
}

/// Ops table of a fence, or `None` when the fence has none.
///
/// # Safety
/// `fence` must be null or point to a live `DmaFence`. The returned reference
/// must not outlive the ops table, which the fence's contract keeps alive.
unsafe fn ops_of<'a>(fence: *mut DmaFence) -> Option<&'a DmaFenceOps> {
    if fence.is_null() {
        return None;
    }
    // SAFETY: the fence is live, and `ops` is either null or a table that
    // outlives the fence by contract.
    unsafe { (*fence).ops.cast::<DmaFenceOps>().as_ref() }
}

/// Take a new reference to a fence the caller already owns.
///
/// Null is passed through unchanged so that null request and fence pointers
/// stay interoperable with the callers.
///
/// # Safety
///
/// `fence` must be null or point to a live fence on which the caller holds a
/// reference.
pub unsafe extern "C" fn dma_fence_get(fence: *mut DmaFence) -> *mut DmaFence {
    if fence.is_null() {
        return fence;
    }
    // SAFETY: the caller owns a reference, so the fence and its refcount are
    // live memory.
    let took = refcount_inc_not_zero(unsafe { &(*fence).refcount.refcount });
    assert!(took, "dma_fence_get requires an owned live fence reference");
    fence
}

/// Drop one reference. The final drop runs the driver's release hook, or
/// reclaims its allocation directly when the driver has none.
///
/// # Safety
/// `fence` must be null or point to a live fence for which the caller owns one
/// reference. Each owned reference may be put exactly once. The fence's ops
/// table and release callback must remain valid until the final put completes.
pub unsafe extern "C" fn dma_fence_put(fence: *mut DmaFence) {
    if fence.is_null() {
        return;
    }
    // SAFETY: one owned reference is being dropped, and `release_final` is the
    // only path that can free the fence.
    unsafe { kref_put(ptr::addr_of_mut!((*fence).refcount), release_final) };
}

/// Relinquish a composite traversal's reference without running a final
/// destructor inside the caller's raw critical section.
///
/// # Safety
/// The caller transfers one live reference. If it can be the last, no guard
/// borrowing this fence's own allocation may remain; composite callers retain
/// their own head and only retire displaced predecessor allocations here.
pub(crate) unsafe extern "C" fn dma_fence_put_deferred(fence: *mut DmaFence) {
    if !fence.is_null() {
        // SAFETY: The transferred reference has the same single decrement as
        // dma_fence_put; only final disposal is handed to the prepared work item.
        unsafe { kref_put(ptr::addr_of_mut!((*fence).refcount), queue_final_release) };
    }
}

/// # Safety
/// This is the unique zero-refcount transition of an initialized fence.
unsafe extern "C" fn queue_final_release(refcount: *mut Kref) {
    // SAFETY: The allocation is retained by this unique final owner, not freed.
    let fence = unsafe {
        refcount
            .byte_sub(core::mem::offset_of!(DmaFence, refcount))
            .cast::<DmaFence>()
    };
    // SAFETY: The initialized one-shot item now owns the zero-count allocation.
    unsafe {
        assert!(crate::compat::drm::runtime::workqueue::queue_work(
            ptr::addr_of_mut!((*fence).release_work),
        ))
    };
}

/// # Safety
/// The executor owns the sole final-release responsibility for this fence.
unsafe fn deferred_final_release(work: *mut crate::compat::drm::runtime::workqueue::WorkItem) {
    // SAFETY: The item is embedded in the retained final-owner allocation.
    let fence = unsafe {
        work.byte_sub(core::mem::offset_of!(DmaFence, release_work))
            .cast::<DmaFence>()
    };
    // SAFETY: No raw/RT guard is held here, and release_final consumes the
    // unique final owner exactly as the synchronous zero-count path does.
    unsafe { release_final(ptr::addr_of_mut!((*fence).refcount)) };
}

/// Recover the fence that embeds `refcount`.
///
/// # Safety
/// `refcount` must point at the `refcount` field of a `DmaFence`.
unsafe fn fence_of_refcount(refcount: *mut Kref) -> *mut DmaFence {
    // SAFETY: the refcount field sits at a fixed offset inside its fence.
    unsafe {
        refcount
            .cast::<u8>()
            .sub(offset_of!(DmaFence, refcount))
            .cast::<DmaFence>()
    }
}

/// Final-reference handler for every fence put path.
///
/// # Safety
/// `refcount` must point at the `refcount` field of a fence whose last
/// reference was just dropped.
unsafe extern "C" fn release_final(refcount: *mut Kref) {
    if refcount.is_null() {
        return;
    }
    // SAFETY: per this function's contract the refcount belongs to a fence.
    let fence = unsafe { fence_of_refcount(refcount) };
    // SAFETY: The operations table is immutable throughout the fence's
    // lifetime. Only this final owner can release the underlying storage.
    unsafe {
        match ops_of(fence).and_then(|ops| ops.release) {
            Some(hook) => hook(fence),
            None => kfree(fence),
        }
    }
}

/// Push an absolute monotonic deadline to the fence's driver hook.
///
/// The hook borrows the fence and may run under an unrelated raw guard.
/// It must not block or synchronously dispose of a displaced final reference.
/// Composite hooks forward the same deadline outside their own slot locks.
///
/// # Safety
/// `fence` must be null or point to a live fence held by the caller. Its ops
/// table, deadline callback, and callback-owned state must remain valid for the
/// duration of the call.
pub unsafe extern "C" fn dma_fence_set_deadline(fence: *mut DmaFence, deadline: i64) {
    // SAFETY: the fence is live per this function's contract.
    if let Some(hook) = unsafe { ops_of(fence) }.and_then(|table| table.set_deadline) {
        // SAFETY: the driver hook is valid for the fence per the contract.
        unsafe { hook(fence, deadline) };
    }
}

#[cfg(all(test, not(axtest)))]
/// Return the spinlock protecting a fence.
///
/// # Safety
/// `fence` must point to a live initialized fence whose inline or external
/// lock remains allocated and initialized for the fence's lifetime.
pub unsafe extern "C" fn dma_fence_spinlock(fence: *mut DmaFence) -> *mut RawLock {
    assert!(!fence.is_null());
    // SAFETY: the fence is live per this function's contract.
    unsafe { lock_of(fence) }
}

static CONTEXT_IDS: AtomicU64 = AtomicU64::new(1);

/// Reserve `num` consecutive fence context identifiers and return the first.
pub extern "C" fn dma_fence_context_alloc(num: u32) -> u64 {
    CONTEXT_IDS.fetch_add(u64::from(num), Ordering::Relaxed)
}

/// Arm driver signaling for a fence, at most once. If the driver reports that
/// the fence has already completed, the fence is signaled here.
///
/// # Safety
/// `fence` must point to a live initialized fence held by the caller. Its ops
/// table, lock, `enable_signaling` callback, and callback-owned state must stay
/// valid for the call. Ordinary driver hooks run under the fence lock with
/// their original non-reentrancy contract. Composite member hooks run outside
/// the parent lock under the unique claimant's reference.
pub unsafe extern "C" fn dma_fence_enable_sw_signaling(fence: *mut DmaFence) {
    assert!(!fence.is_null());
    // SAFETY: The caller retains the initialized header and operations table.
    if unsafe { fence_kind(fence) } != FenceKind::Ordinary {
        // SAFETY: No callback is published by this form of the same protocol.
        unsafe { composite_register(fence, None) };
        return;
    }
    // SAFETY: the fence is live per the contract; the guard releases the lock.
    let lock = unsafe { &*lock_of(fence) };
    // SAFETY: The caller retains the fence and its external lock owner for this scope.
    let _guard = unsafe { lock.lock_irqsave() };
    // SAFETY: The ordinary driver's hook retains its original locked contract.
    unsafe { arm_ordinary_locked(fence) };
}

/// Set the ordinary fence's enable-signal bit and call its locked hook once.
///
/// # Safety
/// `fence` must be a live ordinary fence whose lock is held by the caller.
unsafe fn arm_ordinary_locked(fence: *mut DmaFence) {
    let bit = flag(DMA_FENCE_FLAG_ENABLE_SIGNAL_BIT);
    // SAFETY: the fence is live, and the fetch_or reports the earlier state.
    let before = unsafe { flag_word(fence).fetch_or(bit, Ordering::AcqRel) };
    // SAFETY: the fence is live.
    if before & bit != 0 || unsafe { is_done_flag(fence) } {
        return;
    }
    // SAFETY: the fence is live and its ops table is valid by contract.
    let hook = unsafe { ops_of(fence) }.and_then(|table| table.enable_signaling);
    if let Some(hook) = hook {
        // SAFETY: the driver hook is valid and runs under the fence lock.
        if !unsafe { hook(fence) } {
            // SAFETY: the driver reports nothing left to wait for; the lock is held.
            unsafe { signal_with_lock(fence, None) };
        }
    }
}

/// Detach a callback from its fence if it is still queued.
///
/// Returns true when the callback was queued and is now removed, and false when
/// it had already run or was never queued.
///
/// # Safety
/// `fence` must be a live initialized fence held by the caller. `cb` must be a
/// live callback record whose list node is either self-linked or currently
/// linked on this fence; keep its storage alive until this call returns or the
/// callback has completed.
pub unsafe extern "C" fn dma_fence_remove_callback(
    fence: *mut DmaFence,
    cb: *mut DmaFenceCb,
) -> bool {
    assert!(!fence.is_null() && !cb.is_null());
    // SAFETY: the fence is live per the contract; the guard releases the lock.
    let lock = unsafe { &*lock_of(fence) };
    // SAFETY: The caller retains the fence and its external lock owner for this scope.
    let _guard = unsafe { lock.lock_irqsave() };
    // SAFETY: `cb` is live per the contract, and its node is valid to inspect
    // under the fence lock.
    unsafe {
        let node = ptr::addr_of_mut!((*cb).node);
        let queued = !list_empty(&*node);
        if queued {
            list_del_init(node);
        }
        queued
    }
}

/// Default blocking wait for fence ops that do not supply their own.
///
/// Returns the remaining ticks (at least 1) once the fence signals. Returns 0
/// on timeout, `-ERESTARTSYS` when an interruptible wait sees a pending signal,
/// and `-EINVAL` for a null fence. A timeout of `MAX_SCHEDULE_TIMEOUT` waits
/// without bound.
///
/// # Safety
/// `fence` must be null or point to a live initialized fence, and the caller
/// must hold a reference to it for the duration of this potentially blocking
/// wait. Do not hold the fence's spinlock while waiting.
pub unsafe extern "C" fn dma_fence_default_wait(
    fence: *mut DmaFence,
    interruptible: bool,
    timeout: c_long,
) -> c_long {
    if fence.is_null() {
        return -(EINVAL as c_long);
    }
    // SAFETY: the fence is live per the contract.
    let done = || unsafe { is_done_flag(fence) };
    if done() {
        return if timeout != 0 { timeout } else { 1 };
    }
    let task = current_task_ptr();
    // SAFETY: `task` is null or the current task, as produced by `current_task_ptr`.
    let interrupted = || interruptible && unsafe { interrupt_pending(task) };
    if interrupted() {
        return -(ERESTARTSYS as c_long);
    }
    if timeout == 0 {
        return 0;
    }

    let started = crate::compat::drm::runtime::clock::now_ns();
    let timeout_ns = if timeout == MAX_SCHEDULE_TIMEOUT as c_long {
        None
    } else {
        Some(ticks_to_nanos(timeout.max(0) as u64))
    };
    let ready = || done() || interrupted();
    #[cfg(any(not(test), axtest))]
    let timed_out = if let Some(timeout_ns) = timeout_ns {
        unsafe {
            (*fence)
                .waiters
                .wait_timeout_until(Duration::from_nanos(timeout_ns), ready)
        }
    } else {
        unsafe { (*fence).waiters.wait_until(ready) };
        false
    };
    #[cfg(all(test, not(axtest)))]
    let timed_out = host_wait_timeout_until(timeout_ns, &ready);
    if timed_out {
        return 0;
    }
    if !done() {
        return if interrupted() {
            -(ERESTARTSYS as c_long)
        } else {
            0
        };
    }
    if timeout == MAX_SCHEDULE_TIMEOUT as c_long {
        return timeout;
    }
    let spent_ticks =
        nanos_to_ticks(crate::compat::drm::runtime::clock::now_ns().saturating_sub(started));
    timeout.saturating_sub(spent_ticks as c_long).max(1)
}

/// Wait up to `timeout` ticks for a fence to signal.
///
/// Returns the remaining ticks (at least 1) once signaled, or 0 on timeout. A
/// timeout of `MAX_SCHEDULE_TIMEOUT` waits without bound and reports the full
/// budget back on success, because a shortened value of 1 would make a
/// reservation-wait loop give up after a single tick on the next fence.
///
/// # Safety
/// `fence` must point to a live initialized fence and the caller must retain a
/// reference for the duration of the potentially blocking wait. Do not hold
/// its spinlock while waiting; execution must be in a context allowed to block.
pub unsafe extern "C" fn dma_fence_wait_timeout(
    fence: *mut DmaFence,
    interruptible: bool,
    timeout: c_long,
) -> c_long {
    assert!(!fence.is_null());
    assert!(
        timeout >= 0,
        "dma_fence_wait_timeout() with negative timeout"
    );
    // SAFETY: the fence is live per the contract.
    if unsafe { dma_fence_is_signaled(fence) } {
        return if timeout != 0 { timeout } else { 1 };
    }
    if timeout == 0 {
        return 0;
    }
    // SAFETY: the fence is live and the caller may block, per the contract.
    unsafe { dma_fence_enable_sw_signaling(fence) };

    // The driver hook and the default implementation share Linux's return
    // contract: positive remaining ticks, zero timeout, negative interruption.
    // SAFETY: The caller retains the live fence, including its static ops table.
    let wait = unsafe { ops_of(fence) }
        .and_then(|ops| ops.wait)
        .unwrap_or(dma_fence_default_wait);
    // SAFETY: Forward the same reference, sleepability and timeout contract.
    unsafe { wait(fence, interruptible, timeout) }
}

/// Initialize a fence in caller-provided storage.
///
/// A null `lock` selects the fence's own inline lock; a non-null `lock` is used
/// as an external lock. The fence starts pending with one reference.
///
/// # Safety
/// `fence` must point to writable, properly aligned, uninitialized `DmaFence`
/// storage that is not yet published. `ops` must point to a stable, valid
/// table that outlives the fence. A non-null `lock` must point to a stable,
/// initialized external lock that outlives the fence; a null `lock` selects
/// and initializes the fence's inline lock. Publish the fence to other threads
/// only after this call returns.
pub unsafe extern "C" fn dma_fence_init(
    fence: *mut DmaFence,
    ops: *const DmaFenceOps,
    lock: *mut RawLock,
    context: u64,
    seqno: u64,
) {
    assert!(!fence.is_null() && !ops.is_null());
    // SAFETY: the storage is writable and uninitialized per the contract, so
    // every field is written with `write` or plain assignment of a Copy value
    // before anything reads it.
    unsafe {
        // This lock record is DRM-internal. Both alternatives are initialized
        // explicitly; the flag selects which one protects the fence.
        ptr::addr_of_mut!((*fence).lock).write(DmaFenceLock {
            extern_lock: lock,
            inline_lock: RawLock::new(),
        });
        ptr::addr_of_mut!((*fence).flags).write(if lock.is_null() {
            flag(DMA_FENCE_FLAG_INLINE_LOCK_BIT) as c_ulong
        } else {
            0
        });
        ptr::addr_of_mut!((*fence).ops).write(ops.cast());
        ptr::addr_of_mut!((*fence).timestamp_union).write(DmaFenceTimestamp {
            cb_list: ManuallyDrop::new(ListHead {
                next: ptr::null_mut(),
                prev: ptr::null_mut(),
            }),
        });
        init_list_head(callback_list(fence));
        (*fence).context = context;
        (*fence).seqno = seqno;
        (*fence).error = 0;
        ptr::addr_of_mut!((*fence).waiters).write(ax_task::sync::WaitQueue::new());
        ptr::addr_of_mut!((*fence).release_work).write(
            crate::compat::drm::runtime::workqueue::WorkItem::new(deferred_final_release),
        );
        kref_init(ptr::addr_of_mut!((*fence).refcount));
    }
}

/// Record a negative error on a fence. Zero and null are ignored.
///
/// # Safety
/// `fence` must be null or point to a live initialized fence held by the
/// caller. The caller must serialize error updates with signaling/status
/// observation according to the owning fence driver's locking rules.
pub unsafe extern "C" fn dma_fence_set_error(fence: *mut DmaFence, error: c_int) {
    if fence.is_null() || error == 0 {
        return;
    }
    // Array members and explicit errors share private atomic staging. Only
    // the terminal publisher writes the final base.error under the parent lock.
    if unsafe { fence_kind(fence) } == FenceKind::Array {
        unsafe { super::dma_fence_array::stage_error(fence, error) };
        return;
    }
    // SAFETY: the fence is live and the caller serializes the update per the contract.
    unsafe { (*fence).error = error };
}

/// Whether a fence has completed, querying the driver's hook when the flag is
/// still clear. A completion seen through the hook is published through the
/// normal signal path, so waiters and callbacks observe it.
///
/// # Safety
/// `fence` must be null or point to a live initialized fence that is not being
/// freed or reinitialized concurrently. Concurrent signaling is permitted.
/// The driver's optional signaled callback and its state must remain valid
/// until this call returns.
pub unsafe extern "C" fn dma_fence_is_signaled(fence: *mut DmaFence) -> bool {
    if fence.is_null() {
        return false;
    }
    // SAFETY: the fence is live per the contract.
    if unsafe { is_done_flag(fence) } {
        return true;
    }
    // SAFETY: Composites must never query a member while holding their own lock.
    if unsafe { fence_kind(fence) } != FenceKind::Ordinary {
        return unsafe { composite_status(fence) } != 0;
    }
    // SAFETY: the fence is live per the contract.
    let done = unsafe { driver_reports_done(fence) };
    if done {
        // SAFETY: the fence is live; signaling takes the lock itself.
        unsafe { dma_fence_signal(fence) };
    }
    done
}

/// Ask the driver's signaled hook whether the fence has completed.
///
/// # Safety
/// `fence` must point to a live initialized fence whose ops table is valid.
unsafe fn driver_reports_done(fence: *mut DmaFence) -> bool {
    // SAFETY: The caller retains the fence and its immutable operations table.
    unsafe {
        ops_of(fence)
            .and_then(|ops| ops.signaled)
            .is_some_and(|hook| hook(fence))
    }
}

/// Signal a fence while its lock is held. Pending callbacks are detached under
/// the lock, then run in order before this returns.
///
/// # Safety
/// `fence` must be null or a live initialized fence whose lock is held by the
/// caller. Queued callback records and their state must remain live until
/// their callbacks return.
unsafe fn signal_with_lock(fence: *mut DmaFence, timestamp: Option<i64>) {
    if fence.is_null() {
        return;
    }
    // SAFETY: the fence is live and the lock is held per the contract.
    if unsafe { is_done_flag(fence) } {
        return;
    }
    let mut pending = ListHead {
        next: ptr::null_mut(),
        prev: ptr::null_mut(),
    };
    let pending_head: *mut ListHead = &mut pending;
    // SAFETY: Only this first terminal publisher writes the array's final
    // error. Member callbacks update separate atomic staging, never base.error.
    if unsafe { fence_kind(fence) } == FenceKind::Array {
        unsafe { super::dma_fence_array::publish_error_locked(fence) };
    }
    // SAFETY: the local list head is valid; the callback list is valid while
    // pending, and it is emptied before the timestamp overwrites that storage.
    unsafe {
        init_list_head(pending_head);
        list_splice_init(callback_list(fence), pending_head);
        (*fence).timestamp_union.timestamp =
            timestamp.unwrap_or_else(|| crate::compat::drm::runtime::clock::now_ns() as i64);
        flag_word(fence).fetch_or(
            flag(DMA_FENCE_FLAG_SIGNALED_BIT) | flag(DMA_FENCE_FLAG_TIMESTAMP_BIT),
            Ordering::Release,
        );
    }
    loop {
        // SAFETY: `pending_head` names the local list, which is only mutated here.
        if unsafe { list_empty(&*pending_head) } {
            break;
        }
        // SAFETY: the list is non-empty, so `next` is a queued callback node.
        let node = unsafe { (*pending_head).next };
        // SAFETY: the node was just found on our local list.
        unsafe { list_del_init(node) };
        let cb = node.cast::<DmaFenceCb>();
        // SAFETY: `cb` is a callback record whose node was queued on this fence.
        if let Some(run) = unsafe { (*cb).func } {
            // SAFETY: the callback's storage is live until it returns, per the
            // contract of `dma_fence_add_callback`.
            unsafe { run(fence, cb) };
        }
    }
    // SAFETY: `fence` remains live while signaling publishes the terminal state.
    unsafe { wake_dma_fence_waiters(fence) };
}

/// Signal a fence and run its completion callbacks.
///
/// # Safety
/// `fence` must be null or point to a live initialized fence whose lock and
/// ops remain valid. Any queued callback records and their state must remain
/// live until their callbacks return; callbacks run inline before this call
/// finishes.
pub unsafe extern "C" fn dma_fence_signal(fence: *mut DmaFence) {
    if fence.is_null() {
        return;
    }
    // SAFETY: the fence is live per the contract; the guard releases the lock.
    let lock = unsafe { &*lock_of(fence) };
    // SAFETY: The caller retains the fence and its external lock owner for this scope.
    let _guard = unsafe { lock.lock_irqsave() };
    // SAFETY: the lock is held by `_guard`.
    unsafe { signal_with_lock(fence, None) };
}

/// Signal a fence with an explicit completion timestamp.
///
/// # Safety
/// `fence` must be null or point to a live initialized fence whose lock and
/// operations remain valid. Any queued callback records and their state must
/// remain live until their callbacks return; callbacks run inline before this
/// call finishes.
pub unsafe extern "C" fn dma_fence_signal_timestamp(fence: *mut DmaFence, timestamp: i64) {
    if fence.is_null() {
        return;
    }
    // SAFETY: the fence is live per the contract; the guard releases the lock.
    let lock = unsafe { &*lock_of(fence) };
    // SAFETY: The caller retains the fence and its external lock owner for this scope.
    let _guard = unsafe { lock.lock_irqsave() };
    // SAFETY: the lock is held by `_guard`.
    unsafe { signal_with_lock(fence, Some(timestamp)) };
}

/// Register a completion callback, or report that the fence already signaled.
///
/// Returns 0 when the callback was queued, `-ENOENT` when the fence had already
/// signaled, and `-EINVAL` for null arguments.
///
/// # Safety
/// `fence` must be a live initialized fence held by the caller. `callback`
/// must point to writable, live callback storage whose node is not linked on
/// any list; retain it and the state used by `function` until it is removed or
/// the callback has completed. `function` must remain valid code for that
/// interval. A successful callback may run before this function returns; do
/// not access transferred storage after success. -ENOENT never invokes this
/// callback. Removal racing before insertion cannot cancel a future insertion.
pub unsafe extern "C" fn dma_fence_add_callback(
    fence: *mut DmaFence,
    callback: *mut DmaFenceCb,
    function: unsafe extern "C" fn(*mut DmaFence, *mut DmaFenceCb),
) -> c_int {
    if fence.is_null() || callback.is_null() {
        return -EINVAL;
    }
    // SAFETY: The caller retains the immutable table and private callback.
    if unsafe { fence_kind(fence) } != FenceKind::Ordinary {
        return unsafe { composite_register(fence, Some((callback, function))) };
    }
    // SAFETY: the fence is live per the contract; the guard releases the lock.
    let lock = unsafe { &*lock_of(fence) };
    // SAFETY: The caller retains the fence and its external lock owner for this scope.
    let _guard = unsafe { lock.lock_irqsave() };
    // Callback registration is itself a request for driver/composite
    // signaling (Linux __dma_fence_enable_signaling). Merely linking the
    // node can leave a poller asleep with no producer armed to notify it.
    // SAFETY: The caller owns writable, unlinked callback storage and the
    // live fence lock is held through arming and list publication.
    unsafe {
        init_list_head(ptr::addr_of_mut!((*callback).node));
        arm_ordinary_locked(fence);
    }
    // SAFETY: Arming can synchronously complete the fence under this lock.
    if unsafe { is_done_flag(fence) } {
        return -ENOENT;
    }
    // SAFETY: the callback storage is writable and unlinked per the contract,
    // and the fence's pending list is valid while the lock is held.
    unsafe {
        (*callback).func = Some(function);
        let node = ptr::addr_of_mut!((*callback).node);
        init_list_head(node);
        list_add_tail(node, callback_list(fence));
    }
    0
}

/// # Safety
/// The parent guard is held, and this caller owns an unlinked callback.
unsafe fn link_callback_locked(
    fence: *mut DmaFence,
    callback: *mut DmaFenceCb,
    function: unsafe extern "C" fn(*mut DmaFence, *mut DmaFenceCb),
) {
    // SAFETY: The guard serializes the list. This is the ownership transfer:
    // registration must not access the callback after releasing this guard.
    unsafe {
        (*callback).func = Some(function);
        list_add_tail(ptr::addr_of_mut!((*callback).node), callback_list(fence));
    }
}

/// Claim once under the parent lock, enter members without that lock, then
/// confirm/publish under the parent lock. Other registrants insert immediately
/// while the unique claimant (or its transferred callback/work) makes progress.
///
/// # Safety
/// The caller retains a live composite. An optional callback is exclusively
/// owned, unlinked storage retained until failure or callback/cancel retirement.
unsafe fn composite_register(
    fence: *mut DmaFence,
    callback: Option<(
        *mut DmaFenceCb,
        unsafe extern "C" fn(*mut DmaFence, *mut DmaFenceCb),
    )>,
) -> c_int {
    // SAFETY: The caller retains the header and external lock owner.
    let lock = unsafe { &*lock_of(fence) };
    {
        let _guard = unsafe { lock.lock_irqsave() };
        if let Some((node, _)) = callback {
            // SAFETY: The caller still exclusively owns this unlinked node.
            unsafe { init_list_head(ptr::addr_of_mut!((*node).node)) };
        }
        if unsafe { is_done_flag(fence) } {
            return -ENOENT;
        }
        let bit = flag(DMA_FENCE_FLAG_ENABLE_SIGNAL_BIT);
        let before = unsafe { flag_word(fence).fetch_or(bit, Ordering::AcqRel) };
        if before & bit != 0 {
            if let Some((node, function)) = callback {
                unsafe { link_callback_locked(fence, node, function) };
            }
            // A successful node is now owned by the list. Do not access it
            // after the guard drops: it may already have run before return.
            return 0;
        }
        // The first claimant pins all inline nodes and member references while
        // its own callback remains private, even if another publisher wins.
        unsafe { dma_fence_get(fence) };
    }

    // SAFETY: Static composite tables always provide this hook. The retained
    // parent pins all members. Only this claimant performs initial installation.
    let pending = unsafe {
        ops_of(fence)
            .and_then(|ops| ops.enable_signaling)
            .expect("composite arm hook")(fence)
    };
    let result = {
        let _guard = unsafe { lock.lock_irqsave() };
        if !pending {
            // This rechecks SIGNALED and cannot replace an earlier publisher's
            // error, timestamp or notifications.
            unsafe { signal_with_lock(fence, None) };
        }
        if unsafe { is_done_flag(fence) } {
            -ENOENT
        } else {
            if let Some((node, function)) = callback {
                unsafe { link_callback_locked(fence, node, function) };
            }
            0
        }
    };
    // Independent claimant ownership, not callback storage, is all we touch
    // after publication. The final put may destroy other objects: no guard.
    unsafe { dma_fence_put(fence) };
    result
}

/// # Safety
/// The live parent guard is held and a terminal state has been published.
unsafe fn published_status_locked(fence: *mut DmaFence) -> c_int {
    match unsafe { (*fence).error } {
        0 => 1,
        error => error,
    }
}

/// Query members without the parent guard, then confirm the monotonic result
/// under that guard. A separate reference survives callbacks/final retirement.
///
/// # Safety
/// The caller retains the live composite and external lock owner.
unsafe fn composite_status(fence: *mut DmaFence) -> c_int {
    let lock = unsafe { &*lock_of(fence) };
    {
        let _guard = unsafe { lock.lock_irqsave() };
        if unsafe { is_done_flag(fence) } {
            return unsafe { published_status_locked(fence) };
        }
        unsafe { dma_fence_get(fence) };
    }
    let done = unsafe { driver_reports_done(fence) };
    let status = {
        let _guard = unsafe { lock.lock_irqsave() };
        if done {
            unsafe { signal_with_lock(fence, None) };
        }
        if unsafe { is_done_flag(fence) } {
            unsafe { published_status_locked(fence) }
        } else {
            0
        }
    };
    unsafe { dma_fence_put(fence) };
    status
}

/// Block until a fence signals, or return `-ERESTARTSYS` if an interruptible
/// wait observes a pending task signal. Uninterruptible waits ignore signals.
///
/// # Safety
/// `fence` must be null or point to a live initialized fence, and the caller
/// must hold a reference throughout the wait. The caller must be in a context
/// allowed to block and must not hold the fence spinlock.
pub unsafe extern "C" fn dma_fence_wait(fence: *mut DmaFence, intr: bool) -> c_int {
    if fence.is_null() {
        return -EINVAL;
    }
    // SAFETY: The caller retains the fence and may sleep; this uses the same
    // signal predicate and native scheduler wake path as finite waits.
    let result = unsafe { dma_fence_wait_timeout(fence, intr, MAX_SCHEDULE_TIMEOUT as c_long) };
    if result < 0 { result as c_int } else { 0 }
}

/// Driver name of a fence, or a stable fallback when it has none.
///
/// # Safety
/// `fence` must be null or point to a live initialized fence held by the
/// caller. Its ops table and name callback must remain valid; any non-static
/// string returned by the callback must satisfy that callback's lifetime
/// contract.
pub unsafe extern "C" fn dma_fence_driver_name(fence: *mut DmaFence) -> *const c_char {
    let fallback = DRIVER_NAME_FALLBACK.as_ptr().cast();
    // SAFETY: the fence is live per the contract, or null is handled by `ops_of`.
    match unsafe { ops_of(fence) }.and_then(|table| table.get_driver_name) {
        // SAFETY: the name hook is valid for this fence by contract.
        Some(hook) => unsafe { hook(fence) },
        None => fallback,
    }
}

/// Timeline name of a fence, or a stable fallback when it has none.
///
/// # Safety
/// `fence` must be null or point to a live initialized fence held by the
/// caller. Its ops table and name callback must remain valid, and the returned
/// C string must remain valid according to the callback's lifetime contract.
pub unsafe extern "C" fn dma_fence_timeline_name(fence: *mut DmaFence) -> *const c_char {
    let fallback = TIMELINE_NAME_FALLBACK.as_ptr().cast();
    // SAFETY: the fence is live per the contract, or null is handled by `ops_of`.
    match unsafe { ops_of(fence) }.and_then(|table| table.get_timeline_name) {
        // SAFETY: the name hook is valid for this fence by contract.
        Some(hook) => unsafe { hook(fence) },
        None => fallback,
    }
}

/// Release the allocation after a container has dropped its members.
///
/// # Safety
/// The caller must own the final release of a kernel-allocated fence.
pub(crate) unsafe fn dma_fence_free(fence: *mut DmaFence) {
    // SAFETY: Every reachable slot retains a counted reference.
    unsafe { kfree(fence) };
}

/// Status of an ordinary fence under its lock: 0 while pending, otherwise the
/// recorded error (negative), or 1 when it completed without one. A completion
/// seen through the driver hook is published here, under the lock held by the
/// caller.
///
/// # Safety
/// `fence` must be a live initialized fence whose lock is held by the caller.
unsafe fn ordinary_status_with_lock(fence: *mut DmaFence) -> c_int {
    // SAFETY: the fence is live and locked per the contract.
    let done = unsafe { is_done_flag(fence) || driver_reports_done(fence) };
    if !done {
        return 0;
    }
    // SAFETY: the fence is live and locked, so the publish is race-free.
    unsafe { signal_with_lock(fence, None) };
    // SAFETY: the fence is live.
    match unsafe { (*fence).error } {
        0 => 1,
        error => error,
    }
}

/// Status of a fence: 0 while pending, the recorded error (negative), or 1 when
/// it completed without one.
///
/// # Safety
/// `fence` must be a live fence.
pub unsafe fn dma_fence_get_status(fence: *mut DmaFence) -> c_int {
    // SAFETY: The caller retains the initialized fence and immutable table.
    if unsafe { fence_kind(fence) } != FenceKind::Ordinary {
        return unsafe { composite_status(fence) };
    }
    // SAFETY: the fence is live per the contract; the guard releases the lock.
    let lock = unsafe { &*lock_of(fence) };
    // SAFETY: The caller retains the fence and its external lock owner for this scope.
    let _guard = unsafe { lock.lock_irqsave() };
    // SAFETY: the lock is held by `_guard`.
    unsafe { ordinary_status_with_lock(fence) }
}

/// Signal time of a fence. A pending fence reports the current time.
///
/// # Safety
/// `fence` must be a live fence.
pub unsafe fn dma_fence_timestamp(fence: *mut DmaFence) -> i64 {
    // SAFETY: the fence is live per the contract.
    if !unsafe { dma_fence_is_signaled(fence) } {
        return crate::compat::drm::runtime::clock::now_ns() as i64;
    }
    // The signaling thread sets the timestamp flag after storing the timestamp,
    // so waiting for that flag makes the stored value visible.
    // SAFETY: the fence is live per the contract.
    while !unsafe { test_flag(fence, DMA_FENCE_FLAG_TIMESTAMP_BIT) } {
        core::hint::spin_loop();
    }
    // SAFETY: the timestamp flag is set, so the union holds the timestamp.
    unsafe { (*fence).timestamp_union.timestamp }
}

/// Whether `f1` was issued after `f2` on the same ops table. Sequence numbers
/// compare with wrap-around. Fences from different ops tables are never ordered.
///
/// # Safety
/// Both pointers must be live fences.
pub unsafe fn dma_fence_is_later(f1: *mut DmaFence, f2: *mut DmaFence) -> bool {
    // SAFETY: both fences are live per the contract.
    let (ops1, seq1, ops2, seq2) = unsafe { ((*f1).ops, (*f1).seqno, (*f2).ops, (*f2).seqno) };
    ops1 == ops2 && (seq1.wrapping_sub(seq2) as i64) > 0
}

unsafe extern "C" fn stub_name(_: *mut DmaFence) -> *const c_char {
    c"Unbound".as_ptr()
}

/// Shared ops table of fences created by `dma_fence_allocate_private_stub`.
static STUB_OPS: DmaFenceOps = DmaFenceOps {
    get_driver_name: Some(stub_name),
    get_timeline_name: Some(stub_name),
    enable_signaling: None,
    signaled: None,
    wait: None,
    release: None,
    set_deadline: None,
};

/// Allocate a fence that is already signaled at `timestamp` and belongs to no
/// driver. Returns null when allocation fails.
///
/// # Safety
/// Returned fences are released with `dma_fence_put` like any other fence.
pub unsafe fn dma_fence_allocate_private_stub(timestamp: i64) -> *mut DmaFence {
    let fence = kzalloc_obj::<DmaFence>();
    if fence.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: the allocation is fresh, zeroed, and not yet shared, so it can be
    // initialized and updated without synchronization.
    unsafe {
        dma_fence_init(fence, ptr::addr_of!(STUB_OPS), ptr::null_mut(), 0, 0);
        (*fence).timestamp_union.timestamp = timestamp;
        flag_word(fence).fetch_or(
            flag(DMA_FENCE_FLAG_ENABLE_SIGNAL_BIT)
                | flag(DMA_FENCE_FLAG_SIGNALED_BIT)
                | flag(DMA_FENCE_FLAG_TIMESTAMP_BIT),
            Ordering::Release,
        );
    }
    fence
}

#[cfg(all(test, not(axtest)))]
static PROBE_CALLS: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(test, not(axtest)))]
static PROBE_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[cfg(all(test, not(axtest)))]
unsafe extern "C" fn probe_signaled(_: *mut DmaFence) -> bool {
    PROBE_CALLS.fetch_add(1, Ordering::Relaxed);
    PROBE_READY.load(Ordering::Acquire)
}

#[cfg(all(test, not(axtest)))]
static PROBE_OPS: DmaFenceOps = DmaFenceOps {
    get_driver_name: Some(stub_name),
    get_timeline_name: Some(stub_name),
    enable_signaling: None,
    signaled: Some(probe_signaled),
    wait: None,
    release: None,
    set_deadline: None,
};

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn explicit_timestamp_survives_signal() {
        let mut fence = unsafe { core::mem::zeroed::<DmaFence>() };
        unsafe {
            dma_fence_init(&mut fence, ptr::addr_of!(STUB_OPS), ptr::null_mut(), 0, 1);
            dma_fence_signal_timestamp(&mut fence, 123_456_789);
        }

        assert!(unsafe { dma_fence_is_signaled(&mut fence) });
        assert_eq!(unsafe { dma_fence_timestamp(&mut fence) }, 123_456_789);
    }

    #[test]
    fn driver_hook_is_polled_until_it_reports_completion() {
        PROBE_CALLS.store(0, Ordering::Relaxed);
        PROBE_READY.store(false, Ordering::Release);
        let mut fence = unsafe { core::mem::zeroed::<DmaFence>() };
        unsafe {
            dma_fence_init(&mut fence, ptr::addr_of!(PROBE_OPS), ptr::null_mut(), 0, 3);
        }
        let flags_ptr = ptr::addr_of_mut!(fence.flags).cast::<usize>();
        let flag_at = || unsafe { AtomicUsize::from_ptr(flags_ptr) }.load(Ordering::Acquire);
        let signaled_bit = flag(DMA_FENCE_FLAG_SIGNALED_BIT);
        let timestamp_bit = flag(DMA_FENCE_FLAG_TIMESTAMP_BIT);

        assert!(!unsafe { dma_fence_is_signaled(&mut fence) });
        assert_eq!(PROBE_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(flag_at() & signaled_bit, 0);

        PROBE_READY.store(true, Ordering::Release);
        assert!(unsafe { dma_fence_is_signaled(&mut fence) });
        assert_eq!(PROBE_CALLS.load(Ordering::Relaxed), 2);
        assert_ne!(flag_at() & signaled_bit, 0);
        assert_ne!(flag_at() & timestamp_bit, 0);

        // Once the flag is set the driver hook is no longer consulted.
        assert!(unsafe { dma_fence_is_signaled(&mut fence) });
        assert_eq!(PROBE_CALLS.load(Ordering::Relaxed), 2);
    }
    #[test]
    fn callback_registration_requests_driver_completion_and_handles_already_done() {
        use core::sync::atomic::AtomicBool;

        #[repr(C)]
        struct Probe {
            base: DmaFence,
            pending: AtomicBool,
            requests: AtomicUsize,
            callbacks: AtomicUsize,
        }
        unsafe extern "C" fn enable(fence: *mut DmaFence) -> bool {
            // SAFETY: This ops table belongs only to the live Probe whose
            // first field is the base fence and whose storage outlives it.
            let probe = unsafe { &*fence.cast::<Probe>() };
            probe.requests.fetch_add(1, Ordering::Relaxed);
            probe.pending.load(Ordering::Acquire)
        }
        unsafe extern "C" fn completed(fence: *mut DmaFence, _: *mut DmaFenceCb) {
            // SAFETY: The callback receives the Probe's retained base fence.
            unsafe { &*fence.cast::<Probe>() }
                .callbacks
                .fetch_add(1, Ordering::Release);
        }
        static OPS: DmaFenceOps = DmaFenceOps {
            get_driver_name: None,
            get_timeline_name: None,
            enable_signaling: Some(enable),
            signaled: None,
            wait: None,
            release: None,
            set_deadline: None,
        };
        for pending in [true, false] {
            // SAFETY: dma_fence_init initializes the zero-valid base before use.
            let mut probe = Probe {
                base: unsafe { core::mem::zeroed() },
                pending: AtomicBool::new(pending),
                requests: AtomicUsize::new(0),
                callbacks: AtomicUsize::new(0),
            };
            // SAFETY: Local callback storage remains pinned until removal.
            let mut callback: DmaFenceCb = unsafe { core::mem::zeroed() };
            // SAFETY: Probe, callback and the immutable ops table remain live
            // throughout registration, simulated hardware completion and removal.
            let (result, requested, signaled, calls) = unsafe {
                dma_fence_init(&mut probe.base, &OPS, ptr::null_mut(), 1, 1);
                let result = dma_fence_add_callback(&mut probe.base, &mut callback, completed);
                let requested = probe.requests.load(Ordering::Acquire);
                // The device produces an IRQ only after the callback consumer
                // requested signaling. The fence/callback logic remains real.
                if pending && requested != 0 {
                    probe.pending.store(false, Ordering::Release);
                    dma_fence_signal(&mut probe.base);
                }
                let signaled = dma_fence_is_signaled(&mut probe.base);
                let calls = probe.callbacks.load(Ordering::Acquire);
                dma_fence_remove_callback(&mut probe.base, &mut callback);
                (result, requested, signaled, calls)
            };
            assert_eq!(
                requested, 1,
                "callback registration must arm driver signaling"
            );
            assert!(signaled);
            assert_eq!(result, if pending { 0 } else { -ENOENT });
            assert_eq!(calls, usize::from(pending));
        }
    }
}
