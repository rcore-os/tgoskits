// SPDX-License-Identifier: MIT
//! Descriptor reservations publish into the current task's file table.

use alloc::boxed::Box;
use core::ffi::c_int;

use crate::compat::drm::session::anon_file::File;
#[cfg(all(test, not(axtest)))]
pub(crate) use crate::compat::drm::test_file_ops::{fget, reserve_fd};
#[cfg(all(test, not(axtest)))]
pub(crate) use crate::compat::drm::test_support::{
    host_capable as capable, host_copy_current_comm as copy_current_comm,
};
pub(crate) use crate::compat::drm::{
    runtime::worker::current_task_id, session::anon_file::new_file as anon_inode_getfile,
};
#[cfg(any(not(test), axtest))]
pub(crate) use crate::pseudofs::dev::drm_file::{capable, copy_current_comm, fget, reserve_fd};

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
