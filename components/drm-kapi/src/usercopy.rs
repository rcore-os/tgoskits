// SPDX-License-Identifier: MIT
//! DRM user copies use the calling task's native address space.

use core::ffi::c_void;

use crate::kernel_services::ProviderSlot;

pub struct UserCopy {
    pub read: fn(usize, &mut [u8]) -> bool,
    pub write: fn(usize, &[u8]) -> bool,
}

static PROVIDER: ProviderSlot<UserCopy> = ProviderSlot::new();

/// Install before publishing the first DRM node.
pub fn install(provider: &'static UserCopy) -> Result<(), &'static str> {
    PROVIDER.install(provider)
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
    if let Some(provider) = PROVIDER.get() {
        // SAFETY: Only the kernel destination becomes a slice.
        let dst = unsafe { core::slice::from_raw_parts_mut(to.cast::<u8>(), size) };
        return if (provider.read)(from.addr(), dst) {
            0
        } else {
            size
        };
    }
    // SAFETY: Host callers supply non-overlapping buffers.
    unsafe { host_copy(to, from, size) }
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
    if let Some(provider) = PROVIDER.get() {
        // SAFETY: Only the kernel source becomes a slice.
        let src = unsafe { core::slice::from_raw_parts(from.cast::<u8>(), size) };
        return if (provider.write)(to.addr(), src) {
            0
        } else {
            size
        };
    }
    // SAFETY: Host callers supply non-overlapping buffers.
    unsafe { host_copy(to, from, size) }
}

/// # Safety
/// Both buffers must be live and non-overlapping in host tests.
unsafe fn host_copy(to: *mut c_void, from: *const c_void, size: usize) -> usize {
    if cfg!(target_os = "none") || to.addr() < 4096 || from.addr() < 4096 {
        return size;
    }
    // SAFETY: Only a host process without a kernel provider can reach this.
    unsafe { core::ptr::copy_nonoverlapping(from.cast::<u8>(), to.cast::<u8>(), size) };
    0
}
