use super::*;

impl Ext4Inode {
    /// Secure-deletion flag requesting that file contents be erased on delete.
    pub const EXT4_SECRM_FL: u32 = 0x00000001;
    /// Undelete hint indicating that the file should be retained for recovery.
    pub const EXT4_UNRM_FL: u32 = 0x00000002;
    /// Marks a file whose contents are stored in compressed form.
    pub const EXT4_COMPR_FL: u32 = 0x00000004;
    /// Requires synchronous updates for the file or directory.
    pub const EXT4_SYNC_FL: u32 = 0x00000008;
    /// Prevents modification, truncation, deletion, or renaming of the inode.
    pub const EXT4_IMMUTABLE_FL: u32 = 0x00000010;
    /// Restricts writes to appending at the end of the file.
    pub const EXT4_APPEND_FL: u32 = 0x00000020;
    /// Excludes the file from dump backups.
    pub const EXT4_NODUMP_FL: u32 = 0x00000040;
    /// Suppresses access-time updates for the inode.
    pub const EXT4_NOATIME_FL: u32 = 0x00000080;
    /// Indicates that a compressed file's contents are dirty.
    pub const EXT4_DIRTY_FL: u32 = 0x00000100;
    /// Indicates that one or more compressed clusters are allocated.
    pub const EXT4_COMPRBLK_FL: u32 = 0x00000200;
    /// Disables compression for the inode.
    pub const EXT4_NOCOMPR_FL: u32 = 0x00000400;
    /// Indicates that the inode's data is encrypted.
    pub const EXT4_ENCRYPT_FL: u32 = 0x00000800;
    /// Indicates that a directory uses an htree hash index.
    pub const EXT4_INDEX_FL: u32 = 0x00001000;
    /// Marks an AFS directory inode.
    pub const EXT4_IMAGIC_FL: u32 = 0x00002000;
    /// Enables data journaling for the inode.
    pub const EXT4_JOURNAL_DATA_FL: u32 = 0x00004000;
    /// Prevents merging the final partial block into a tail block.
    pub const EXT4_NOTAIL_FL: u32 = 0x00008000;
    /// Requires synchronous updates to directory entries.
    pub const EXT4_DIRSYNC_FL: u32 = 0x00010000;
    /// Hints that the directory is a top-level directory.
    pub const EXT4_TOPDIR_FL: u32 = 0x00020000;
    /// Indicates that the inode uses huge-file block accounting.
    pub const EXT4_HUGE_FILE_FL: u32 = 0x00040000;
    /// Indicates that `i_block` stores an extent tree instead of block pointers.
    pub const EXT4_EXTENTS_FL: u32 = 0x00080000;
    /// Indicates that the inode stores an extended-attribute value.
    pub const EXT4_EA_INODE_FL: u32 = 0x00200000;
    /// Indicates that blocks are allocated beyond the logical end of file.
    pub const EXT4_EOFBLOCKS_FL: u32 = 0x00400000;
    /// Marks a snapshot file.
    pub const EXT4_SNAPFILE_FL: u32 = 0x01000000;
    /// Marks a snapshot file that has been deleted.
    pub const EXT4_SNAPFILE_DELETED_FL: u32 = 0x04000000;
    /// Marks a snapshot file whose allocated space has been shrunk.
    pub const EXT4_SNAPFILE_SHRUNK_FL: u32 = 0x08000000;
    /// Indicates that file data is stored inline in the inode.
    pub const EXT4_INLINE_DATA_FL: u32 = 0x10000000;
    /// Causes newly created children to inherit the inode's project ID.
    pub const EXT4_PROJINHERIT_FL: u32 = 0x20000000;
    /// Reserved flag bit that must remain clear in normal operation.
    pub const EXT4_RESERVED_FL: u32 = 0x80000000;

    /// Mask of flags that callers may modify through the file-flag interface.
    pub const EXT4_FL_USER_MODIFIABLE: u32 = Self::EXT4_SYNC_FL
        | Self::EXT4_IMMUTABLE_FL
        | Self::EXT4_APPEND_FL
        | Self::EXT4_NODUMP_FL
        | Self::EXT4_NOATIME_FL
        | Self::EXT4_DIRSYNC_FL
        | Self::EXT4_TOPDIR_FL
        | Self::EXT4_PROJINHERIT_FL;

    /// Mask of flags exposed by the file-flag inspection interface.
    pub const EXT4_FL_USER_VISIBLE: u32 = Self::EXT4_FL_USER_MODIFIABLE
        | Self::EXT4_DIRTY_FL
        | Self::EXT4_COMPRBLK_FL
        | Self::EXT4_NOCOMPR_FL
        | Self::EXT4_ENCRYPT_FL
        | Self::EXT4_INDEX_FL
        | Self::EXT4_HUGE_FILE_FL
        | Self::EXT4_EXTENTS_FL
        | Self::EXT4_EA_INODE_FL
        | Self::EXT4_EOFBLOCKS_FL
        | Self::EXT4_INLINE_DATA_FL;

    /// Mask of flags inherited by newly created directory entries.
    pub const EXT4_FL_INHERITED: u32 = Self::EXT4_SYNC_FL
        | Self::EXT4_NODUMP_FL
        | Self::EXT4_NOATIME_FL
        | Self::EXT4_DIRSYNC_FL
        | Self::EXT4_PROJINHERIT_FL;

    /// Removes flags that are not applicable to the supplied inode mode.
    ///
    /// Directories retain all flags, regular files drop directory-only flags,
    /// and other inode types retain only `NODUMP` and `NOATIME`.
    pub fn mask_flags_for_mode(mode: u16, flags: u32) -> u32 {
        if mode & Self::S_IFMT == Self::S_IFDIR {
            flags
        } else if mode & Self::S_IFMT == Self::S_IFREG {
            flags & !(Self::EXT4_DIRSYNC_FL | Self::EXT4_TOPDIR_FL | Self::EXT4_PROJINHERIT_FL)
        } else {
            flags & (Self::EXT4_NODUMP_FL | Self::EXT4_NOATIME_FL)
        }
    }
}
