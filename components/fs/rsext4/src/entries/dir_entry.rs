//! Core ext4 directory entry structures.

use crate::config::*;

/// Legacy ext4 directory entry layout.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ext4DirEntry {
    /// Inode number of the referenced file or directory.
    pub inode: u32,
    /// Total record length in bytes, including the fixed header and name.
    pub rec_len: u16,
    /// Length of the name in bytes.
    pub name_len: u8,
    /// Directory entry file-type code (`EXT4_FT_*`).
    pub file_type: u8,
    /// NUL-padded storage for the entry name in this fixed-size view.
    pub name: [u8; DIRNAME_LEN],
}

/// Extended ext4 directory entry layout.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ext4DirEntry2 {
    /// Inode number of the referenced file or directory.
    pub inode: u32,
    /// Total record length in bytes, including the fixed header and name.
    pub rec_len: u16,
    /// Length of the name in bytes.
    pub name_len: u8,
    /// Directory entry file-type code (`EXT4_FT_*`).
    pub file_type: u8,
    /// NUL-padded storage for the entry name in this fixed-size view.
    pub name: [u8; DIRNAME_LEN],
}

impl Ext4DirEntry2 {
    /// Creates a directory entry, truncating the name to the on-disk limit.
    pub fn new(inode_num: u32, rec_len: u16, file_type: u8, name: &[u8]) -> Self {
        let mut name_buf = [0u8; DIRNAME_LEN];
        let len = core::cmp::min(
            name.len(),
            core::cmp::min(Self::MAX_NAME_LEN as usize, DIRNAME_LEN),
        );
        name_buf[..len].copy_from_slice(&name[..len]);
        Ext4DirEntry2 {
            inode: inode_num,
            rec_len,
            name_len: len as u8,
            file_type,
            name: name_buf,
        }
    }

    /// Minimum encoded directory entry length.
    pub const MIN_DIR_ENTRY_LEN: u16 = 12;

    /// Maximum filename length stored by the format.
    pub const MAX_NAME_LEN: u8 = 255;

    /// Returns the aligned entry length for a filename.
    pub fn entry_len(name_len: u8) -> u16 {
        let base_len = 8;
        let total = base_len + name_len as u16;
        total.div_ceil(4) * 4
    }
}

/// Decodes Linux's compact directory record length for the containing block size.
pub(crate) fn decode_directory_record_length(encoded: u16, block_size: usize) -> usize {
    let encoded = usize::from(encoded);
    if encoded == 0 || encoded == usize::from(u16::MAX) {
        block_size
    } else {
        (encoded & 65_532) | ((encoded & 3) << 16)
    }
}

/// Encodes Linux's compact directory record length for the containing block size.
pub(crate) fn encode_directory_record_length(record_len: usize, block_size: usize) -> Option<u16> {
    if record_len > block_size || block_size > (1 << 18) || !record_len.is_multiple_of(4) {
        return None;
    }
    if record_len < 1 << 16 {
        return u16::try_from(record_len).ok();
    }
    if record_len == block_size {
        return Some(if block_size == 1 << 16 { u16::MAX } else { 0 });
    }

    u16::try_from((record_len & 65_532) | ((record_len >> 16) & 3)).ok()
}

impl Ext4DirEntry2 {
    /// File type is unknown or was not supplied.
    pub const EXT4_FT_UNKNOWN: u8 = 0;
    /// Entry refers to a regular file.
    pub const EXT4_FT_REG_FILE: u8 = 1;
    /// Entry refers to a directory.
    pub const EXT4_FT_DIR: u8 = 2;
    /// Entry refers to a character device.
    pub const EXT4_FT_CHRDEV: u8 = 3;
    /// Entry refers to a block device.
    pub const EXT4_FT_BLKDEV: u8 = 4;
    /// Entry refers to a FIFO.
    pub const EXT4_FT_FIFO: u8 = 5;
    /// Entry refers to a Unix-domain socket.
    pub const EXT4_FT_SOCK: u8 = 6;
    /// Entry refers to a symbolic link.
    pub const EXT4_FT_SYMLINK: u8 = 7;
    /// Exclusive upper bound of the defined `EXT4_FT_*` file-type codes.
    pub const EXT4_FT_MAX: u8 = 8;
}

/// Directory entry tail used for checksummed directory blocks.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ext4DirEntryTail {
    /// Reserved field that must be zero.
    pub det_reserved_zero1: u32,
    /// Tail record length, equal to [`Ext4DirEntryTail::TAIL_LEN`].
    pub det_rec_len: u16,
    /// Reserved field that must be zero.
    pub det_reserved_zero2: u8,
    /// Reserved file-type marker, equal to [`Ext4DirEntryTail::RESERVED_FT`].
    pub det_reserved_ft: u8,
    /// Directory-block checksum when metadata checksums are enabled.
    pub det_checksum: u32,
}

impl Default for Ext4DirEntryTail {
    fn default() -> Self {
        Self {
            det_reserved_zero1: 0,
            det_rec_len: Self::TAIL_LEN,
            det_reserved_zero2: 0,
            det_reserved_ft: Self::RESERVED_FT,
            det_checksum: 0,
        }
    }
}

impl Ext4DirEntryTail {
    /// Reserved file-type value identifying a directory-entry tail.
    pub const RESERVED_FT: u8 = 0xDE;
    /// Encoded size of the directory-entry tail in bytes.
    pub const TAIL_LEN: u16 = 12;

    /// Creates an unchecksummed directory-entry tail with reserved fields set.
    pub fn new() -> Self {
        Self::default()
    }
}

/// Leaf node metadata used by the extent status tree.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ext4ExtentStatus {
    /// Logical block number of the first block in the extent.
    pub es_lblk: u64,
    /// Number of logical blocks covered by the extent.
    pub es_len: u64,
    /// Physical block number corresponding to `es_lblk`.
    pub es_pblk: u64,
}
