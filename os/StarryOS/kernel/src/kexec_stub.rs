//! Unsupported-architecture stubs for the kexec ABI.
//!
//! AArch64 and RISC-V64 own the real implementation. Other targets reject the
//! syscall without compiling or linking any handoff machinery.

use crate::{Errno, StarryError, StarryResult};

pub fn sys_kexec_file_load(
    _current: &crate::task::UserTaskRef,
    _kernel_fd: i32,
    _initrd_fd: i32,
    _cmdline_len: usize,
    _cmdline_ptr: *const u8,
    _flags: u64,
) -> StarryResult<isize> {
    Err(StarryError::from(Errno::ENOSYS))
}

pub fn sys_kexec_load() -> StarryResult<isize> {
    Err(StarryError::from(Errno::ENOSYS))
}

pub fn sys_reboot_kexec(_current: &crate::task::UserTaskRef) -> StarryResult<isize> {
    Err(StarryError::InvalidInput)
}
