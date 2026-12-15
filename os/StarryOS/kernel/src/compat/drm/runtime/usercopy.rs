// SPDX-License-Identifier: MIT
//! DRM user copies use the calling task's native address space.

use core::ffi::c_void;

#[cfg(any(not(test), axtest))]
fn current_mm() -> Option<crate::mm::MmPin> {
    crate::task::try_current_user_task()
        .ok()
        .flatten()?
        .as_thread()
        .proc_data
        .pin_aspace()
        .ok()
}

/// Copy user data into kernel storage. Return the number of uncopied bytes.
///
/// # Safety
/// For nonzero lengths, `to` must be a writable kernel buffer of `size`
/// bytes. Without a kernel provider, host callers must also supply a valid
/// nonoverlapping source buffer.
pub unsafe fn copy_from_user(to: *mut c_void, from: *const c_void, size: usize) -> usize {
    if size == 0 {
        return 0;
    }
    if to.is_null() || from.is_null() || size > isize::MAX as usize {
        return size;
    }
    #[cfg(any(not(test), axtest))]
    {
        // SAFETY: Only the kernel destination becomes a slice.
        let dst = unsafe { core::slice::from_raw_parts_mut(to.cast::<u8>(), size) };
        return if current_mm()
            .is_some_and(|mm| crate::compat::drm::user_memory::read(&mm, from.addr(), dst))
        {
            0
        } else {
            size
        };
    }
    // SAFETY: Host callers supply non-overlapping buffers.
    #[cfg(all(test, not(axtest)))]
    unsafe {
        host_copy(to, from, size)
    }
}

/// Copy kernel data to a user address. Return the number of uncopied bytes.
///
/// # Safety
/// For nonzero lengths, `from` must contain `size` initialized kernel bytes.
/// Without a kernel provider, host callers must also supply a valid
/// nonoverlapping destination buffer.
pub unsafe fn copy_to_user(to: *mut c_void, from: *const c_void, size: usize) -> usize {
    if size == 0 {
        return 0;
    }
    if to.is_null() || from.is_null() || size > isize::MAX as usize {
        return size;
    }
    #[cfg(any(not(test), axtest))]
    {
        // SAFETY: Only the kernel source becomes a slice.
        let src = unsafe { core::slice::from_raw_parts(from.cast::<u8>(), size) };
        return if current_mm()
            .is_some_and(|mm| crate::compat::drm::user_memory::write(&mm, to.addr(), src))
        {
            0
        } else {
            size
        };
    }
    // SAFETY: Host callers supply non-overlapping buffers.
    #[cfg(all(test, not(axtest)))]
    unsafe {
        host_copy(to, from, size)
    }
}

/// # Safety
/// Both buffers must be live and non-overlapping in host tests.
#[cfg(all(test, not(axtest)))]
unsafe fn host_copy(to: *mut c_void, from: *const c_void, size: usize) -> usize {
    if to.addr() < 4096 || from.addr() < 4096 {
        return size;
    }
    // SAFETY: Only a host process without a kernel provider can reach this.
    unsafe { core::ptr::copy_nonoverlapping(from.cast::<u8>(), to.cast::<u8>(), size) };
    0
}
