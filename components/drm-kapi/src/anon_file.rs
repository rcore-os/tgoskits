// SPDX-License-Identifier: MIT
//! Anonymous payloads held by the host's descriptor table for DMA-BUF,
//! sync files and sync objects. Each descriptor or temporary lookup owns one
//! reference. Only the final owner dispatches the release callback.

use alloc::alloc::{alloc, dealloc};
use core::{
    alloc::Layout,
    ffi::{c_char, c_int, c_long, c_void},
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::config::{EINVAL, ENOMEM, err_ptr, is_err};

pub struct File {
    pub f_op: *const FileOperations,
    pub _private_data: *mut c_void,
    pub f_flags: u32,
    refs: AtomicUsize,
}

/// A pollable payload owns one stable queue until its final release.
/// The host attaches its waiter before publishing the descriptor.
pub struct PollOps {
    pub queue: unsafe fn(*mut File) -> *mut crate::types::WaitQueueHead,
    pub readiness: unsafe fn(*mut File) -> u32,
}

pub struct FileOperations {
    pub poll: Option<PollOps>,
    pub unlocked_ioctl: Option<unsafe extern "C" fn(*mut File, u32, usize) -> c_long>,
    pub release: Option<unsafe extern "C" fn(*mut File) -> c_int>,
}

impl FileOperations {
    pub const fn empty() -> Self {
        Self {
            poll: None,
            unlocked_ioctl: None,
            release: None,
        }
    }
}

/// Allocate a single reference or return an error pointer without taking the payload.
///
/// # Safety
/// `ops` must point to an immutable operations table that outlives all references.
/// The caller must keep `data` valid for its callbacks, including final release.
pub unsafe fn new_file(
    name: *const c_char,
    ops: *const c_void,
    data: *mut c_void,
    flags: c_int,
) -> *mut File {
    if name.is_null() || ops.is_null() {
        return err_ptr(-EINVAL);
    }
    // SAFETY: File has nonzero size and a fixed layout shared with fput_file.
    let raw = unsafe { alloc(Layout::new::<File>()) }.cast::<File>();
    if raw.is_null() {
        return err_ptr(-ENOMEM);
    }
    // SAFETY: The allocation is exclusive and unpublished.
    unsafe {
        raw.write(File {
            f_op: ops.cast(),
            _private_data: data,
            f_flags: flags as u32,
            refs: AtomicUsize::new(1),
        })
    };
    raw
}

/// Acquire a reference for a descriptor or temporary lookup.
///
/// # Safety
/// A non-null, non-error pointer must be retained by the caller throughout this call.
pub unsafe fn get_file_file(file: *mut File) -> *mut File {
    if !file.is_null() && !is_err(file) {
        // SAFETY: The caller holds a reference preventing final release.
        let refs = unsafe { &(*file).refs };
        refs.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("anonymous file reference overflow");
    }
    file
}

/// Release a descriptor or temporary lookup reference.
///
/// # Safety
/// A non-null, non-error pointer must transfer one live reference. The release
/// callback owns only the payload and cannot free or resurrect the file.
pub unsafe fn fput_file(file: *mut File) {
    if file.is_null() || is_err(file) {
        return;
    }
    // SAFETY: The transferred reference keeps this allocation live.
    if unsafe { (*file).refs.fetch_sub(1, Ordering::AcqRel) } != 1 {
        return;
    }
    // SAFETY: The last owner invokes the immutable operations table exactly
    // once. File has no drop glue and was allocated with this layout.
    unsafe {
        if let Some(release) = (*(*file).f_op).release {
            release(file);
        }
        dealloc(file.cast(), Layout::new::<File>());
    }
}

/// # Safety
/// The opaque pointer must satisfy [`fput_file`]'s contract.
pub unsafe fn fput(file: *mut c_void) {
    // SAFETY: The caller transfers the same reference through the opaque API.
    unsafe { fput_file(file.cast()) };
}
