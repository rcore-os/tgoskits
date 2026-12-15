// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors.
//! Per-device cleanup in reverse registration order. The file and display
//! callbacks share this stack, so worker shutdown precedes freeing its data.

use core::{ffi::c_void, mem::size_of, ptr};

use crate::compat::drm::{
    runtime::{
        config::{ENOMEM, GFP_KERNEL},
        list::{list_add, list_del, list_empty},
        locks::{spin_lock_irqsave_raw, spin_unlock_irqrestore_raw},
        memory::{kfree, kzalloc},
        types::ListHead,
    },
    session::device_types::DrmDevice,
};

type Release = unsafe extern "C" fn(*mut DrmDevice, *mut c_void);

#[repr(C)]
struct Record {
    // First field so the list node and its owning allocation share an address.
    link: ListHead,
    action: Option<Release>,
    data: *mut c_void,
}

/// # Safety
/// The device must have a live managed list. The caller transfers a fresh,
/// initialized record and retains the device until insertion completes.
unsafe fn push(dev: *mut DrmDevice, record: *mut Record) {
    let mut flags = 0;
    // SAFETY: Only the list splice requires serialization. All allocation and
    // initialization has finished before publication.
    unsafe {
        let lock = &raw mut (*dev).managed.lock;
        spin_lock_irqsave_raw(lock, &mut flags);
        list_add(&raw mut (*record).link, &raw mut (*dev).managed.resources);
        spin_unlock_irqrestore_raw(lock, flags);
    }
}

/// Allocate zero-filled storage, released after all later actions.
///
/// # Safety
/// The device must be live and initialized. The caller may use the returned
/// storage up to device teardown and must not free it independently.
pub(crate) unsafe fn drmm_kzalloc(dev: *mut DrmDevice, size: usize) -> *mut c_void {
    let Some(bytes) = size_of::<Record>().checked_add(size) else {
        return ptr::null_mut();
    };
    let record = kzalloc(bytes, GFP_KERNEL).cast::<Record>();
    if record.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: The header is zeroed (no action), aligned for the pointer fields
    // and followed by size bytes with the same alignment as Record.
    unsafe {
        push(dev, record);
        record.add(1).cast()
    }
}

/// Register an action, or unwind it immediately if registration fails.
///
/// # Safety
/// The initialized device must remain live through registration. The action
/// must accept data both now and during final release, and data must remain
/// valid until that single invocation.
pub(crate) unsafe fn drmm_add_action_or_reset(
    dev: *mut DrmDevice,
    action: Release,
    data: *mut c_void,
) -> i32 {
    let record = kzalloc(size_of::<Record>(), GFP_KERNEL).cast::<Record>();
    if record.is_null() {
        // SAFETY: No record was published. The caller supplied a live payload.
        unsafe { action(dev, data) };
        return -ENOMEM;
    }
    // SAFETY: The new record is exclusively owned until the list splice.
    unsafe {
        (*record).action = Some(action);
        (*record).data = data;
        push(dev, record);
    }
    0
}

/// Drain a device's cleanup stack while its driver state is still alive.
///
/// # Safety
/// The caller has exclusive teardown access to the initialized device. No
/// concurrent registration or access to released resources may remain.
pub unsafe fn drm_managed_release(dev: *mut DrmDevice) {
    // SAFETY: Each node is the first field of a live Record. Unlink before
    // calling out and fetch the next head only after the callback returns.
    unsafe {
        let head = &raw mut (*dev).managed.resources;
        while !list_empty(&*head) {
            let node = (*head).next;
            let record = node.cast::<Record>();
            list_del(node);
            if let Some(action) = (*record).action {
                action(dev, (*record).data);
            }
            kfree(record);
        }
    }
}
