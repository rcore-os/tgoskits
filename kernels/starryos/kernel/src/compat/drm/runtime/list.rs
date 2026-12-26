// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Intrusive circular lists for DRM objects and fence callbacks.

use crate::compat::drm::runtime::types::ListHead;

/// # Safety
/// `head` must be non-null, properly aligned to `ListHead`, and point to valid
/// writable memory. The caller must have exclusive access to `head`.
pub unsafe fn init_list_head(head: *mut ListHead) {
    // SAFETY: `head` is non-null, aligned, and exclusively accessed; initializes
    // `next` and `prev` to point to `head` itself, forming an empty circular list.
    unsafe {
        (*head).next = head;
        (*head).prev = head;
    }
}

pub fn list_empty(head: &ListHead) -> bool {
    core::ptr::eq(head.next, head as *const ListHead as *mut ListHead)
}

/// # Safety
/// `new`, `prev`, and `next` must be non-null, aligned, and point to live `ListHead`
/// structs. `prev` and `next` must be consecutive nodes in a circular list. The caller
/// must hold exclusive access to all three nodes to prevent data races.
unsafe fn __list_add(new: *mut ListHead, prev: *mut ListHead, next: *mut ListHead) {
    // SAFETY: `prev`, `next`, and `new` are valid, aligned pointers with exclusive access;
    // links `new` between `prev` and `next` by updating adjacent pointers.
    unsafe {
        (*next).prev = new;
        (*new).next = next;
        (*new).prev = prev;
        (*prev).next = new;
    }
}

/// # Safety
/// `head` must point to an initialized circular list head, and `new` must point to
/// an unlinked, aligned `ListHead`. The caller must hold exclusive access to `head`,
/// `new`, and `head.next`.
pub unsafe fn list_add(new: *mut ListHead, head: *mut ListHead) {
    // SAFETY: `head` and `new` are valid and exclusively accessed; `(*head).next` is
    // the current first element, splicing `new` immediately after `head`.
    unsafe {
        __list_add(new, head, (*head).next);
    }
}

/// # Safety
/// `head` must point to an initialized circular list head, and `new` must point
/// to an unlinked, aligned `ListHead`. Exclusive access to `head`, `new`, and
/// `head.prev` is required.
pub unsafe fn list_add_tail(new: *mut ListHead, head: *mut ListHead) {
    // SAFETY: `head` is a valid circular list and `new` is unlinked; `(*head).prev`
    // is the current tail, splicing `new` between tail and `head`.
    unsafe {
        __list_add(new, (*head).prev, head);
    }
}

/// # Safety
/// `prev` and `next` must be non-null, aligned pointers to live `ListHead` nodes
/// in a circular list, with exclusive access to update `prev.next` and `next.prev`.
unsafe fn __list_del(prev: *mut ListHead, next: *mut ListHead) {
    // SAFETY: `prev` and `next` are valid, aligned pointers with exclusive access;
    // connects `prev` and `next` directly to remove the intermediate entry.
    unsafe {
        (*next).prev = prev;
        (*prev).next = next;
    }
}

/// # Safety
/// `entry` must be a non-null, aligned pointer to an initialized `ListHead` currently
/// linked in a circular list, with exclusive access to `entry` and its neighbors.
pub unsafe fn list_del(entry: *mut ListHead) {
    // SAFETY: `entry` is linked and exclusively accessed; unlinks from neighbors via
    // `__list_del` and writes Linux debug poison values to `next` and `prev`.
    unsafe {
        __list_del((*entry).prev, (*entry).next);
        (*entry).next = 0xdead_0000_0000_0100usize as *mut ListHead;
        (*entry).prev = 0xdead_0000_0000_0122usize as *mut ListHead;
    }
}

/// # Safety
/// `entry` must be a non-null, aligned pointer to an initialized `ListHead` currently
/// linked in a circular list, with exclusive access to `entry` and its neighbors.
pub unsafe fn list_del_init(entry: *mut ListHead) {
    // SAFETY: `entry` is linked and exclusively accessed; unlinks from neighbors via
    // `__list_del` and reinitializes `entry` as a self-referencing empty list.
    unsafe {
        __list_del((*entry).prev, (*entry).next);
        init_list_head(entry);
    }
}

/// # Safety
/// `entry` must be currently linked in a circular list, and `head` must be an initialized
/// circular list head. The caller must have exclusive access to `entry`, its current
/// neighbors, `head`, and `head.prev`.
pub unsafe fn list_move_tail(entry: *mut ListHead, head: *mut ListHead) {
    // SAFETY: `entry` and `head` are valid and exclusively accessed; unlinks `entry`
    // from its current list and inserts it at the tail (before `head`).
    unsafe {
        __list_del((*entry).prev, (*entry).next);
        list_add_tail(entry, head);
    }
}

/// Move all entries from `list` to the beginning of `head`, then reinitialize
/// `list`, matching Linux list_splice_init().
/// # Safety
/// `list` and `head` must be non-null, aligned pointers to initialized circular
/// `ListHead`s. The caller must hold exclusive access to both lists and their elements.
/// `list` is emptied and reinitialized.
pub unsafe fn list_splice_init(list: *mut ListHead, head: *mut ListHead) {
    // SAFETY: `list` is non-null and aligned; creates a temporary shared reference to test whether it is empty.
    if unsafe { list_empty(&*list) } {
        return;
    }
    // SAFETY: list is non-empty; read first node pointer to attach after head.
    let first = unsafe { (*list).next };
    // SAFETY: list is non-empty; read last node pointer to attach before head.next.
    let last = unsafe { (*list).prev };
    // SAFETY: head is initialized; read head.next to determine splice insertion point.
    let at = unsafe { (*head).next };
    // SAFETY: splice detached list nodes between head and head.next, then reinitialize list to empty.
    unsafe {
        (*first).prev = head;
        (*head).next = first;
        (*last).next = at;
        (*at).prev = last;
        init_list_head(list);
    }
}
