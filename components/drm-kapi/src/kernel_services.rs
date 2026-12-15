// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Narrow OS-owned services used by the portable LinuxKPI DRM core.
//!
//! The provider tables contain process credentials/queries, LinuxKPI file
//! descriptors, and eventfd operations. Scheduler services live in
//! `task_runtime`; hardware, memory mapping, and other kernel policy stay
//! outside this component.

use alloc::{boxed::Box, sync::Arc};
use core::{
    ffi::{c_char, c_int, c_void},
    ptr,
    sync::atomic::{AtomicPtr, Ordering},
};

use crate::{
    anon_file::File,
    config::{ENODEV, err_ptr},
};

/// Install-once slot for one cross-thread provider table.
///
/// Non-`Sync` tables cannot be published through the safe interface:
/// ```compile_fail
/// use core::cell::Cell;
/// use drm_kapi::kernel_services::ProviderSlot;
/// let _ = ProviderSlot::<Cell<u32>>::new();
/// ```
pub struct ProviderSlot<T: Sync + 'static> {
    table: AtomicPtr<T>,
}

impl<T: Sync + 'static> ProviderSlot<T> {
    pub const fn new() -> Self {
        Self {
            table: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Install the table. Reinstalling the same table is idempotent; a
    /// different table is refused.
    pub fn install(&self, table: &'static T) -> Result<(), &'static str> {
        let candidate = (table as *const T).cast_mut();
        match self.table.compare_exchange(
            ptr::null_mut(),
            candidate,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(()),
            Err(existing) if existing == candidate => Ok(()),
            Err(_) => Err("kernel provider table is already installed"),
        }
    }

    pub fn get(&self) -> Option<&'static T> {
        // SAFETY: Only references with `'static` lifetime and proper alignment are stored via
        // `install`. The pointer is either null or points to an immutable, valid `T` that lives
        // for the entire program lifetime without mutable aliasing.
        unsafe { self.table.load(Ordering::Acquire).as_ref() }
    }

    pub fn require(&self, what: &str) -> &'static T {
        self.get()
            .unwrap_or_else(|| panic!("{} provider is not installed", what))
    }
}

impl<T: Sync + 'static> Default for ProviderSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// Current-task data and credential checks exposed by the hosting kernel.
#[repr(C)]
pub struct TaskOps {
    /// Copy the fixed-size Linux `TASK_COMM_LEN` name of the calling task.
    /// The provider must NUL-pad the 16-byte destination.
    pub copy_current_comm: unsafe extern "C" fn(buf: *mut c_char),
    /// `capable(cap)` for the calling task.
    pub capable: unsafe extern "C" fn(capability: c_int) -> bool,
    /// `perfmon_capable()` for the calling task.
    pub perfmon_capable: unsafe extern "C" fn() -> bool,
}

/// A slot in the originating file table. Dropping it cancels publication.
pub trait ReservedFd {
    /// Number visible to user space after installation.
    fn fd(&self) -> c_int;

    /// Consume the slot and publish the file without further allocation.
    ///
    /// # Safety
    /// Transfer exactly one live anonymous file reference to this slot.
    unsafe fn install(self: Box<Self>, file: *mut File);
}

/// File operations provided by the host descriptor table.
pub struct FileOps {
    /// Linux `anon_inode_getfile()`: a new anonymous file, or an
    /// `err_ptr` on failure. Ownership of the returned file belongs to the
    /// caller until it is transferred to `ReservedFd::install` or released with
    /// `anon_file::fput_file`.
    pub anon_inode_getfile: unsafe extern "C" fn(
        name: *const c_char,
        fops: *const c_void,
        private_data: *mut c_void,
        flags: c_int,
    ) -> *mut File,
    /// Resolve an eventfd once, retaining the object across descriptor reuse.
    pub eventfd: fn(c_int) -> Result<Arc<dyn EventSignal>, c_int>,
    pub reserve: fn(c_int) -> Result<Box<dyn ReservedFd>, c_int>,
    /// Linux `fget()`: a new reference to the anonymous file behind `fd`,
    /// or null when `fd` is not open or is not backed by such a file. The
    /// caller must release the returned reference with `anon_file::fput_file`.
    pub fget: unsafe extern "C" fn(fd: c_int) -> *mut File,
}

/// A retained eventfd target for one-shot syncobj notifications.
pub trait EventSignal: Send + Sync {
    /// Increment the counter once and wake its readers.
    fn signal(&self);
}

pub static TASK: ProviderSlot<TaskOps> = ProviderSlot::new();
pub static FILES: ProviderSlot<FileOps> = ProviderSlot::new();

// ---------------------------------------------------------------------------
// Task identity and credentials
// ---------------------------------------------------------------------------

