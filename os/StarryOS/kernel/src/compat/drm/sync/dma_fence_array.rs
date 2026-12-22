// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors.
//! Fence arrays: a composite fence that signals once every member fence has
//! signaled. Member errors are staged atomically; the first terminal publisher
//! seals the first non-zero member error under the parent fence lock.

use alloc::vec::Vec;
use core::{
    mem::{MaybeUninit, offset_of},
    ptr,
    sync::atomic::{AtomicI32, Ordering},
};

use crate::compat::drm::{
    runtime::{
        memory::atomic_sub_and_test,
        types::{AtomicT, DmaFence, DmaFenceCb, DmaFenceOps},
        workqueue::{WorkItem, queue_work},
    },
    sync::dma_fence::{
        DMA_FENCE_FLAG_ENABLE_SIGNAL_BIT, FenceKind, dma_fence_add_callback,
        dma_fence_default_wait, dma_fence_free, dma_fence_get, dma_fence_get_status,
        dma_fence_init, dma_fence_put, dma_fence_set_deadline, dma_fence_signal,
        dma_fence_synchronize_callbacks, fence_kind,
    },
};

/// Per-member callback node. It lives inline after the array header and starts
/// with the callback record that the member fence links into its waiter list.
#[repr(C)]
struct DmaFenceArrayCallback {
    callback: DmaFenceCb,
    array: *mut DmaFenceArray,
    member: *mut DmaFence,
    cleanup_work: WorkItem,
}

/// Composite fence header. Its member callback nodes are stored inline after
/// the fixed fields, one per member, so one allocation covers the whole array.
#[repr(C)]
pub struct DmaFenceArray {
    /// Common DMA-fence header embedded at the start of the composite fence.
    pub base: DmaFence,
    num_fences: u32,
    num_pending: AtomicT,
    /// Members never write base.error. The parent lock seals this staging once.
    first_error: AtomicI32,
    fences: *mut *mut DmaFence,
    work: WorkItem,
    final_member: *mut DmaFence,
    callbacks: [MaybeUninit<DmaFenceArrayCallback>; 0],
}

/// Default fence operations for composite array fences.
pub static DMA_FENCE_ARRAY_OPS: DmaFenceOps = DmaFenceOps {
    get_driver_name: Some(array_driver_name),
    get_timeline_name: Some(array_timeline_name),
    enable_signaling: Some(array_enable_signaling),
    signaled: Some(array_signaled),
    wait: Some(dma_fence_default_wait),
    release: Some(array_release),
    set_deadline: Some(array_set_deadline),
};

/// # Safety
/// Only invoked through the fence ops table; ignores its argument.
unsafe extern "C" fn array_driver_name(_: *mut DmaFence) -> *const core::ffi::c_char {
    c"dma_fence_array".as_ptr()
}

/// # Safety
/// Only invoked through the fence ops table; ignores its argument.
unsafe extern "C" fn array_timeline_name(_: *mut DmaFence) -> *const core::ffi::c_char {
    c"unbound".as_ptr()
}

/// Returns the first member of a fence array, or `head` itself when it is an
/// ordinary fence. Null when `head` is null.
///
/// # Safety
/// `head` must be null or a live fence.
pub unsafe fn dma_fence_array_first(head: *mut DmaFence) -> *mut DmaFence {
    if head.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `head` is non-null and live per the contract, so its ops pointer
    // can be inspected.
    if unsafe { fence_kind(head) } != FenceKind::Array {
        return head;
    }
    // SAFETY: the ops table identifies `head` as a fence array.
    unsafe { member_at(head.cast::<DmaFenceArray>(), 0) }
}

/// Returns member `index` of a fence array, or null when `head` is not an
/// array or the index is past the last member.
///
/// # Safety
/// `head` must be null or a live fence.
pub unsafe fn dma_fence_array_next(head: *mut DmaFence, index: u32) -> *mut DmaFence {
    // SAFETY: `head` is checked for null before its ops pointer is read.
    if head.is_null() || unsafe { fence_kind(head) } != FenceKind::Array {
        return ptr::null_mut();
    }
    // SAFETY: the ops table identifies `head` as a fence array.
    unsafe { member_at(head.cast::<DmaFenceArray>(), index) }
}

