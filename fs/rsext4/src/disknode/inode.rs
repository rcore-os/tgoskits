use super::*;
use crate::error::{Ext4Error, Ext4Result};

/// On-disk ext4 inode layout.
///
/// This is the packed metadata record stored in the inode table. Every file,
/// directory, and symlink is described by one inode entry.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Ext4Inode {
    // 0x00: core POSIX metadata and 32-bit time fields.
    /// File type and permission bits, including set-ID and sticky bits.
    pub i_mode: u16,
    /// Low 16 bits of the owner UID.
    pub i_uid: u16,
    /// Low 32 bits of the file size in bytes.
    pub i_size_lo: u32,
    /// Access time, lower 32 bits of seconds since the Unix epoch.
    pub i_atime: u32,
    /// Inode status-change time, lower 32 bits of seconds since the epoch.
    pub i_ctime: u32,
    /// Modification time, lower 32 bits of seconds since the Unix epoch.
    pub i_mtime: u32,
    /// Deletion time in seconds since the epoch, or zero when not deleted.
    pub i_dtime: u32,
    /// Low 16 bits of the owner GID.
    pub i_gid: u16,
    /// Number of hard links referencing this inode.
    pub i_links_count: u16,
    /// Low 32 bits of the allocated block count, in 512-byte sectors unless
    /// huge-file accounting is enabled.
    pub i_blocks_lo: u32,
    /// Bitset of `EXT4_*_FL` inode flags.
    pub i_flags: u32,

    // 0x20: Linux-specific versioning state.
    /// Low 32 bits of the Linux inode version used by NFS-style consumers.
    pub l_i_version: u32,

    // 0x24: 60-byte block map area, reused as an extent tree root when enabled.
    /// Fifteen 32-bit words holding block pointers, an extent root, or device
    /// numbers depending on the inode type and flags.
    pub i_block: [u32; 15],

    // 0x64: size/version/xattr continuation fields.
    /// Generation number used to detect reused inode numbers.
    pub i_generation: u32,
    /// Low 32 bits of the extended-attribute block pointer.
    pub i_file_acl_lo: u32,
    /// High 32 bits of the file size or a directory ACL block number.
    pub i_size_high: u32,
    /// Obsolete fragment-address field retained for on-disk compatibility.
    pub i_obso_faddr: u32,

    // 0x74: Linux-specific high halves and checksum storage.
    /// High 16 bits of the allocated block count, using the same accounting
    /// units as `i_blocks_lo`.
    pub l_i_blocks_high: u16,
    /// High 16 bits of the extended-attribute block pointer.
    pub l_i_file_acl_high: u16,
    /// High 16 bits of the owner UID.
    pub l_i_uid_high: u16,
    /// High 16 bits of the owner GID.
    pub l_i_gid_high: u16,
    /// Low 16 bits of the inode checksum.
    pub l_i_checksum_lo: u16,
    /// Reserved Linux field that must remain zero.
    pub l_i_reserved: u16,

    // 0x80: extra inode area present in large inodes.
    /// Number of bytes in the extra inode area beyond the legacy 128 bytes.
    pub i_extra_isize: u16,
    /// High 16 bits of the inode checksum.
    pub i_checksum_hi: u16,
    /// Extra ctime bits: two epoch bits and thirty nanosecond bits.
    pub i_ctime_extra: u32,
    /// Extra mtime bits: two epoch bits and thirty nanosecond bits.
    pub i_mtime_extra: u32,
    /// Extra atime bits: two epoch bits and thirty nanosecond bits.
    pub i_atime_extra: u32,
    /// Creation time, lower 32 bits of seconds since the Unix epoch.
    pub i_crtime: u32,
    /// Extra creation-time bits, using the same epoch/nanosecond layout as ctime.
    pub i_crtime_extra: u32,
    /// High 32 bits of the inode version.
    pub i_version_hi: u32,
    /// Project identifier used for project-quota accounting and inheritance.
    pub i_projid: u32,
}

