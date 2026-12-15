// SPDX-License-Identifier: MIT
//! Descriptor reservations publish into the current task's file table.

pub(crate) use crate::compat::drm::runtime::worker::current_task_id;
#[cfg(all(test, not(axtest)))]
pub(crate) use crate::compat::drm::test_file_ops::{PendingFd, fget, reserve_fd};
#[cfg(all(test, not(axtest)))]
pub(crate) use crate::compat::drm::test_support::{
    host_capable as capable, host_copy_current_comm as copy_current_comm,
};
#[cfg(any(not(test), axtest))]
pub(crate) use crate::pseudofs::dev::drm_file::{
    PendingFd, capable, copy_current_comm, fget, reserve_fd,
};
