bitflags::bitflags! {
    /// Restrictions attached to a single mount.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct MountFlags: u8 {
        /// Reject write operations through this mount.
        const READ_ONLY = 1 << 0;
        /// Ignore set-user-ID and set-group-ID permission bits.
        const NO_SUID = 1 << 1;
        /// Do not interpret device special files on this mount.
        const NO_DEV = 1 << 2;
        /// Do not allow execution of files from this mount.
        const NO_EXEC = 1 << 3;
    }

    /// Constraints inherited by a mount crossing an ownership boundary.
    /// Attribute locks survive copies; the attachment lock belongs to an edge.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct MountLocks: u8 {
        const READ_ONLY = MountFlags::READ_ONLY.bits();
        const NO_SUID = MountFlags::NO_SUID.bits();
        const NO_DEV = MountFlags::NO_DEV.bits();
        const NO_EXEC = MountFlags::NO_EXEC.bits();
        const ATTACHMENT = 1 << 4;
        const ATIME = 1 << 5;
    }
}

/// Access time policy for a mount.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AtimePolicy {
    #[default]
    /// Update access time only when it is older than modification or status change time.
    Relative,
    /// Never update access time.
    Never,
    /// Update access time on every access.
    Strict,
}

/// Independent mount restrictions and one access time policy.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MountOptions {
    /// Mount-wide access and device restrictions.
    pub flags: MountFlags,
    /// Policy controlling access-time updates.
    pub atime: AtimePolicy,
}

impl MountOptions {
    const ATIME_NEVER: u8 = 1 << 6;
    const ATIME_STRICT: u8 = 1 << 7;

    pub(super) fn for_filesystem(fs: &crate::Filesystem) -> Self {
        let mut options = Self::default();
        options.flags.set(MountFlags::READ_ONLY, fs.is_readonly());
        options
    }

    pub(super) fn encode(self) -> u8 {
        let atime = match self.atime {
            AtimePolicy::Relative => 0,
            AtimePolicy::Never => Self::ATIME_NEVER,
            AtimePolicy::Strict => Self::ATIME_STRICT,
        };
        MountFlags::from_bits_truncate(self.flags.bits()).bits() | atime
    }

    pub(super) fn decode(encoded: u8) -> Self {
        let atime = match encoded & (Self::ATIME_NEVER | Self::ATIME_STRICT) {
            0 => AtimePolicy::Relative,
            Self::ATIME_NEVER => AtimePolicy::Never,
            Self::ATIME_STRICT => AtimePolicy::Strict,
            _ => unreachable!("mount options encode exactly one atime policy"),
        };
        Self {
            atime,
            flags: MountFlags::from_bits_truncate(encoded),
        }
    }
}