/// Bounds-checked read of one member pointer.
///
/// # Safety
/// `array` must point to a live fence array.
unsafe fn member_at(array: *mut DmaFenceArray, index: u32) -> *mut DmaFence {
    // SAFETY: the bounds check keeps the offset inside the `fences` buffer,
    // which holds `num_fences` entries for a live array.
    unsafe {
        if index >= (*array).num_fences {
            return ptr::null_mut();
        }
        *(*array).fences.add(index as usize)
    }
}

/// Bytes needed for an array header plus one inline callback node per member.
fn allocation_size(num_fences: u32) -> Option<usize> {
    (num_fences as usize)
        .checked_mul(core::mem::size_of::<DmaFenceArrayCallback>())?
        .checked_add(core::mem::size_of::<DmaFenceArray>())
}

/// Creates a fence array that takes ownership of the supplied member references
/// and of the pointer buffer. Returns null on invalid arguments or allocation
/// failure, in which case nothing is consumed.
///
/// # Safety
/// `fences` must point to `num_fences` initialized live fence pointers in a
/// kernel-allocated array. Ownership of that array and each member reference
/// transfers to the new array on success.
pub unsafe extern "C" fn dma_fence_array_create(
    num_fences: u32,
    fences: *mut *mut DmaFence,
    context: u64,
    seqno: u32,
) -> *mut DmaFenceArray {
    if num_fences == 0 || fences.is_null() {
        return ptr::null_mut();
    }
    let Some(bytes) = allocation_size(num_fences) else {
        return ptr::null_mut();
    };
    let array = crate::compat::drm::runtime::memory::kzalloc(
        bytes,
        crate::compat::drm::runtime::config::GFP_KERNEL,
    )
    .cast::<DmaFenceArray>();
    if array.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `array` is a fresh zeroed allocation large enough for the header
    // and `num_fences` inline callback nodes, so every field write is in bounds.
    unsafe {
        (*array).num_fences = num_fences;
        (*array)
            .num_pending
            .counter
            .store(num_fences as i32, core::sync::atomic::Ordering::Relaxed);
        (*array).fences = fences;
        ptr::addr_of_mut!((*array).work).write(WorkItem::new(array_deferred_work));
        for index in 0..num_fences as usize {
            let slot = ptr::addr_of_mut!((*array).callbacks)
                .cast::<DmaFenceArrayCallback>()
                .add(index);
            slot.write(DmaFenceArrayCallback {
                callback: DmaFenceCb {
                    node: crate::compat::drm::runtime::types::ListHead {
                        next: ptr::null_mut(),
                        prev: ptr::null_mut(),
                    },
                    func: None,
                },
                array,
                member: *fences.add(index),
                cleanup_work: WorkItem::new(array_member_cleanup),
            });
        }
        dma_fence_init(
            ptr::addr_of_mut!((*array).base),
            ptr::addr_of!(DMA_FENCE_ARRAY_OPS),
            ptr::null_mut(),
            context,
            u64::from(seqno),
        );
        ptr::addr_of_mut!((*array).first_error).write(AtomicI32::new(0));
    }
    array
}

/// Puts every reference in `fences`.
///
/// # Safety
/// Each entry must be a live fence reference owned by the caller, put once.
unsafe fn put_all(fences: &[*mut DmaFence]) {
    for &fence in fences {
        // SAFETY: each entry is an owned live reference per the contract.
        unsafe { dma_fence_put(fence) };
    }
}

/// Builds a fence array from a vector of owned fence references.
///
/// The array ABI requires a kernel-allocated pointer buffer, so the references
/// are copied into one. On success the new array owns them; on failure they are
/// all put and null is returned.
///
/// # Safety
/// Every entry in `fences` must be a live fence reference owned by the caller.
pub unsafe fn dma_fence_array_create_owned(
    fences: Vec<*mut DmaFence>,
    context: u64,
    seqno: u32,
) -> *mut DmaFenceArray {
    let Ok(num_fences) = u32::try_from(fences.len()) else {
        // SAFETY: the references are owned by this call and not used afterwards.
        unsafe { put_all(&fences) };
        return ptr::null_mut();
    };
    if num_fences == 0 {
        return ptr::null_mut();
    }

    // SAFETY: plain allocation; a null result is handled below before any use.
    let storage = unsafe {
        crate::compat::drm::runtime::memory::kmalloc_array(
            fences.len(),
            core::mem::size_of::<*mut DmaFence>(),
            crate::compat::drm::runtime::config::GFP_KERNEL,
        )
        .cast::<*mut DmaFence>()
    };
    if storage.is_null() {
        // SAFETY: as above, the references are owned by this call.
        unsafe { put_all(&fences) };
        return ptr::null_mut();
    }
    // SAFETY: `storage` has room for `fences.len()` pointers and is a fresh
    // allocation, so it cannot overlap the source slice.
    unsafe { ptr::copy_nonoverlapping(fences.as_ptr(), storage, fences.len()) };

    // SAFETY: `storage` holds `num_fences` owned references and is kernel-allocated,
    // which is exactly what `dma_fence_array_create` requires.
    let array = unsafe { dma_fence_array_create(num_fences, storage, context, seqno) };
    if array.is_null() {
        // SAFETY: creation failed, so the buffer and references are still ours to release.
        unsafe {
            crate::compat::drm::runtime::memory::kfree(storage);
            put_all(&fences);
        }
    }
    array
}

