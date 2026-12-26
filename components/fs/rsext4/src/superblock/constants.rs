//! Associated constants for the ext4 superblock.

#[cfg(feature = "verus")]
use vstd::prelude::*;

use super::Ext4Superblock;

impl Ext4Superblock {
    /// Magic value identifying an ext4 superblock (`0xEF53`).
    pub const EXT4_SUPER_MAGIC: u16 = 0xEF53;
    /// Byte offset of the primary superblock from the filesystem start.
    pub const SUPERBLOCK_OFFSET: u64 = 1024;
    /// Serialized size of the primary superblock in bytes.
    #[cfg_attr(feature = "verus", verus_verify)]
    pub const SUPERBLOCK_SIZE: usize = crate::config::SUPERBLOCK_SIZE;
}

impl Ext4Superblock {
    /// Filesystem state flag indicating a cleanly unmounted filesystem.
    pub const EXT4_VALID_FS: u16 = 0x0001;
    /// Filesystem state flag indicating that errors have been detected.
    pub const EXT4_ERROR_FS: u16 = 0x0002;
    /// Filesystem state flag indicating that orphan inodes require recovery.
    pub const EXT4_ORPHAN_FS: u16 = 0x0004;
}

impl Ext4Superblock {
    /// Continue mounting after an error is detected.
    pub const EXT4_ERRORS_CONTINUE: u16 = 1;
    /// Remount the filesystem read-only after an error is detected.
    pub const EXT4_ERRORS_RO: u16 = 2;
    /// Treat a filesystem error as a fatal kernel panic.
    pub const EXT4_ERRORS_PANIC: u16 = 3;
}

impl Ext4Superblock {
    /// `s_creator_os` value for Linux.
    pub const EXT4_OS_LINUX: u32 = 0;
    /// `s_creator_os` value for GNU Hurd.
    pub const EXT4_OS_HURD: u32 = 1;
    /// `s_creator_os` value for Masix.
    pub const EXT4_OS_MASIX: u32 = 2;
    /// `s_creator_os` value for FreeBSD.
    pub const EXT4_OS_FREEBSD: u32 = 3;
    /// `s_creator_os` value for Lites.
    pub const EXT4_OS_LITES: u32 = 4;
}

impl Ext4Superblock {
    /// Legacy revision-0 superblock with fixed inode and feature layout.
    pub const EXT4_GOOD_OLD_REV: u32 = 0;
    /// Dynamic revision-1 superblock with extended fields.
    pub const EXT4_DYNAMIC_REV: u32 = 1;
}
