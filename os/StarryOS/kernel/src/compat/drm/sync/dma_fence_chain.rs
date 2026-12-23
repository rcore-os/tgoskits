// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors.
//! Timeline fence chains.
//!
//! A chain link pairs one timeline point (`seqno`) with the fence that will
//! signal that point, and points back at the earlier link. Links whose fence
//! has already signaled are unlinked lazily while a walk advances through the
//! timeline, so a long-lived timeline does not keep every past point alive.

use core::{mem::offset_of, ptr};

use crate::compat::drm::{
    runtime::{
        types::{DmaFence, DmaFenceCb, DmaFenceChain, DmaFenceOps, ListHead},
        workqueue::{WorkItem, queue_work},
    },
    sync::dma_fence::{
        FenceKind, dma_fence_add_callback, dma_fence_context_alloc, dma_fence_default_wait,
        dma_fence_free, dma_fence_get, dma_fence_init, dma_fence_is_signaled, dma_fence_put,
        dma_fence_put_deferred, dma_fence_set_deadline, dma_fence_signal,
        dma_fence_synchronize_callbacks, fence_kind,
    },
};

/// Reports whether `fence` is a chain link, judged by its ops table.
///
/// # Safety
/// `fence` must be null or point to a fence header that stays readable for
/// the duration of the call.
#[inline]
unsafe fn is_chain(fence: *const DmaFence) -> bool {
    // SAFETY: a non-null pointer is checked for its ops table; the caller
    // guarantees a null or readable fence header.
    unsafe { !fence.is_null() && fence_kind(fence) == FenceKind::Chain }
}

/// Takes a counted reference to the link currently stored in `chain.prev`.
/// Returns null when there is no previous link or it has already been freed.
///
/// # Safety
/// `chain` must point to a live chain link.
unsafe fn load_prev_ref(chain: *mut DmaFenceChain) -> *mut DmaFence {
    // SAFETY: A retained chain owns the reference in its slot. Pruning
    // takes the same lock and drops the displaced reference after unlock.
    unsafe {
        let slot = (*chain).prev.lock_irqsave();
        dma_fence_get(*slot)
    }
}

/// Initialize caller-owned chain storage and transfer optional fence refs.
///
/// # Safety
/// `chain` must point to writable, properly aligned storage not already in
/// use. Non-null `prev` and `fence` must be live references whose ownership
/// is transferred to the chain.
pub unsafe extern "C" fn dma_fence_chain_init(
    chain: *mut DmaFenceChain,
    prev: *mut DmaFence,
    fence: *mut DmaFence,
    mut seqno: u64,
) {
    assert!(!chain.is_null());
    // SAFETY: `chain` is non-null and writable per the contract, and every
    // field is written before the chain is shared. `prev` is read only when it
    // is a chain link, which the caller guarantees is live.
    unsafe {
        let prev_is_chain = is_chain(prev);
        let mut prev_seqno = 0;
        let context = if prev_is_chain && seqno > (*prev).seqno {
            // Extending the timeline past its last point keeps the same context.
            prev_seqno = (*prev).seqno;
            (*prev).context
        } else {
            // Out-of-order points start a new context; never sort before the predecessor.
            if prev_is_chain {
                seqno = seqno.max((*prev).seqno);
            }
            dma_fence_context_alloc(1)
        };

        (&raw mut (*chain).work).write(WorkItem::new(chain_deferred_work));
        (&raw mut (*chain).callback_fence)
            .write(core::sync::atomic::AtomicPtr::new(ptr::null_mut()));
        (&raw mut (*chain).prev).write(ax_task::sync::RawSpinLock::new(prev));
        (&raw mut (*chain).callback).write(DmaFenceCb {
            node: ListHead {
                next: ptr::null_mut(),
                prev: ptr::null_mut(),
            },
            func: None,
        });
        (*chain).fence = fence;
        (*chain).prev_seqno = prev_seqno;

        dma_fence_init(
            &raw mut (*chain).base,
            &DMA_FENCE_CHAIN_OPS,
            ptr::null_mut(),
            context,
            seqno,
        );
    }
}

/// Returns the fence that a chain link directly wraps, or `fence` itself when
/// it is not a chain link. The result is null for a link with no fence yet.
///
/// # Safety
/// `fence` must be null or a live initialized fence reference.
pub unsafe fn dma_fence_chain_contained(fence: *mut DmaFence) -> *mut DmaFence {
    // SAFETY: the caller guarantees `fence` is null or a live fence; a chain
    // link is only reinterpreted after its ops table matches.
    unsafe {
        if is_chain(fence) {
            (*fence.cast::<DmaFenceChain>()).fence
        } else {
            fence
        }
    }
}

