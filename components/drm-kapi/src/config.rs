// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Linux 7.2.3 configuration values and errno/GFP/PAGE constants used by DRM.
// These values are architecture-neutral in the supported 64-bit kernel ABIs.

/// Indicates that Linux power-management hooks are enabled.
pub const CONFIG_PM: bool = true;
/// Indicates that lock dependency checking is disabled.
pub const CONFIG_LOCKDEP: bool = false;
/// Indicates that mutex debugging checks are disabled.
pub const CONFIG_DEBUG_MUTEXES: bool = false;
/// Indicates that the real-time preemption configuration is disabled.
pub const CONFIG_PREEMPT_RT: bool = false;
/// Number of bits in a Linux `unsigned long` on the supported 64-bit ABI.
pub const BITS_PER_LONG: u32 = 64;
/// Scheduler tick frequency used to convert jiffies to wall intervals.
pub const CONFIG_HZ: u32 = 100;
/// Number of scheduler ticks per second (`CONFIG_HZ`).
pub const HZ: u32 = CONFIG_HZ;
/// Reclaimable kernel allocation flags for sleepable contexts.
pub const GFP_KERNEL: u32 = 0x0cc0;
/// Allocation flags for atomic contexts that must not sleep.
pub const GFP_ATOMIC: u32 = 0x0820;
/// Allocation flags that avoid direct reclaim and sleeping.
pub const GFP_NOWAIT: u32 = 0x2800;
/// GFP modifier that suppresses allocation-failure warnings.
pub const __GFP_NOWARN: u32 = 1 << 13;
/// GFP modifier that prevents retrying reclaim after an allocation attempt.
pub const __GFP_NORETRY: u32 = 1 << 16;
// Linux 7.2.3 errno, page, and scheduler constants used by the generic shims.
/// Page size in bytes for the supported memory-management ABI.
pub const PAGE_SIZE: usize = 4096;
/// Base-2 logarithm of [`PAGE_SIZE`].
pub const PAGE_SHIFT: u32 = 12;
/// File offset in units of pages, matching Linux `pgoff_t`.
pub type PgoffT = u64;
/// Maximum finite schedule timeout sentinel in jiffies.
///
/// Passing this value to an interruptible sleep waits indefinitely until an
/// unrelated wakeup occurs.
pub const MAX_SCHEDULE_TIMEOUT: u64 = i64::MAX as u64 >> 1;
/// Resource temporarily unavailable; the operation may be retried.
pub const EAGAIN: i32 = 11;
/// Synonym for [`EAGAIN`].
pub const EWOULDBLOCK: i32 = EAGAIN;
/// Capability number for system-administration operations.
pub const CAP_SYS_ADMIN: i32 = 21;
/// Operation not permitted.
pub const EPERM: i32 = 1;
/// Bad file descriptor.
pub const EBADF: i32 = 9;
/// Permission denied.
pub const EACCES: i32 = 13;
/// File or object already exists.
pub const EEXIST: i32 = 17;
/// Invalid slot.
pub const EBADSLT: i32 = 57;
/// Internal signal instructing the syscall layer to restart an interrupted call.
pub const ERESTARTSYS: i32 = 512;
/// System call interrupted by a signal.
pub const EINTR: i32 = 4;
/// Insufficient memory to complete the request.
pub const ENOMEM: i32 = 12;
/// Executable file format error.
pub const ENOEXEC: i32 = 8;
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
/// Argument list too long.
pub const E2BIG: i32 = 7;
/// Broken pipe.
pub const EPIPE: i32 = 32;
/// Resource deadlock would occur.
pub const EDEADLK: i32 = 35;
/// Operation is already in progress.
pub const EALREADY: i32 = 114;
/// Protocol error.
pub const EPROTO: i32 = 71;
/// Value too large for the data type.
pub const EOVERFLOW: i32 = 75;
/// Timer expired before an operation completed.
pub const ETIME: i32 = 62;
/// Operation timed out.
pub const ETIMEDOUT: i32 = 110;
/// Operation is not supported.
pub const EOPNOTSUPP: i32 = 95;
/// Bad message.
pub const EBADMSG: i32 = 74;
/// Message too long.
pub const EMSGSIZE: i32 = 90;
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
/// Returns `enabled` unchanged, matching `IS_ENABLED()` in boolean contexts.
pub const fn is_enabled(enabled: bool) -> bool {
    enabled
}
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
/// `ptr_err_or_zero()` from include/linux/err.h.
#[inline]
pub fn ptr_err_or_zero<T>(pointer: *const T) -> i32 {
    if is_err(pointer) { ptr_err(pointer) } else { 0 }
}
/// Creates a pointer-encoded representation of a negative Linux error code.
///
/// `error` should be in the Linux errno range `-4095..=-1`; it is sign-extended
/// to the pointer width so it can be recognized by [`is_err`] and decoded by
/// [`ptr_err`].
pub fn err_ptr<T>(error: i32) -> *mut T {
    error as isize as usize as *mut T
}
