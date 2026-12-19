//! Linux payload envelope shared by Starry's native DRM ioctls.

use alloc::vec::Vec;

use linux_drm_uapi::uapi_drm_macros::{IOC_READ, IOC_WRITE};

use crate::Errno;

/// Linux `_IOC_DIRSHIFT` of the generic encoding below.
const IOC_DIR_SHIFT: u32 = 30;
/// Linux `_IOC_SIZESHIFT` and `_IOC_SIZEBITS`.
const IOC_SIZE_SHIFT: u32 = 16;
const IOC_SIZE_MASK: u32 = 0x3fff;
/// Linux direction bits as they appear in one encoded request.
const IOC_IN: u32 = IOC_WRITE << IOC_DIR_SHIFT;
const IOC_OUT: u32 = IOC_READ << IOC_DIR_SHIFT;
/// Linux `drm_ioctl()`'s `stack_kdata` size.
const STACK_PAYLOAD_SIZE: usize = 128;

/// Run one DRM ioctl handler inside Linux's payload copy envelope.
///
/// This mirrors `drm_ioctl()` in `drivers/gpu/drm/drm_ioctl.c` (Linux
/// `8cd9520d35a6c`): the payload is `max(canonical, in, out)` bytes, short
/// requests are zero-extended, and the output prefix is copied back even when
/// the handler fails, with a copy-out fault taking precedence over its result.
///
/// `user_cmd` is the request the caller submitted and `canonical_cmd` the
/// command's own definition. Only direction bits present in both are copied,
/// so userspace cannot widen the copy past what the handler declares.
///
/// `handler` runs only after a successful copy-in and only sees initialized
/// bytes aligned for the registered UAPI types.
pub(super) fn with_ioctl_payload(
    user_cmd: u32,
    canonical_cmd: u32,
    read: impl FnOnce(&mut [u8]) -> bool,
    write: impl FnOnce(&[u8]) -> bool,
    handler: impl FnOnce(&mut [u8]) -> i32,
) -> i32 {
    // Linux zeroes the direction the two commands do not agree on.
    let user_size = encoded_size(user_cmd);
    let in_size = if user_cmd & canonical_cmd & IOC_IN != 0 {
        user_size
    } else {
        0
    };
    let out_size = if user_cmd & canonical_cmd & IOC_OUT != 0 {
        user_size
    } else {
        0
    };
    let size = encoded_size(canonical_cmd).max(in_size).max(out_size);

    // Zeroing the whole payload covers Linux's `memset` of `ksize - in_size`,
    // which runs before the handler and after the copy-in.
    // Registered handlers may borrow a UAPI structure in place. Both the
    // inline and heap buffers need to be aligned for its widest field.
    let mut stack = [0u128; STACK_PAYLOAD_SIZE / size_of::<u128>()];
    let mut heap = Vec::<u128>::new();
    let words = if size <= STACK_PAYLOAD_SIZE {
        &mut stack[..]
    } else {
        let count = size.div_ceil(size_of::<u128>());
        if heap.try_reserve_exact(count).is_err() {
            return -Errno::ENOMEM.into_raw();
        }
        heap.resize(count, 0);
        &mut heap[..]
    };
    let payload = &mut bytemuck::cast_slice_mut::<_, u8>(words)[..size];

    // A faulting copy-in aborts before the handler and before any copy-out.
    if in_size != 0 && !read(&mut payload[..in_size]) {
        return -Errno::EFAULT.into_raw();
    }

    let result = handler(payload);

    // Linux attempts the copy-out even when the handler fails; a copy-out
    // fault overrides that result and does not undo the handler's effects.
    if out_size != 0 && !write(&payload[..out_size]) {
        -Errno::EFAULT.into_raw()
    } else {
        result
    }
}

/// Extract Linux `_IOC_SIZE(cmd)`.
fn encoded_size(cmd: u32) -> usize {
    ((cmd >> IOC_SIZE_SHIFT) & IOC_SIZE_MASK) as usize
}

#[cfg(all(test, not(axtest)))]
mod tests;