/// Default fence operations for chain-link fences.
pub static DMA_FENCE_CHAIN_OPS: DmaFenceOps = DmaFenceOps {
    get_driver_name: Some(chain_driver_name),
    get_timeline_name: Some(chain_timeline_name),
    enable_signaling: Some(chain_enable_signaling),
    signaled: Some(chain_signaled),
    wait: Some(dma_fence_default_wait),
    release: Some(chain_release),
    set_deadline: Some(chain_set_deadline),
};

/// # Safety
/// Only invoked through the fence ops table; ignores its argument.
unsafe extern "C" fn chain_driver_name(_: *mut DmaFence) -> *const core::ffi::c_char {
    c"dma_fence_chain".as_ptr()
}

/// # Safety
/// Only invoked through the fence ops table; ignores its argument.
unsafe extern "C" fn chain_timeline_name(_: *mut DmaFence) -> *const core::ffi::c_char {
    c"unbound".as_ptr()
}

/// Arms signaling on every pending member of the timeline. Each armed child
/// holds a callback that schedules deferred work on the chain. Returns `false`
/// when no member can still deliver a signal, so the caller signals directly.
///
/// # Safety
/// `fence` must be a live chain link pinned by the initial claimant or the
/// current work invocation. Neither may hold a parent raw guard here.
unsafe extern "C" fn chain_enable_signaling(fence: *mut DmaFence) -> bool {
    // SAFETY: Each arm registers at most one callback. A successful
    // registration transfers one chain reference to that callback.
    unsafe {
        let chain = fence.cast::<DmaFenceChain>();
        let base = ptr::addr_of_mut!((*chain).base);
        let node = ptr::addr_of_mut!((*chain).callback);

        // Keep the chain alive for as long as any child callback is armed.
        dma_fence_get(base);

        let mut cursor = dma_fence_get(fence);
        while !cursor.is_null() {
            let member = dma_fence_chain_contained(cursor);
            if !member.is_null() {
                dma_fence_get(member);
                let result = dma_fence_add_callback(member, node, chain_member_signaled);
                if result == 0 {
                    // The callback now owns `member`'s reference and the
                    // worker keeps `base` alive. It may already have rearmed
                    // the shared node before add returned: never touch it here.
                    // Our cursor independently pins the parent until return.
                    // A concurrent walk may have detached this older link;
                    // preserve its existing deferred final-release path even
                    // when an outer caller has another raw guard.
                    dma_fence_put_deferred(cursor);
                    return true;
                }
                assert_eq!(result, -crate::compat::drm::runtime::config::ENOENT);
                dma_fence_put_deferred(member);
            }
            cursor = walk_releasing(cursor, dma_fence_put_deferred);
        }

        dma_fence_put_deferred(base);
        false
    }
}

/// Callback run when a child fence signals. Defers the follow-up work to
/// task context and releases the reference the callback was given.
///
/// # Safety
/// `callback` must be the callback field of a live chain link, and `fence` must
/// carry the reference handed to this callback.
unsafe extern "C" fn chain_member_signaled(fence: *mut DmaFence, callback: *mut DmaFenceCb) {
    // SAFETY: The pending registration keeps the enclosing chain alive.
    // Its reference transfers to the worker before dropping the child.
    unsafe {
        let chain = callback
            .byte_sub(offset_of!(DmaFenceChain, callback))
            .cast::<DmaFenceChain>();
        let previous = (*chain)
            .callback_fence
            .swap(fence, core::sync::atomic::Ordering::Release);
        assert!(
            previous.is_null(),
            "one child owns each queued chain callback"
        );
        assert!(queue_work(&raw mut (*chain).work));
    }
}

/// Worker callback: re-arm signaling for the remaining members, or signal the
/// chain if nothing is left to wait on.
///
/// # Safety
/// `work` must be the `work` field of a live chain link scheduled by
/// `chain_member_signaled`.
unsafe fn chain_deferred_work(work: *mut WorkItem) {
    // SAFETY: `work` is the `work` field of a live chain, per the contract.
    unsafe {
        let chain = work
            .cast::<u8>()
            .sub(offset_of!(DmaFenceChain, work))
            .cast::<DmaFenceChain>();
        let base = ptr::addr_of_mut!((*chain).base);
        let member = (*chain)
            .callback_fence
            .swap(ptr::null_mut(), core::sync::atomic::Ordering::Acquire);
        assert!(!member.is_null(), "queued chain work owns its child");
        // This reference pins the child/lock even if dispatch beat the producer.
        dma_fence_synchronize_callbacks(member);
        if !chain_enable_signaling(base) {
            dma_fence_signal(base);
        }
        dma_fence_put(base);
        dma_fence_put(member);
    }
}

