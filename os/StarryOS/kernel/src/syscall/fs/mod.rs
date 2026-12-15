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

use axfs_ng_vfs::{AccessPolicy, Location, NodePermission, VfsError, VfsResult};

use crate::task::Cred;

impl Cred {
    /// Authorizes a directory immediately before looking up its next component.
    pub(crate) fn check_search(&self, dir: &Location) -> VfsResult<()> {
        self.check_access(dir, NodePermission::OTHER_EXEC)
    }

    fn mode_for(&self, uid: u32, gid: u32, mode: NodePermission) -> NodePermission {
        let shift = if self.fsuid == uid {
            6
        } else if self.fsgid == gid || self.groups.contains(&gid) {
            3
        } else {
            0
        };
        NodePermission::from_bits_truncate(mode.bits() >> shift)
    }

    pub(crate) fn check_inode(
        &self,
        uid: u32,
        gid: u32,
        mode: NodePermission,
        is_dir: bool,
        required: NodePermission,
    ) -> VfsResult<()> {
        if self.bypasses_mode(is_dir, required) {
            return Ok(());
        }
        self.check_mode(uid, gid, mode, required)
    }

    fn bypasses_mode(&self, is_dir: bool, required: NodePermission) -> bool {
        let execute = required.contains(NodePermission::OTHER_EXEC);
        if self.has_cap_dac_override() && (is_dir || !execute) {
            return true;
        }
        let read_search = NodePermission::OTHER_READ | NodePermission::OTHER_EXEC;
        self.has_cap_dac_read_search()
            && required.difference(read_search).is_empty()
            && (is_dir || !execute)
    }

    fn check_mode(
        &self,
        uid: u32,
        gid: u32,
        mode: NodePermission,
        required: NodePermission,
    ) -> VfsResult<()> {
        let any_exec =
            NodePermission::OWNER_EXEC | NodePermission::GROUP_EXEC | NodePermission::OTHER_EXEC;
        if self.mode_for(uid, gid, mode).contains(required)
            || (self.has_cap_dac_override() && mode.intersects(any_exec))
        {
            Ok(())
        } else {
            Err(VfsError::PermissionDenied)
        }
    }
}

impl AccessPolicy for Cred {
    fn check_access(&self, location: &Location, required: NodePermission) -> VfsResult<()> {
        if self.bypasses_mode(location.is_dir(), required) {
            return Ok(());
        }
        let metadata = location.metadata()?;
        self.check_mode(metadata.uid, metadata.gid, metadata.mode, required)
    }

    fn check_sticky_delete(&self, directory: &Location, target: &Location) -> VfsResult<()> {
        let directory_metadata = directory.metadata()?;
        if !directory_metadata.mode.contains(NodePermission::STICKY) {
            return Ok(());
        }

        let target_metadata = target.metadata()?;
        if self.has_cap_fowner()
            || self.fsuid == directory_metadata.uid
            || self.fsuid == target_metadata.uid
        {
            Ok(())
        } else {
            Err(VfsError::OperationNotPermitted)
        }
    }

    fn check_hard_link(&self, location: &Location) -> VfsResult<()> {
        let old_metadata = location.metadata()?;
        let read_write = NodePermission::OTHER_READ | NodePermission::OTHER_WRITE;
        let can_link_non_owned = self.has_cap_dac_override()
            || self
                .mode_for(old_metadata.uid, old_metadata.gid, old_metadata.mode)
                .contains(read_write);
        if !self.has_cap_fowner() && self.fsuid != old_metadata.uid && !can_link_non_owned {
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
