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

    /// Check MAY_WRITE for a regular inode using an authoritative DAC snapshot.
    pub(crate) fn can_write_regular(&self, uid: u32, gid: u32, mode: NodePermission) -> bool {
        self.check_inode(uid, gid, mode, false, NodePermission::OTHER_WRITE)
            .is_ok()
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
    fn check_open(
        &self,
        node: &Location,
        access: axfs_ng_vfs::OpenAccess,
        truncate: bool,
    ) -> VfsResult<()> {
        crate::landlock::check_open(node, access, truncate)
    }

    fn check_link(&self, source: &Location, destination_dir: &Location) -> VfsResult<()> {
        let source_parent = source.parent();
        crate::landlock::check_reparent(source_parent.as_ref(), destination_dir)
    }

    fn check_rename(
        &self,
        source_dir: &Location,
        _source: &Location,
        target_dir: &Location,
        _target: Option<&Location>,
        _options: axfs_ng_vfs::RenameOptions,
    ) -> VfsResult<()> {
        crate::landlock::check_reparent(Some(source_dir), target_dir)
    }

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

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;

    use super::*;

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn regular_write_respects_filesystem_identity_and_permission_class() {
        let mut cred = Cred::root();
        cred.fsuid = 123;
        cred.fsgid = 456;
        cred.groups = Arc::from([789]);
        cred.cap_effective = 0;

        for (uid, gid, mode, expected) in [
            (123, 789, 0o020, false), // Owner class takes precedence over group.
            (123, 111, 0o200, true),
            (111, 456, 0o020, true),
            (111, 789, 0o020, true),
            (111, 789, 0o002, false), // Group class takes precedence over other.
            (111, 222, 0o002, true),
            (0, 0, 0o600, false), // Real / effective UID is not FSUID.
        ] {
            assert_eq!(
                cred.can_write_regular(uid, gid, NodePermission::from_bits_truncate(mode),),
                expected,
                "uid={uid} gid={gid} mode={mode:o}",
            );
        }
        assert!(Cred::root().can_write_regular(111, 222, NodePermission::empty()));
    }
}