/// Worker callback that finishes a composite fence once its last member has
/// reported in.
///
/// # Safety
/// `work` must be the `work` field of a live array scheduled by
/// `array_member_signaled`.
unsafe fn array_deferred_work(work: *mut WorkItem) {
    // SAFETY: `work` is embedded in a live array, so the offset subtraction
    // recovers the enclosing header.
    unsafe {
        let array = work
            .cast::<u8>()
            .sub(offset_of!(DmaFenceArray, work))
            .cast::<DmaFenceArray>();
        // The callback's array reference pins every member, including the
        // producer's lock, until that producer has fully exited its guard.
        dma_fence_synchronize_callbacks((*array).final_member);
        dma_fence_signal(ptr::addr_of_mut!((*array).base));
        dma_fence_put(ptr::addr_of_mut!((*array).base));
    }
}

/// # Safety
/// A non-final member callback transferred its array reference to this item.
unsafe fn array_member_cleanup(work: *mut WorkItem) {
    // SAFETY: The inline item remains live through its owned array reference.
    unsafe {
        let node = work
            .byte_sub(offset_of!(DmaFenceArrayCallback, cleanup_work))
            .cast::<DmaFenceArrayCallback>();
        let array = (*node).array;
        let member = (*node).member;
        dma_fence_synchronize_callbacks(member);
        dma_fence_put(ptr::addr_of_mut!((*array).base));
        // The put can free this inline node; no access follows it.
    }
}

/// Member callback: records the member's error and counts it off. The last
/// member schedules deferred completion; every other slot defers disposal of
/// its parent reference until it has left the producing member's raw guard.
///
/// # Safety
/// `callback` must be the callback field of a live `DmaFenceArrayCallback`, and
/// `member` must be the fence that fired it.
unsafe extern "C" fn array_member_signaled(member: *mut DmaFence, callback: *mut DmaFenceCb) {
    // SAFETY: `callback` is the first field of an inline callback node, so the
    // cast is valid; the node points back at its live array.
    unsafe {
        let node = callback.cast::<DmaFenceArrayCallback>();
        let array = (*node).array;
        record_member_error(array, (*member).error);
        if atomic_sub_and_test(1, &(*array).num_pending) {
            // Only the final member transfers its reference to the worker.
            (*array).final_member = member;
            assert!(queue_work(&raw mut (*array).work));
        } else {
            // A different worker may already have consumed the final member's
            // reference. This callback can therefore own the last array ref.
            assert!(queue_work(ptr::addr_of_mut!((*node).cleanup_work)));
        }
    }
}

/// Arms a callback on every member. Members that have already signaled are
/// counted off immediately. Returns `false` when all members are done, so the
/// caller signals the array directly.
///
/// # Safety
/// `fence` must be a live fence array pinned by the unique arm claimant.
/// No parent raw guard may enclose member registration or reference disposal.
unsafe extern "C" fn array_enable_signaling(fence: *mut DmaFence) -> bool {
    // SAFETY: `fence` is a live array per the ops-table contract. Each inline
    // callback slot is within the allocation sized in `dma_fence_array_create`.
    unsafe {
        let array = fence.cast::<DmaFenceArray>();
        for index in 0..(*array).num_fences {
            let slot = ptr::addr_of_mut!((*array).callbacks)
                .cast::<DmaFenceArrayCallback>()
                .add(index as usize);
            // Each armed callback keeps the array alive until it fires.
            dma_fence_get(ptr::addr_of_mut!((*array).base));
            let member = *(*array).fences.add(index as usize);
            let result = dma_fence_add_callback(
                member,
                ptr::addr_of_mut!((*slot).callback),
                array_member_signaled,
            );
            if result == 0 {
                // Ownership transferred. The callback/worker may already have
                // run; never access this slot after the successful add.
                continue;
            }
            assert_eq!(result, -crate::compat::drm::runtime::config::ENOENT);
            // No callback was published for this slot. The claimant holds a
            // separate parent reference, so returning this provisional one
            // cannot destroy the parent or its immutable members.
            record_member_error(array, dma_fence_get_status(member));
            atomic_sub_and_test(1, &(*array).num_pending);
            dma_fence_put(ptr::addr_of_mut!((*array).base));
        }
        (*array).num_pending.counter.load(Ordering::Acquire) != 0
    }
}

