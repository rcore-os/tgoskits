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

use axfs_ng_vfs::{
    AccessPolicy, AllowAllPolicy, Location, Metadata, NodePermission, NodeType, VfsError, VfsResult,
};

use crate::task::Cred;

/// Evaluates `f` with the current user task's credentials as an [`AccessPolicy`],
/// falling back to [`AllowAllPolicy`] outside user task context.
pub(crate) fn with_current_cred_policy<R>(f: impl FnOnce(&dyn AccessPolicy) -> R) -> R {
    if let Ok(Some(task)) = crate::task::try_current_user_task() {
        let cred = task.as_thread().cred();
        f(cred.as_ref())
    } else {
        f(&AllowAllPolicy)
    }
}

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

    /// Mirrors Linux `fs/attr.c` (`setattr_should_drop_suidgid` +
    /// `setattr_should_drop_sgid`, pinned at `bfe8eb3b85c571f7e94e1039f59b462505b8e0fc`):
    /// on regular files without `CAP_FSETID`, clears `S_ISUID`, clears `S_ISGID`
    /// whenever `S_IXGRP` is set, and also clears `S_ISGID` without `S_IXGRP`
    /// when the caller is not in the file's group.
    fn mode_after_content_modification(&self, metadata: &Metadata) -> Option<NodePermission> {
        if metadata.node_type != NodeType::RegularFile || self.has_cap_fsetid() {
            return None;
        }
        let mut cleared = NodePermission::empty();
        if metadata.mode.contains(NodePermission::SET_UID) {
            cleared |= NodePermission::SET_UID;
        }
        if metadata.mode.contains(NodePermission::SET_GID)
            && (metadata.mode.contains(NodePermission::GROUP_EXEC) || !self.in_group(metadata.gid))
        {
            cleared |= NodePermission::SET_GID;
        }
        if cleared.is_empty() {
            None
        } else {
            Some(metadata.mode - cleared)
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

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn content_modification_clears_setid_bits_matching_linux_attr() {
        use axfs_ng_vfs::{DeviceId, FileTime};

        let make_meta = |node_type: NodeType, gid: u32, mode: u16| Metadata {
            device: 0,
            inode: 1,
            nlink: 1,
            mode: NodePermission::from_bits_truncate(mode),
            node_type,
            uid: 0,
            gid,
            size: 0,
            block_size: 4096,
            blocks: 0,
            rdev: DeviceId::default(),
            atime: FileTime::ZERO,
            mtime: FileTime::ZERO,
            ctime: FileTime::ZERO,
        };

        let mut unpriv = Cred::root();
        unpriv.fsuid = 1000;
        unpriv.fsgid = 1000;
        unpriv.groups = Arc::from([2000]);
        unpriv.cap_effective = 0;

        // S_ISUID + S_ISGID|S_IXGRP on regular file -> both cleared.
        assert_eq!(
            unpriv
                .mode_after_content_modification(&make_meta(NodeType::RegularFile, 1000, 0o6755))
                .map(|m| m.bits()),
            Some(0o0755)
        );
        // S_ISGID without S_IXGRP when caller IS in file's group -> kept.
        assert_eq!(
            unpriv
                .mode_after_content_modification(&make_meta(NodeType::RegularFile, 2000, 0o2644))
                .map(|m| m.bits()),
            None
        );
        // S_ISGID without S_IXGRP when caller is NOT in file's group -> cleared.
        assert_eq!(
            unpriv
                .mode_after_content_modification(&make_meta(NodeType::RegularFile, 3000, 0o2644))
                .map(|m| m.bits()),
            Some(0o0644)
        );
        // S_ISUID + S_ISGID without S_IXGRP when caller IS in group -> only S_ISUID cleared.
        assert_eq!(
            unpriv
                .mode_after_content_modification(&make_meta(NodeType::RegularFile, 1000, 0o6644))
                .map(|m| m.bits()),
            Some(0o2644)
        );
        // CAP_FSETID preserves both S_ISUID and S_ISGID (with or without S_IXGRP).
        assert_eq!(
            Cred::root()
                .mode_after_content_modification(&make_meta(NodeType::RegularFile, 3000, 0o6755))
                .map(|m| m.bits()),
            None
        );
        // Non-regular files (directories) preserve set-id bits.
        assert_eq!(
            unpriv
                .mode_after_content_modification(&make_meta(NodeType::Directory, 3000, 0o6755))
                .map(|m| m.bits()),
            None
        );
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