/// Reports whether every point from this link back to the first pending one
/// has signaled.
///
/// # Safety
/// `fence` must be null or a live fence reference.
unsafe extern "C" fn chain_signaled(fence: *mut DmaFence) -> bool {
    // SAFETY: each cursor is a counted reference obtained from `dma_fence_get`
    // or `dma_fence_chain_walk`, released on every exit path.
    unsafe {
        let mut cursor = dma_fence_get(fence);
        while !cursor.is_null() {
            let member = dma_fence_chain_contained(cursor);
            if member.is_null() || !dma_fence_is_signaled(member) {
                dma_fence_put_deferred(cursor);
                return false;
            }
            cursor = walk_releasing(cursor, dma_fence_put_deferred);
        }
        true
    }
}

/// Final release of a chain link. Unlinks uniquely owned predecessor links
/// iteratively, so deep timelines do not recurse through their release path.
///
/// # Safety
/// `fence` must be the chain link whose refcount has reached zero.
unsafe extern "C" fn chain_release(fence: *mut DmaFence) {
    // SAFETY: the refcount reached zero, so nothing else reaches this link
    // except through predecessor slots we are about to take apart.
    unsafe {
        let chain = fence.cast::<DmaFenceChain>();
        let mut prev = core::mem::take((*chain).prev.get_mut());
        while is_chain(prev)
            && (*prev)
                .refcount
                .refcount
                .refs
                .counter
                .load(core::sync::atomic::Ordering::Acquire)
                == 1
        {
            let link = prev.cast::<DmaFenceChain>();
            // No other reference reaches this predecessor. Transfer its
            // slot to the loop before releasing the now detached link.
            let beyond = core::mem::take((*link).prev.get_mut());
            dma_fence_put(prev);
            prev = beyond;
        }
        dma_fence_put(prev);
        dma_fence_put((*chain).fence);
        dma_fence_free(fence);
    }
}

/// Propagates a deadline hint to every pending member of the timeline.
///
/// # Safety
/// `fence` must be null or a live fence reference.
unsafe extern "C" fn chain_set_deadline(fence: *mut DmaFence, deadline: i64) {
    // SAFETY: cursors follow the same counted-reference discipline as
    // `chain_signaled`.
    unsafe {
        let mut cursor = dma_fence_get(fence);
        while !cursor.is_null() {
            let member = dma_fence_chain_contained(cursor);
            if !member.is_null() {
                dma_fence_set_deadline(member, deadline);
            }
            cursor = walk_releasing(cursor, dma_fence_put_deferred);
        }
    }
}

/// Consumes the caller's reference to `fence` and steps to the earliest link
/// that has not signaled yet, unlinking signaled links on the way. The returned
/// pointer, when non-null, carries a reference for the caller.
///
/// # Safety
/// `fence` must be null or a live owned fence reference that the caller may
/// relinquish to this function. Requires task context because the last put
/// may run a destructor inline.
pub unsafe extern "C" fn dma_fence_chain_walk(fence: *mut DmaFence) -> *mut DmaFence {
    // SAFETY: The public task-context walker transfers its owned reference.
    unsafe { walk_releasing(fence, dma_fence_put) }
}

unsafe fn walk_releasing(
    fence: *mut DmaFence,
    put: unsafe extern "C" fn(*mut DmaFence),
) -> *mut DmaFence {
    // SAFETY: the caller hands over one owned reference, which is released
    // exactly once below; chain links are only touched after the ops check.
    unsafe {
        if !is_chain(fence) {
            put(fence);
            return ptr::null_mut();
        }
        let chain = fence.cast::<DmaFenceChain>();
        let pending = prune_signaled_prefix(chain, put);
        put(fence);
        pending
    }
}

/// Repeatedly inspects the `prev` slot of `chain`. Signaled links are swapped
/// out for their own predecessor; the first pending link is returned with a
/// reference for the caller. Returns null once nothing pending remains.
///
/// # Safety
/// `chain` must be a live chain link.
unsafe fn prune_signaled_prefix(
    chain: *mut DmaFenceChain,
    put: unsafe extern "C" fn(*mut DmaFence),
) -> *mut DmaFence {
    // SAFETY: `chain` is live, and every reference held in a local is either
    // returned to the caller or released before the loop continues.
    unsafe {
        loop {
            let candidate = load_prev_ref(chain);
            if candidate.is_null() {
                return ptr::null_mut();
            }

            let replacement = if is_chain(candidate) {
                let link = candidate.cast::<DmaFenceChain>();
                let member = (*link).fence;
                if member.is_null() || !dma_fence_is_signaled(member) {
                    return candidate;
                }
                // The link is done; splice in its own predecessor.
                load_prev_ref(link)
            } else if !dma_fence_is_signaled(candidate) {
                return candidate;
            } else {
                ptr::null_mut()
            };

            // Never call a driver or drop a reference under the slot lock.
            let swapped = {
                let mut slot = (*chain).prev.lock_irqsave();
                if *slot == candidate {
                    *slot = replacement;
                    true
                } else {
                    false
                }
            };
            if swapped {
                // The slot's old reference is gone; the replacement now owns the slot's ref.
                put(candidate);
            } else {
                put(replacement);
            }
            put(candidate);
        }
    }
}

