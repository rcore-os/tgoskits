//! Names and permissions shared by lookup and inode keys.

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ThreadDirectoryKind {
    Process,
    Thread,
}

/// The entries of a TGID- or TID-view directory. The enum doubles as the
/// structured identity component of [`super::inode::ProcInodeKind::ThreadChild`], so it
/// carries a total order.
#[derive(
    Clone,
    Copy,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    strum::EnumIter,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[strum(serialize_all = "snake_case")]
pub(super) enum ThreadEntry {
    Stat,
    Statm,
    Status,
    OomScoreAdj,
    Maps,
    Mem,
    Auxv,
    Mounts,
    Mountinfo,
    Cmdline,
    Comm,
    Exe,
    Environ,
    Root,
    Cwd,
    Fd,
    Fdinfo,
    UidMap,
    GidMap,
    Setgroups,
    Cgroup,
    Ns,
    Syscall,
    Net,
}

impl ThreadEntry {
    pub(super) fn mode(self) -> u16 {
        match self {
            Self::Environ | Self::Auxv | Self::Syscall => 0o400,
            Self::Mem => 0o600,
            Self::Comm | Self::OomScoreAdj | Self::UidMap | Self::GidMap | Self::Setgroups => 0o644,
            Self::Fd | Self::Fdinfo => 0o500,
            Self::Ns => 0o511,
            Self::Net => 0o555,
            Self::Exe | Self::Root | Self::Cwd => 0o777,
            Self::Stat
            | Self::Statm
            | Self::Status
            | Self::Maps
            | Self::Mounts
            | Self::Mountinfo
            | Self::Cmdline
            | Self::Cgroup => 0o444,
        }
    }
}

/// Namespace kinds under `ns/`. The enum doubles as the structured identity
/// component of [`super::inode::ProcInodeKind::NsEntry`], so it carries a total order.
#[derive(
    Clone,
    Copy,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    strum::EnumIter,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[strum(serialize_all = "snake_case")]
pub(super) enum NamespaceEntry {
    Uts,
    Ipc,
    Mnt,
    Pid,
    Net,
    User,
    Cgroup,
}

/// Network reports available under each task directory.
#[derive(
    Clone,
    Copy,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    strum::EnumIter,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[strum(serialize_all = "snake_case")]
pub(super) enum NetEntry {
    Arp,
    Dev,
    Snmp,
}