/// Copy the calling task's Linux `comm` field into a caller-owned buffer.
///
/// # Safety
/// `buf` must point to at least 16 writable bytes.
/// The installed task provider must remain live and obey the `TaskOps`
/// callback contracts.
#[unsafe(export_name = "copy_current_comm")]
pub unsafe extern "C" fn copy_current_comm(buf: *mut c_char) {
    // SAFETY: `buf` satisfies the caller precondition (at least 16 writable bytes).
    // The installed `TaskOps` provider is `'static` and its `copy_current_comm` function pointer is valid.
    unsafe { (TASK.require("task").copy_current_comm)(buf) };
}

/// Linux `capable(cap)`. Denies when no credential provider is installed.
///
/// # Safety
/// Any installed task provider must remain live and obey the `TaskOps`
/// callback contract.
#[unsafe(export_name = "capable")]
pub unsafe extern "C" fn capable(capability: c_int) -> bool {
    TASK.get().is_some_and(|ops| {
        // SAFETY: `ops` is an installed static `TaskOps` table whose `capable` function pointer is valid.
        unsafe { (ops.capable)(capability) }
    })
}

/// Linux `perfmon_capable()`. Denies when no credential provider is installed.
///
/// # Safety
/// Any installed task provider must remain live and obey the `TaskOps`
/// callback contract.
#[unsafe(export_name = "perfmon_capable")]
pub unsafe extern "C" fn perfmon_capable() -> bool {
    TASK.get().is_some_and(|ops| {
        // SAFETY: `ops` is an installed static `TaskOps` table whose `perfmon_capable` function pointer is valid.
        unsafe { (ops.perfmon_capable)() }
    })
}

/// Return the hosting kernel's current task identity, if one is available.
pub fn current_task_id() -> Option<u64> {
    crate::task_runtime::current_task_id()
}

// ---------------------------------------------------------------------------
// LinuxKPI file descriptors
// ---------------------------------------------------------------------------

/// Linux `anon_inode_getfile()`. Without a file table the result is
/// `err_ptr(-ENODEV)`, which callers check with `is_err`.
///
/// # Safety
/// `name` must be a valid NUL-terminated string and `fops` a live file-ops
/// table accepted by the provider. `private_data` must remain valid for the
/// returned file's lifetime.
#[unsafe(export_name = "anon_inode_getfile")]
pub unsafe extern "C" fn anon_inode_getfile(
    name: *const c_char,
    fops: *const c_void,
    private_data: *mut c_void,
    flags: c_int,
) -> *mut File {
    match FILES.get() {
        Some(ops) => {
            // SAFETY: Caller guarantees `name` is a valid NUL-terminated string, `fops` is a valid
            // file-ops table, and `private_data` remains valid for the returned file lifetime.
            unsafe { (ops.anon_inode_getfile)(name, fops, private_data, flags) }
        }
        None => err_ptr(-ENODEV),
    }
}

/// Reserve a descriptor and its host wrapper before any visible changes.
pub fn reserve_fd(flags: c_int) -> Result<Box<dyn ReservedFd>, c_int> {
    (FILES.get().ok_or(-ENODEV)?.reserve)(flags)
}

/// Linux `fget(fd)`. Without a file table no descriptor resolves: null.
///
/// # Safety
/// A returned reference must be dropped with `anon_file::fput_file`.
#[unsafe(export_name = "fget")]
pub unsafe extern "C" fn fget(fd: c_int) -> *mut File {
    match FILES.get() {
        Some(ops) => {
            // SAFETY: `ops` is an installed static file table whose `fget` function pointer is valid.
            unsafe { (ops.fget)(fd) }
        }
        None => ptr::null_mut(),
    }
}

// ---------------------------------------------------------------------------
// Eventfd lookup
// ---------------------------------------------------------------------------

pub fn eventfd(fd: c_int) -> Result<Arc<dyn EventSignal>, c_int> {
    (FILES.get().ok_or(-ENODEV)?.eventfd)(fd)
}

// ---------------------------------------------------------------------------
// Installation
// ---------------------------------------------------------------------------

pub fn install_task_ops(ops: &'static TaskOps) -> Result<(), &'static str> {
    TASK.install(ops)
}

pub fn install_file_ops(ops: &'static FileOps) -> Result<(), &'static str> {
    FILES.install(ops)
}

#[cfg(test)]
mod tests {
    use super::ProviderSlot;

    #[test]
    fn provider_slot_install_is_idempotent_and_rejects_another_table() {
        static FIRST: u32 = 1;
        static SECOND: u32 = 2;

        let slot = ProviderSlot::new();
        assert!(slot.install(&FIRST).is_ok());
        assert!(slot.install(&FIRST).is_ok());
        assert!(slot.install(&SECOND).is_err());
        assert_eq!(slot.get(), Some(&FIRST));
    }
}