impl Ext4Inode {
    /// Initializes `i_block` with an empty embedded extent header.
    pub fn write_extend_header(&mut self) {
        let per_extent_header_offset = Ext4ExtentHeader::disk_size();
        let current_offset = 0;
        let mut extent_buffer: [u8; 60] = [0; 60];
        let header = Ext4ExtentHeader::new();
        // Serialize the header into a temporary byte buffer first so the packed
        // layout matches the on-disk representation exactly.
        header.to_disk_bytes(
            &mut extent_buffer[current_offset..current_offset + per_extent_header_offset],
        );
        // Then reinterpret the buffer as the 15 little-endian words stored in
        // `i_block`.
        let mut new_slice: [u32; 15] = [0; 15];
        for idx in 0..15 {
            new_slice[idx] = u32::from_le_bytes([
                extent_buffer[idx * 4],
                extent_buffer[idx * 4 + 1],
                extent_buffer[idx * 4 + 2],
                extent_buffer[idx * 4 + 3],
            ])
        }
        self.i_block.copy_from_slice(&new_slice);
    }

    /// Classic ext2/ext3 inode size in bytes.
    pub const GOOD_OLD_INODE_SIZE: u16 = 128;

    /// Default large-inode size used by modern ext4.
    pub const LARGE_INODE_SIZE: u16 = 256;

    /// Number of epoch-extension bits stored in `*_extra` timestamp fields.
    pub const EXT4_EPOCH_BITS: u32 = 2;
    /// Mask for the epoch-extension bits in `*_extra`.
    pub const EXT4_EPOCH_MASK: u32 = 0x3;
    /// Mask for the nanosecond payload in `*_extra`.
    pub const EXT4_NSEC_MASK: u32 = !Self::EXT4_EPOCH_MASK;

    /// End offset required to access `i_checksum_hi`.
    pub const FIELD_END_I_CHECKSUM_HI: u16 = 132;
    /// End offset required to access `i_ctime_extra`.
    pub const FIELD_END_I_CTIME_EXTRA: u16 = 136;
    /// End offset required to access `i_mtime_extra`.
    pub const FIELD_END_I_MTIME_EXTRA: u16 = 140;
    /// End offset required to access `i_atime_extra`.
    pub const FIELD_END_I_ATIME_EXTRA: u16 = 144;
    /// End offset required to access `i_crtime`.
    pub const FIELD_END_I_CRTIME: u16 = 148;
    /// End offset required to access `i_crtime_extra`.
    pub const FIELD_END_I_CRTIME_EXTRA: u16 = 152;
    /// End offset required to access `i_version_hi`.
    pub const FIELD_END_I_VERSION_HI: u16 = 156;
    /// End offset required to access `i_projid`.
    pub const FIELD_END_I_PROJID: u16 = 160;

    /// Returns the full 64-bit file size.
    pub fn size(&self) -> u64 {
        (self.i_size_high as u64) << 32 | self.i_size_lo as u64
    }

    /// Returns the inode size under the filesystem's `LARGEDIR` policy.
    pub(crate) fn size_in_filesystem(&self, largedir: bool) -> u64 {
        if largedir || self.is_file() {
            self.size()
        } else {
            u64::from(self.i_size_lo)
        }
    }

    /// Stores both halves of the on-disk inode size.
    pub fn set_size(&mut self, size: u64) {
        self.i_size_lo = size as u32;
        self.i_size_high = (size >> 32) as u32;
    }

    /// Maximum link count persisted by ext4 before directory sentinel handling.
    pub const EXT4_LINK_MAX: u16 = 65_000;

    const MAX_RAW_BLOCK_COUNT: u64 = (1_u64 << 48) - 1;

    /// Decodes `i_blocks` into Linux's 512-byte sector units.
    pub fn blocks_count(&self, block_size: u32, huge_file_feature: bool) -> u64 {
        if !huge_file_feature {
            return u64::from(self.i_blocks_lo);
        }

        let raw = (u64::from(self.l_i_blocks_high) << 32) | u64::from(self.i_blocks_lo);
        if self.i_flags & Self::EXT4_HUGE_FILE_FL != 0 {
            raw * u64::from(block_size / 512)
        } else {
            raw
        }
    }