/// Reports whether the composite fence is complete, either from the armed
/// counter or, before signaling was enabled, by inspecting each member.
///
/// # Safety
/// `fence` must be a live fence array.
unsafe extern "C" fn array_signaled(fence: *mut DmaFence) -> bool {
    // SAFETY: The query retains the array and immutable member references.
    unsafe {
        let array = fence.cast::<DmaFenceArray>();
        if crate::compat::drm::sync::dma_fence::test_flag(fence, DMA_FENCE_FLAG_ENABLE_SIGNAL_BIT) {
            // Every uninstalled slot is still pending. Only callback/immediate
            // registration retirement decrements this counter, once per slot.
            return (*array).num_pending.counter.load(Ordering::Acquire) == 0;
        }

        // Before a claim, inspect the immutable original all-target. Never
        // subtract from a snapshot of a concurrently decreasing counter.
        let mut done = true;
        for index in 0..(*array).num_fences {
            let status = dma_fence_get_status(*(*array).fences.add(index as usize));
            if status == 0 {
                done = false;
            } else {
                record_member_error(array, status);
            }
        }
        // A claim may have raced the inspection. A complete immutable scan is
        // already a monotonic proof; otherwise consult the claimed counter.
        done || (crate::compat::drm::sync::dma_fence::test_flag(
            fence,
            DMA_FENCE_FLAG_ENABLE_SIGNAL_BIT,
        ) && (*array).num_pending.counter.load(Ordering::Acquire) == 0)
    }
}

/// Stage the first observed member error independently of terminal state.
/// Late staging cannot change the error sealed by the parent publisher.
///
/// # Safety
/// `array` must be a live fence array.
unsafe fn record_member_error(array: *mut DmaFenceArray, error: i32) {
    if error >= 0 {
        return;
    }
    // SAFETY: The caller retains the array. This private atomic staging is
    // independent of the final, parent-locked base.error.
    unsafe {
        let _ =
            (*array)
                .first_error
                .compare_exchange(0, error, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// # Safety
/// The caller retains the live array. This does not mutate its terminal state.
pub(super) unsafe fn stage_error(fence: *mut DmaFence, error: i32) {
    unsafe { record_member_error(fence.cast(), error) };
}

/// Seal the first observed member error as part of the unique parent signal.
///
/// # Safety
/// `fence` is a live array, its parent guard is held, and it is not signaled.
pub(super) unsafe fn publish_error_locked(fence: *mut DmaFence) {
    // SAFETY: Only signal_with_lock calls this before the release publication.
    unsafe {
        (*fence).error = (*fence.cast::<DmaFenceArray>())
            .first_error
            .load(Ordering::Acquire);
    }
}

/// Final release: drops the member references, frees the pointer buffer, and
/// releases the header.
///
/// # Safety
/// `fence` must be the array whose refcount has reached zero.
unsafe extern "C" fn array_release(fence: *mut DmaFence) {
    // SAFETY: the refcount reached zero, so the members and buffer are owned
    // solely by this array and are released exactly once here.
    unsafe {
        let array = fence.cast::<DmaFenceArray>();
        for index in 0..(*array).num_fences {
            dma_fence_put(*(*array).fences.add(index as usize));
        }
        crate::compat::drm::runtime::memory::kfree((*array).fences);
        dma_fence_free(fence);
    }
}

/// Forwards a deadline hint to every member.
///
/// # Safety
/// `fence` must be a live fence array.
unsafe extern "C" fn array_set_deadline(fence: *mut DmaFence, deadline: i64) {
    // SAFETY: `fence` is a live array; member pointers are read within bounds.
    unsafe {
        let array = fence.cast::<DmaFenceArray>();
        for index in 0..(*array).num_fences {
            dma_fence_set_deadline(*(*array).fences.add(index as usize), deadline);
        }
    }
}

const _: [(); 56] = [(); core::mem::size_of::<DmaFenceArrayCallback>()];
