mod aio;
mod ctl;
mod event;
mod fd_ops;
mod inotify;
mod io;
mod io_uring;
mod lock;
mod memfd;
mod mount;
mod pidfd;
mod pipe;
mod signalfd;
mod stat;
mod timerfd;
mod xattr;

use axfs_ng_vfs::{AccessPolicy, Location, Metadata, NodePermission, VfsError, VfsResult};

use crate::task::Cred;

/// Linux discretionary access policy for a task's filesystem credentials.
pub(crate) struct PosixCredPolicy<'a>(pub(crate) &'a Cred);

impl PosixCredPolicy<'_> {
    fn mode_for(&self, metadata: &Metadata) -> NodePermission {
        let cred = self.0;
        let shift = if cred.fsuid == metadata.uid {
            6
        } else if cred.fsgid == metadata.gid || cred.groups.contains(&metadata.gid) {
            3
        } else {
            0
        };
        NodePermission::from_bits_truncate(metadata.mode.bits() >> shift)
    }
}

impl AccessPolicy for PosixCredPolicy<'_> {
    fn check_access(&self, location: &Location, required: NodePermission) -> VfsResult<()> {
        let cred = self.0;
        let execute = required.contains(NodePermission::OTHER_EXEC);
        if cred.has_cap_dac_override() && (location.is_dir() || !execute) {
            return Ok(());
        }
        let read_search = NodePermission::OTHER_READ | NodePermission::OTHER_EXEC;
        if cred.has_cap_dac_read_search()
            && required.difference(read_search).is_empty()
            && (location.is_dir() || !execute)
        {
            return Ok(());
        }

        let metadata = location.metadata()?;
        let any_exec =
            NodePermission::OWNER_EXEC | NodePermission::GROUP_EXEC | NodePermission::OTHER_EXEC;
        if self.mode_for(&metadata).contains(required)
            || (cred.has_cap_dac_override() && metadata.mode.intersects(any_exec))
        {
            Ok(())
        } else {
            Err(VfsError::PermissionDenied)
        }
    }

    fn check_sticky_delete(&self, directory: &Location, target: &Location) -> VfsResult<()> {
        let directory_metadata = directory.metadata()?;
        if !directory_metadata.mode.contains(NodePermission::STICKY) {
            return Ok(());
        }

        let target_metadata = target.metadata()?;
        if self.0.has_cap_fowner()
            || self.0.fsuid == directory_metadata.uid
            || self.0.fsuid == target_metadata.uid
        {
            Ok(())
        } else {
            Err(VfsError::OperationNotPermitted)
        }
    }

    fn check_hard_link(&self, location: &Location) -> VfsResult<()> {
        let old_metadata = location.metadata()?;
        let read_write = NodePermission::OTHER_READ | NodePermission::OTHER_WRITE;
        let can_link_non_owned =
            self.0.has_cap_dac_override() || self.mode_for(&old_metadata).contains(read_write);
        if !self.0.has_cap_fowner() && self.0.fsuid != old_metadata.uid && !can_link_non_owned {
            Err(VfsError::OperationNotPermitted)
        } else {
            Ok(())
        }
    }
}

#[cfg(feature = "qperf-metrics")]
pub(crate) use lock::render_file_lock_metrics;

pub use self::{
    aio::*,
    ctl::*,
    event::*,
    fd_ops::*,
    inotify::*,
    io::*,
    io_uring::*,
    lock::{
        release_flock_lock_on_close, release_inode_posix_locks, release_pid_flock_locks,
        release_pid_locks, wake_flock_waiters, wake_lock_waiters,
    },
    memfd::*,
    mount::*,
    pidfd::*,
    pipe::*,
    signalfd::*,
    stat::*,
    timerfd::*,
    xattr::*,
};