    /// Encodes a Linux `i_blocks` value expressed in 512-byte sectors.
    pub fn set_blocks_count(
        &mut self,
        sectors: u64,
        block_size: u32,
        huge_file_feature: bool,
    ) -> Ext4Result<()> {
        if block_size < 512 || !block_size.is_multiple_of(512) {
            return Err(Ext4Error::invalid_input().with_operation("inode:set_blocks_count"));
        }

        let (raw, huge_file_inode) = if sectors <= u64::from(u32::MAX) {
            (sectors, false)
        } else if !huge_file_feature {
            return Err(Ext4Error::corrupted().with_operation("inode:set_blocks_count"));
        } else if sectors <= Self::MAX_RAW_BLOCK_COUNT {
            (sectors, false)
        } else {
            let sectors_per_block = u64::from(block_size / 512);
            if !sectors.is_multiple_of(sectors_per_block) {
                return Err(Ext4Error::corrupted().with_operation("inode:set_blocks_count"));
            }
            let filesystem_blocks = sectors / sectors_per_block;
            if filesystem_blocks > Self::MAX_RAW_BLOCK_COUNT {
                return Err(Ext4Error::file_too_large().with_operation("inode:set_blocks_count"));
            }
            (filesystem_blocks, true)
        };

        self.i_blocks_lo = raw as u32;
        self.l_i_blocks_high = (raw >> 32) as u16;
        if huge_file_inode {
            self.i_flags |= Self::EXT4_HUGE_FILE_FL;
        } else {
            self.i_flags &= !Self::EXT4_HUGE_FILE_FL;
        }
        Ok(())
    }

    /// Computes the link count after adding one name or subdirectory.
    pub fn incremented_links_count(&self, dir_nlink_feature: bool) -> Ext4Result<u16> {
        // `i_links_count == 1` is the durable DIR_NLINK sentinel. Keep it even
        // if this core downgraded a stale HTree to linear lookup after mutation.
        if dir_nlink_feature && self.is_dir() && self.i_links_count == 1 {
            return Ok(1);
        }
        let indexed_directory = self.is_dir() && self.i_flags & Self::EXT4_INDEX_FL != 0;
        if self.i_links_count >= Self::EXT4_LINK_MAX {
            return if dir_nlink_feature && indexed_directory {
                Ok(1)
            } else {
                Err(Ext4Error::too_many_links())
            };
        }

        let incremented = self
            .i_links_count
            .checked_add(1)
            .ok_or_else(Ext4Error::too_many_links)?;
        if dir_nlink_feature && indexed_directory && incremented == 2 {
            Ok(1)
        } else {
            Ok(incremented)
        }
    }

    /// Computes the link count after removing one name or subdirectory.
    pub fn decremented_links_count(&self) -> Ext4Result<u16> {
        if self.is_dir() && self.i_links_count <= 2 {
            return Ok(self.i_links_count);
        }
        self.i_links_count
            .checked_sub(1)
            .ok_or_else(|| Ext4Error::corrupted().with_operation("inode:decrement_links"))
    }

    /// Applies repeated directory-child removals without changing sentinel values.
    pub fn links_count_after_removing_directories(&self, removed: u32) -> Ext4Result<u16> {
        if !self.is_dir() {
            return Err(Ext4Error::corrupted().with_operation("inode:remove_directory_links"));
        }
        if self.i_links_count <= 2 {
            return Ok(self.i_links_count);
        }
        let remaining = u32::from(self.i_links_count).saturating_sub(removed).max(2);
        u16::try_from(remaining)
            .map_err(|_| Ext4Error::corrupted().with_operation("inode:remove_directory_links"))
    }

    /// Returns the merged 32-bit UID.
    pub fn uid(&self) -> u32 {
        (self.l_i_uid_high as u32) << 16 | self.i_uid as u32
    }

    /// Returns the merged 32-bit GID.
    pub fn gid(&self) -> u32 {
        (self.l_i_gid_high as u32) << 16 | self.i_gid as u32
    }

    /// Stores `uid` in the split low and high 16-bit owner fields.
    pub fn set_uid(&mut self, uid: u32) {
        self.i_uid = (uid & 0xFFFF) as u16;
        self.l_i_uid_high = ((uid >> 16) & 0xFFFF) as u16;
    }

    /// Stores `gid` in the split low and high 16-bit group fields.
    pub fn set_gid(&mut self, gid: u32) {
        self.i_gid = (gid & 0xFFFF) as u16;
        self.l_i_gid_high = ((gid >> 16) & 0xFFFF) as u16;
    }

    /// Returns the merged 48-bit extended-attribute block pointer.
    pub fn file_acl(&self) -> u64 {
        (self.l_i_file_acl_high as u64) << 32 | self.i_file_acl_lo as u64
    }

    /// Stores a checked 48-bit extended-attribute block pointer.
    pub fn set_file_acl(&mut self, block: u64) -> Ext4Result<()> {
        if block >= 1_u64 << 48 {
            return Err(Ext4Error::overflow().with_operation("inode:set_file_acl"));
        }
        self.i_file_acl_lo = block as u32;
        self.l_i_file_acl_high = (block >> 32) as u16;
        Ok(())
    }