/// Allocates uninitialized storage sized for one chain link.
pub fn dma_fence_chain_alloc() -> *mut DmaFenceChain {
    crate::compat::drm::runtime::memory::kmalloc(
        core::mem::size_of::<DmaFenceChain>(),
        crate::compat::drm::runtime::config::GFP_KERNEL,
    )
    .cast()
}

/// Finds the earliest fence on `fence`'s timeline that covers `seqno`, updating
/// `*fence` in place. A null result means the point has already signaled.
///
/// # Safety
/// `fence` must point to writable storage containing a null pointer or a live
/// owned fence reference; the referenced chain must remain valid during the
/// search.
pub unsafe extern "C" fn dma_fence_chain_find_seqno(fence: *mut *mut DmaFence, seqno: u64) -> i32 {
    if seqno == 0 {
        return 0;
    }
    // SAFETY: `fence` is checked for null before its pointee is read.
    if fence.is_null() || unsafe { (*fence).is_null() } {
        return -crate::compat::drm::runtime::config::EINVAL;
    }
    // SAFETY: the pointer and its owned reference satisfy the caller contract.
    unsafe { dma_fence_chain_find_seqno_walk(fence, seqno) }
}

/// Performs the timeline search for `dma_fence_chain_find_seqno` once the
/// arguments have been validated.
///
/// # Safety
/// `fence` must point to writable storage containing a live owned fence
/// reference, and that reference may be consumed or replaced by the walk.
pub unsafe fn dma_fence_chain_find_seqno_walk(fence: *mut *mut DmaFence, seqno: u64) -> i32 {
    // SAFETY: `*fence` is a live owned reference per the contract; it is
    // released below after the cursor has taken its own reference.
    unsafe {
        let start = *fence;
        if !is_chain(start) || (*start).seqno < seqno {
            return -crate::compat::drm::runtime::config::EINVAL;
        }
        let timeline = (*start).context;
        let mut cursor = dma_fence_get(start);
        while is_chain(cursor) {
            let link = cursor.cast::<DmaFenceChain>();
            // Stop at the first link whose predecessor no longer covers `seqno`
            // or that belongs to another timeline.
            if (*cursor).context != timeline || (*link).prev_seqno < seqno {
                break;
            }
            cursor = walk_releasing(cursor, dma_fence_put_deferred);
        }
        *fence = cursor;
        dma_fence_put(start);
    }
    0
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn chain_init_links_and_seqno_ordering() {
        let mut first_storage = core::mem::MaybeUninit::<DmaFenceChain>::zeroed();
        let first = first_storage.as_mut_ptr();
        unsafe {
            dma_fence_chain_init(first, ptr::null_mut(), ptr::null_mut(), 10);
            assert!((*first).prev.get_mut().is_null());
            assert_eq!((*first).prev_seqno, 0);
            assert_eq!((*first).base.seqno, 10);
            assert_ne!((*first).base.context, 0);
        }

        // A later point on the same timeline inherits the context and records
        // its predecessor's seqno.
        let mut second_storage = core::mem::MaybeUninit::<DmaFenceChain>::zeroed();
        let second = second_storage.as_mut_ptr();
        unsafe {
            let first_base = ptr::addr_of_mut!((*first).base);
            dma_fence_chain_init(second, first_base, ptr::null_mut(), 15);
            assert_eq!(*(*second).prev.get_mut(), first_base);
            assert_eq!((*second).prev_seqno, 10);
            assert_eq!((*second).base.seqno, 15);
            assert_eq!((*second).base.context, (*first).base.context);
        }

        // An earlier point starts a fresh context and is raised to the
        // predecessor's seqno.
        let mut third_storage = core::mem::MaybeUninit::<DmaFenceChain>::zeroed();
        let third = third_storage.as_mut_ptr();
        unsafe {
            let second_base = ptr::addr_of_mut!((*second).base);
            dma_fence_chain_init(third, second_base, ptr::null_mut(), 5);
            assert_eq!(*(*third).prev.get_mut(), second_base);
            assert_eq!((*third).prev_seqno, 0);
            assert_eq!((*third).base.seqno, 15);
            assert_ne!((*third).base.context, (*second).base.context);
        }
    }
}
