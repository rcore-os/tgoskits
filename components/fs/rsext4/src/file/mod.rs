//! File and inode data operations.

use alloc::{
    string::{String, ToString},
    vec::Vec,
};

use crate::{
    blockdev::*,
    bmalloc::{AbsoluteBN, InodeNumber},
    checksum::update_ext4_dirblock_csum32,
    dir::*,
    disknode::*,
    entries::*,
    error::*,
    ext4::*,
    extents_tree::*,
    loopfile::*,
    metadata::{Ext4DtimeUpdate, Ext4InodeMetadataUpdate},
    superblock::Ext4Superblock,
};

mod blocks;
mod create;
mod delete;
mod extent_map;
mod io;
mod link;
mod namespace;
mod read_plan;
mod rename;
mod write;
mod xattr;
mod xattr_extent;

pub use blocks::build_file_block_mapping_with_inode_num;
pub use create::{
    CreateEffect, CreatedEntry, create_symbol_link, create_symbol_link_with_owner, mkfile,
    mkfile_with_owner,
};
pub(crate) use create::{
    CreateInodePayload, CreateProgress, create_inode_at_with_effect, discard_unpublished_inode,
    error_after_cleanup,
};
pub(crate) use delete::{
    DentryReplacement, find_named_entry_in_parent, preflight_inode_free, remove_named_entry_at,
    replace_named_entry_at, unlink_empty_directory_at_with_effect, unlink_inode_at_with_effect,
};
pub use delete::{
    RemoveEffect, UnlinkOutcome, delete_dir, delete_file, is_dir_empty, reap_unlinked_inode, unlink,
};
pub use extent_map::{
    FileExtent, FileExtentMap, FileExtentState, FileExtentTarget, inspect_inode_extents,
};
pub use io::{
    InodeResize, PreallocationOptions, RangeOperation, ZeroRangeOptions, collapse_range_inode,
    insert_range_inode, operate_inode_range, preallocate_inode, punch_hole_inode, read_file,
    read_inode_data_into, truncate, truncate_inode, zero_range_inode,
};
pub(crate) use io::{
    finish_pending_truncate, recover_linked_truncate_inode, truncate_inode_for_reap,
};
pub use link::link;
pub(crate) use link::link_inode_at_with_effect;
pub use namespace::NamespaceOutcome;
pub use read_plan::{CompletedFileRead, PreparedFileRead};
pub(crate) use read_plan::{FileBlockRead, FileReadMapping, MAX_READ_BYTES};
pub use rename::{RenameEffect, RenameMutationEffect, RenameOptions, RenameOutcome, rename};
pub(crate) use rename::{RenameEntryRequest, rename_inode_at_with_effect};
pub(crate) use write::{CompletedFileWrite, PreparedFileWrite, write_inode_data_with_policy};
pub use write::{write_file, write_inode_data};
pub use xattr::{XattrName, XattrNamespace, XattrSetMode};
pub(crate) use xattr::{get_inode_xattr, list_inode_xattrs, remove_inode_xattr, set_inode_xattr};

pub(crate) use crate::dir::ParentDirEntry;

/// Controls whether a block-data or range operation applies logical write
/// metadata (`mtime`/`ctime` advancement and set-id clearing).
///
/// Staging and storage writes with VFS-owned metadata use `Preserve`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteMetadataPolicy {
    UpdateWriteAccess,
    Preserve,
}

impl WriteMetadataPolicy {
    fn metadata_update(self) -> Ext4InodeMetadataUpdate {
        match self {
            Self::UpdateWriteAccess => Ext4InodeMetadataUpdate::write_access(),
            Self::Preserve => Ext4InodeMetadataUpdate::preserve_write_metadata(),
        }
    }
}

/// Returns the directory-entry type Linux derives from a recognized inode mode.
pub(crate) const fn directory_entry_type_for_mode(mode: u16) -> Option<u8> {
    match mode & Ext4Inode::S_IFMT {
        Ext4Inode::S_IFREG => Some(Ext4DirEntry2::EXT4_FT_REG_FILE),
        Ext4Inode::S_IFDIR => Some(Ext4DirEntry2::EXT4_FT_DIR),
        Ext4Inode::S_IFCHR => Some(Ext4DirEntry2::EXT4_FT_CHRDEV),
        Ext4Inode::S_IFBLK => Some(Ext4DirEntry2::EXT4_FT_BLKDEV),
        Ext4Inode::S_IFIFO => Some(Ext4DirEntry2::EXT4_FT_FIFO),
        Ext4Inode::S_IFSOCK => Some(Ext4DirEntry2::EXT4_FT_SOCK),
        Ext4Inode::S_IFLNK => Some(Ext4DirEntry2::EXT4_FT_SYMLINK),
        _ => None,
    }
}