    /// Returns true when the inode type is directory.
    pub fn is_dir(&self) -> bool {
        self.i_mode & Self::S_IFMT == Self::S_IFDIR
    }

    /// Returns true when the inode type is regular file.
    pub fn is_file(&self) -> bool {
        self.i_mode & Self::S_IFMT == Self::S_IFREG
    }

    /// Returns true when the inode type is symbolic link.
    pub fn is_symlink(&self) -> bool {
        self.i_mode & Self::S_IFMT == Self::S_IFLNK
    }

    /// Returns true when this inode stores a character-device number.
    pub fn is_character_device(&self) -> bool {
        self.i_mode & Self::S_IFMT == Self::S_IFCHR
    }

    /// Returns true when this inode stores a block-device number.
    pub fn is_block_device(&self) -> bool {
        self.i_mode & Self::S_IFMT == Self::S_IFBLK
    }

    /// Returns true when this inode represents a FIFO.
    pub fn is_fifo(&self) -> bool {
        self.i_mode & Self::S_IFMT == Self::S_IFIFO
    }

    /// Returns true when this inode represents a socket.
    pub fn is_socket(&self) -> bool {
        self.i_mode & Self::S_IFMT == Self::S_IFSOCK
    }

    /// Decodes the device number stored in a character or block inode.
    pub fn device_number(&self) -> Ext4Result<Option<DeviceNumber>> {
        if !self.is_character_device() && !self.is_block_device() {
            return Ok(None);
        }
        let device = if self.i_block[0] != 0 {
            DeviceNumber::decode_legacy(self.i_block[0])
        } else {
            DeviceNumber::decode_modern(self.i_block[1])
        };
        Ok(Some(device))
    }

    /// Encodes a device number into the ext4 `i_block` union.
    pub fn set_device_number(&mut self, device: DeviceNumber) -> Ext4Result<()> {
        if !self.is_character_device() && !self.is_block_device() {
            return Err(Ext4Error::invalid_input().with_operation("inode:set_device_number"));
        }
        self.i_block = [0; 15];
        self.i_flags &= !Self::EXT4_EXTENTS_FL;
        if device.has_legacy_encoding() {
            self.i_block[0] = device.encode_legacy();
        } else {
            self.i_block[1] = device.encode_modern();
        }
        Ok(())
    }

    /// Returns the permission, set-ID, and sticky bits without the file-type
    /// mask.
    pub fn permissions(&self) -> u16 {
        self.i_mode & !Self::S_IFMT
    }

    /// Replaces the non-file-type bits of `i_mode` with those from `mode`.
    pub fn set_mode_preserve_type(&mut self, mode: u16) {
        self.i_mode = (self.i_mode & Self::S_IFMT) | (mode & !Self::S_IFMT);
    }

    /// Replaces the complete `i_mode` field, including its file-type bits.
    pub fn set_mode_full(&mut self, mode: u16) {
        self.i_mode = mode;
    }

    /// Returns whether any owner, group, or other execute bit is set.
    pub fn is_executable(&self) -> bool {
        self.i_mode & (Self::S_IXUSR | Self::S_IXGRP | Self::S_IXOTH) != 0
    }

    /// Clears set-ID bits after regular-file content changes.
    ///
    /// Non-regular inodes (such as setgid directories) are left unchanged. On
    /// regular files, `S_ISUID` is always cleared and `S_ISGID` is cleared only
    /// when the group execute bit (`S_IXGRP`) is set.
    ///
    /// Note: Linux `setattr_should_drop_suidgid` also checks caller credentials
    /// (whether the writer holds `CAP_FSETID` or belongs to the file's group).
    /// Because `rsext4` does not track process credentials, credential-dependent
    /// decisions are handled by the embedding VFS/OS layer.
    pub fn clear_setid_bits_for_content_change(&mut self) {
        if !self.is_file() {
            return;
        }
        self.i_mode &= !Self::S_ISUID;
        if self.i_mode & Self::S_IXGRP != 0 {
            self.i_mode &= !Self::S_ISGID;
        }
    }

    /// Clears both set-user-ID and set-group-ID bits after a UID or GID change.
    pub fn clear_setid_bits_for_chown(&mut self) {
        self.i_mode &= !(Self::S_ISUID | Self::S_ISGID);
    }

