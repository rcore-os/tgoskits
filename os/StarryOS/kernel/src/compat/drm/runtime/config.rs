// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Linux 7.2.3 configuration values and errno/GFP/PAGE constants used by DRM.
// These values are architecture-neutral in the supported 64-bit kernel ABIs.

/// Scheduler tick frequency used to convert jiffies to wall intervals.
pub const CONFIG_HZ: u32 = 100;
/// Number of scheduler ticks per second (`CONFIG_HZ`).
pub const HZ: u32 = CONFIG_HZ;
/// Reclaimable kernel allocation flags for sleepable contexts.
pub const GFP_KERNEL: u32 = 0x0cc0;
/// Allocation flags for atomic contexts that must not sleep.
pub const GFP_ATOMIC: u32 = 0x0820;

/// GFP modifier that suppresses allocation-failure warnings.
pub const __GFP_NOWARN: u32 = 1 << 13;
/// GFP modifier that prevents retrying reclaim after an allocation attempt.
pub const __GFP_NORETRY: u32 = 1 << 16;
// Linux 7.2.3 errno, page, and scheduler constants used by the generic shims.
/// Page size in bytes for the supported memory-management ABI.
pub const PAGE_SIZE: usize = 4096;

/// Maximum finite schedule timeout sentinel in jiffies.
///
/// Passing this value to an interruptible sleep waits indefinitely until an
/// unrelated wakeup occurs.
pub const MAX_SCHEDULE_TIMEOUT: u64 = i64::MAX as u64 >> 1;
/// Resource temporarily unavailable; the operation may be retried.
pub const EAGAIN: i32 = 11;

/// Capability number for system-administration operations.
pub const CAP_SYS_ADMIN: i32 = 21;
/// Operation not permitted.
pub const EPERM: i32 = 1;

/// Permission denied.
pub const EACCES: i32 = 13;
/// File or object already exists.
pub const EEXIST: i32 = 17;

/// Internal signal instructing the syscall layer to restart an interrupted call.
pub const ERESTARTSYS: i32 = 512;
/// System call interrupted by a signal.
pub const EINTR: i32 = 4;
/// Insufficient memory to complete the request.
pub const ENOMEM: i32 = 12;

/// Bad address supplied to a system call.
pub const EFAULT: i32 = 14;
/// Device or resource is busy.
pub const EBUSY: i32 = 16;
/// No such device.
pub const ENODEV: i32 = 19;
/// Invalid argument.
pub const EINVAL: i32 = 22;
/// Inappropriate ioctl for the device.
pub const ENOTTY: i32 = 25;

/// Resource deadlock would occur.
pub const EDEADLK: i32 = 35;

/// Value too large for the data type.
pub const EOVERFLOW: i32 = 75;
/// Timer expired before an operation completed.
pub const ETIME: i32 = 62;
/// Operation timed out.
pub const ETIMEDOUT: i32 = 110;
/// Operation is not supported.
pub const EOPNOTSUPP: i32 = 95;

/// Input/output error.
pub const EIO: i32 = 5;
/// No such file or directory entry.
pub const ENOENT: i32 = 2;
/// No such device or address.
pub const ENXIO: i32 = 6;
/// Result out of range.
pub const ERANGE: i32 = 34;
/// No space left on device.
pub const ENOSPC: i32 = 28;

/// Returns whether `pointer` encodes a negative Linux error value.
///
/// The caller must pass a pointer that is either valid or produced by
/// [`err_ptr`]; ordinary user or kernel pointers are not classified.
pub fn is_err<T>(pointer: *const T) -> bool {
    pointer as usize >= usize::MAX - 4094
}
/// Extracts the signed error code from an error-encoded pointer.
///
/// The result is meaningful only when [`is_err`] returns true for `pointer`.
pub fn ptr_err<T>(pointer: *const T) -> i32 {
    pointer as isize as i32
}

/// Creates a pointer-encoded representation of a negative Linux error code.
///
/// `error` should be in the Linux errno range `-4095..=-1`; it is sign-extended
/// to the pointer width so it can be recognized by [`is_err`] and decoded by
/// [`ptr_err`].
pub fn err_ptr<T>(error: i32) -> *mut T {
    error as isize as usize as *mut T
}
