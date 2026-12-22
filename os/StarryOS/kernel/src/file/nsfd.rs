use alloc::{borrow::Cow, format, sync::Arc};

use axfs_ng_vfs::MountNamespace;
use axpoll::{IoEvents, Pollable};
use linux_raw_sys::general::{
    CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWPID, CLONE_NEWUSER,
    CLONE_NEWUTS,
};

use super::{FileLike, StatfsIdentity};
use crate::{
    StarryResult,
    namespace::{CgroupNamespace, IpcNamespace, NetNamespace, UserNamespace, UtNamespace},
    sync::RawSpinLock,
};

/// A file descriptor that references a specific kernel namespace.
///
/// Created by opening a file under `/proc/<pid>/ns/<type>`.  The fd is
/// passed to `setns(2)` to join the referenced namespace.
pub enum NsFd {
    Uts(Arc<RawSpinLock<UtNamespace>>),
    Ipc(Arc<RawSpinLock<IpcNamespace>>),
    Mnt(Arc<MountNamespace>),
    Pid(crate::namespace::PidNamespaceRef),
    Net(Arc<RawSpinLock<NetNamespace>>),
    User(Arc<RawSpinLock<UserNamespace>>),
    Cgroup(Arc<RawSpinLock<CgroupNamespace>>),
}

impl NsFd {
    pub(crate) fn inode(&self) -> u64 {
        match self {
            NsFd::Uts(ns) => ns.lock_irqsave().id,
            NsFd::Ipc(ns) => ns.lock_irqsave().ns_id,
            NsFd::Mnt(ns) => ns.id().get(),
            NsFd::Pid(ns) => ns.id().get(),
            NsFd::Net(ns) => ns.lock_irqsave().ns_id,
            NsFd::User(ns) => ns.lock_irqsave().id,
            NsFd::Cgroup(ns) => ns.lock_irqsave().id(),
        }
    }

    /// Return the `CLONE_NEW*` constant for this namespace.
    pub fn ns_type(&self) -> u32 {
        match self {
            NsFd::Uts(_) => CLONE_NEWUTS,
            NsFd::Ipc(_) => CLONE_NEWIPC,
            NsFd::Mnt(_) => CLONE_NEWNS,
            NsFd::Pid(_) => CLONE_NEWPID,
            NsFd::Net(_) => CLONE_NEWNET,
            NsFd::User(_) => CLONE_NEWUSER,
            NsFd::Cgroup(_) => CLONE_NEWCGROUP,
        }
    }
}

impl FileLike for NsFd {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(linux_raw_sys::general::NSFS_MAGIC))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(crate::StarryError::InvalidInput)
    }

    fn validate_read_access(&self) -> StarryResult {
        Err(crate::StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        let kind = match self {
            NsFd::Uts(_) => "uts",
            NsFd::Ipc(_) => "ipc",
            NsFd::Mnt(_) => "mnt",
            NsFd::Pid(_) => "pid",
            NsFd::Net(_) => "net",
            NsFd::User(_) => "user",
            NsFd::Cgroup(_) => "cgroup",
        };
        format!("{kind}:[{}]", self.inode()).into()
    }

    fn stat(&self) -> StarryResult<super::Kstat> {
        Ok(super::Kstat {
            ino: self.inode(),
            mode: 0o100_444, // S_IFREG | 0444
            nlink: 1,
            blksize: 4096,
            ..super::Kstat::default()
        })
    }
}

impl Pollable for NsFd {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
    }
}