    /// Returns true when `i_block` is interpreted as an extent tree root.
    fn is_extent(&self) -> bool {
        self.i_flags & Self::EXT4_EXTENTS_FL != 0
    }
    /// Returns whether `i_block` must be decoded as an extent tree.
    ///
    /// The extent header is validated by the checked codec. A bad magic value
    /// on an extent inode is corruption, not a reason to reinterpret `i_block`
    /// as legacy indirect pointers.
    pub fn uses_extents(&self) -> bool {
        Self::is_extent(self)
    }

    // some metadata change support
    /// Sets the raw modification-time seconds field without changing extra bits.
    pub fn set_mtime(&mut self, mtime: u32) {
        self.i_mtime = mtime;
    }
    /// Sets the raw status-change-time seconds field without changing extra bits.
    pub fn set_ctime(&mut self, ctime: u32) {
        self.i_ctime = ctime;
    }
    /// Sets the raw access-time seconds field without changing extra bits.
    pub fn set_atime(&mut self, atime: u32) {
        self.i_atime = atime;
    }

    /// Returns the maximum extra-inode bytes available for `inode_size`.
    ///
    /// The result saturates at zero for inode sizes at or below 128 bytes.
    pub fn max_extra_isize(inode_size: u16) -> u16 {
        inode_size.saturating_sub(Self::GOOD_OLD_INODE_SIZE)
    }

    /// Returns the minimum `i_extra_isize` needed to access through `field_end`.
    ///
    /// `field_end` is an absolute byte offset within the inode. The subtraction
    /// saturates at zero for fields in the legacy 128-byte area.
    pub fn required_extra_isize(field_end: u16) -> u16 {
        field_end.saturating_sub(Self::GOOD_OLD_INODE_SIZE)
    }

    /// Returns whether a field ending at `field_end` is present in this inode.
    ///
    /// The field must fit both within `inode_size` and within the initialized
    /// extra area represented by `i_extra_isize`.
    pub fn field_fits(&self, inode_size: u16, field_end: u16) -> bool {
        field_end <= inode_size && field_end <= Self::GOOD_OLD_INODE_SIZE + self.i_extra_isize
    }

    pub(crate) fn version(&self, inode_size: u16) -> u64 {
        let high = if self.field_fits(inode_size, Self::FIELD_END_I_VERSION_HI) {
            self.i_version_hi
        } else {
            0
        };
        (u64::from(high) << 32) | u64::from(self.l_i_version)
    }

    pub(crate) fn increment_version(&mut self, inode_size: u16) {
        let version = self.version(inode_size).wrapping_add(1);
        self.l_i_version = version as u32;
        if self.field_fits(inode_size, Self::FIELD_END_I_VERSION_HI) {
            self.i_version_hi = (version >> 32) as u32;
        }
    }

    fn encode_extra_time(ts: Ext4Timestamp) -> u32 {
        let ts = Ext4Timestamp::new(ts.sec, ts.nsec);
        let lower = ts.sec as i32 as i64;
        let extra = (((ts.sec - lower) >> 32) as u32) & Self::EXT4_EPOCH_MASK;
        extra | (ts.nsec << Self::EXT4_EPOCH_BITS)
    }

    fn decode_extra_time(base: u32, extra: u32) -> Ext4Timestamp {
        let mut sec = (base as i32) as i64;
        if (extra & Self::EXT4_EPOCH_MASK) != 0 {
            sec += ((extra & Self::EXT4_EPOCH_MASK) as i64) << 32;
        }
        let nsec = (extra & Self::EXT4_NSEC_MASK) >> Self::EXT4_EPOCH_BITS;
        Ext4Timestamp::new(sec, nsec)
    }

    /// Truncates the complete instant to its physical field range before
    /// encoding epoch bits. Endpoint fractions follow Linux timestamp_truncate.
    fn encode_time(ts: Ext4Timestamp, fits_extra: bool) -> (u32, u32) {
        let minimum = i64::from(i32::MIN);
        let maximum = i64::from(i32::MAX)
            + if fits_extra {
                i64::from(Self::EXT4_EPOCH_MASK) << 32
            } else {
                0
            };
        let nanoseconds = if fits_extra && ts.sec > minimum && ts.sec < maximum {
            ts.nsec
        } else {
            0
        };
        let bounded = Ext4Timestamp::new(ts.sec.clamp(minimum, maximum), nanoseconds);
        let base = (bounded.sec as i32) as u32;
        let extra = if fits_extra {
            Self::encode_extra_time(bounded)
        } else {
            0
        };
        (base, extra)
    }

