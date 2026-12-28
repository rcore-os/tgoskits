//! Target-width UAPI structs used by the syscall layer.
//!
//! The 32-bit ABI uses the time64/`*64` layouts at the legacy syscall numbers,
//! so handlers select the widest representation the architecture exposes.

#[cfg(target_pointer_width = "64")]
pub(crate) type AbiTimespec = linux_raw_sys::general::timespec;
#[cfg(target_pointer_width = "32")]
pub(crate) type AbiTimespec = linux_raw_sys::general::__kernel_timespec;