    fn get_raw_xtime(
        &self,
        inode_size: u16,
        field_end: u16,
        sec_field: u32,
        extra_field: u32,
    ) -> Ext4Timestamp {
        if self.field_fits(inode_size, field_end) {
            Self::decode_extra_time(sec_field, extra_field)
        } else {
            Ext4Timestamp::new((sec_field as i32) as i64, 0)
        }
    }

    /// Writes an access timestamp, using epoch and nanosecond bits when the
    /// inode has room for `i_atime_extra`.
    pub fn set_atime_ts(&mut self, inode_size: u16, ts: Ext4Timestamp) {
        let fits_extra = self.field_fits(inode_size, Self::FIELD_END_I_ATIME_EXTRA);
        let (base, extra) = Self::encode_time(ts, fits_extra);
        self.i_atime = base;
        self.i_atime_extra = extra;
    }

    /// Writes a modification timestamp, using epoch and nanosecond bits when
    /// the inode has room for `i_mtime_extra`.
    pub fn set_mtime_ts(&mut self, inode_size: u16, ts: Ext4Timestamp) {
        let fits_extra = self.field_fits(inode_size, Self::FIELD_END_I_MTIME_EXTRA);
        let (base, extra) = Self::encode_time(ts, fits_extra);
        self.i_mtime = base;
        self.i_mtime_extra = extra;
    }

    /// Writes a status-change timestamp, using epoch and nanosecond bits when
    /// the inode has room for `i_ctime_extra`.
    pub fn set_ctime_ts(&mut self, inode_size: u16, ts: Ext4Timestamp) {
        let fits_extra = self.field_fits(inode_size, Self::FIELD_END_I_CTIME_EXTRA);
        let (base, extra) = Self::encode_time(ts, fits_extra);
        self.i_ctime = base;
        self.i_ctime_extra = extra;
    }

    /// Writes a creation timestamp when the inode has a `crtime` field.
    ///
    /// If `inode_size` or `i_extra_isize` cannot hold `i_crtime`, both creation
    /// time fields are cleared to zero.
    pub fn set_crtime_ts(&mut self, inode_size: u16, ts: Ext4Timestamp) {
        if !self.field_fits(inode_size, Self::FIELD_END_I_CRTIME) {
            self.i_crtime = 0;
            self.i_crtime_extra = 0;
            return;
        }
        let fits_extra = self.field_fits(inode_size, Self::FIELD_END_I_CRTIME_EXTRA);
        let (base, extra) = Self::encode_time(ts, fits_extra);
        self.i_crtime = base;
        self.i_crtime_extra = extra;
    }

    /// Decodes the access timestamp, including extra bits when present.
    pub fn atime_ts(&self, inode_size: u16) -> Ext4Timestamp {
        self.get_raw_xtime(
            inode_size,
            Self::FIELD_END_I_ATIME_EXTRA,
            self.i_atime,
            self.i_atime_extra,
        )
    }

    /// Decodes the modification timestamp, including extra bits when present.
    pub fn mtime_ts(&self, inode_size: u16) -> Ext4Timestamp {
        self.get_raw_xtime(
            inode_size,
            Self::FIELD_END_I_MTIME_EXTRA,
            self.i_mtime,
            self.i_mtime_extra,
        )
    }

    /// Decodes the status-change timestamp, including extra bits when present.
    pub fn ctime_ts(&self, inode_size: u16) -> Ext4Timestamp {
        self.get_raw_xtime(
            inode_size,
            Self::FIELD_END_I_CTIME_EXTRA,
            self.i_ctime,
            self.i_ctime_extra,
        )
    }

    /// Decodes the creation timestamp, or returns `None` when `i_crtime` is not
    /// available in the inode's initialized area.
    pub fn crtime_ts(&self, inode_size: u16) -> Option<Ext4Timestamp> {
        if !self.field_fits(inode_size, Self::FIELD_END_I_CRTIME) {
            return None;
        }

        Some(
            if self.field_fits(inode_size, Self::FIELD_END_I_CRTIME_EXTRA) {
                Self::decode_extra_time(self.i_crtime, self.i_crtime_extra)
            } else {
                Ext4Timestamp::new((self.i_crtime as i32) as i64, 0)
            },
        )
    }

    /// Creates a zeroed inode with the requested initialized extra-area size.
    pub fn empty_for_reuse(default_extra_isize: u16) -> Self {
        Self {
            i_extra_isize: default_extra_isize,
            ..Default::default()
        }
    }
}
