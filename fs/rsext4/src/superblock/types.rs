//! Core ext4 superblock types.

#[cfg(feature = "verus")]
use vstd::prelude::*;

/// UUID wrapper used by ext4 metadata.
pub struct UUID(pub [u32; 4]);

/// On-disk ext4 superblock structure.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct Ext4Superblock {
    /// Total number of inodes in the filesystem.
    pub s_inodes_count: u32,
    /// Low 32 bits of the total filesystem block count.
    pub s_blocks_count_lo: u32,
    /// Low 32 bits of the block count reserved for privileged users.
    pub s_r_blocks_count_lo: u32,
    /// Low 32 bits of the total free-block count.
    pub s_free_blocks_count_lo: u32,
    /// Total number of free inodes.
    pub s_free_inodes_count: u32,
    /// First data block number, accounting for the boot/superblock area.
    pub s_first_data_block: u32,
    /// Block-size exponent such that the block size is `1024 << value`.
    pub s_log_block_size: u32,
    /// Cluster-size exponent such that the cluster size is `1024 << value`.
    pub s_log_cluster_size: u32,
    /// Number of filesystem blocks in each block group.
    pub s_blocks_per_group: u32,
    /// Number of allocation clusters in each block group.
    pub s_clusters_per_group: u32,
    /// Number of inodes in each block group.
    pub s_inodes_per_group: u32,
    /// Last mount time, lower 32 bits of seconds since the Unix epoch.
    pub s_mtime: u32,
    /// Last write time, lower 32 bits of seconds since the Unix epoch.
    pub s_wtime: u32,
    /// Number of mounts since the last consistency check.
    pub s_mnt_count: u16,
    /// Maximum mount count before a consistency check is requested.
    pub s_max_mnt_count: u16,
    /// ext4 superblock magic value (`0xEF53`).
    pub s_magic: u16,
    /// Filesystem state flags such as valid, error, and orphan states.
    pub s_state: u16,
    /// Error-handling policy encoded as an `EXT4_ERRORS_*` value.
    pub s_errors: u16,
    /// Minor revision number of the filesystem format.
    pub s_minor_rev_level: u16,
    /// Time of the last filesystem check, lower 32 bits of Unix seconds.
    pub s_lastcheck: u32,
    /// Maximum interval between filesystem checks in seconds.
    pub s_checkinterval: u32,
    /// Operating system that created the filesystem (`EXT4_OS_*`).
    pub s_creator_os: u32,
    /// Filesystem revision level (`EXT4_GOOD_OLD_REV` or `EXT4_DYNAMIC_REV`).
    pub s_rev_level: u32,
    /// Default user ID allowed to allocate reserved blocks.
    pub s_def_resuid: u16,
    /// Default group ID allowed to allocate reserved blocks.
    pub s_def_resgid: u16,
    /// First inode number available for non-reserved inodes.
    pub s_first_ino: u32,
    /// Size of each on-disk inode in bytes.
    pub s_inode_size: u16,
    /// Block group number of this superblock copy; zero for the primary copy.
    pub s_block_group_nr: u16,
    /// Compatible filesystem feature bitset.
    pub s_feature_compat: u32,
    /// Incompatible filesystem feature bitset.
    pub s_feature_incompat: u32,
    /// Read-only-compatible filesystem feature bitset.
    pub s_feature_ro_compat: u32,
    /// Filesystem universally unique identifier.
    pub s_uuid: [u8; 16],
    /// NUL-padded filesystem volume label.
    pub s_volume_name: [u8; 16],
    /// NUL-padded path where the filesystem was last mounted.
    pub s_last_mounted: [u8; 64],
    /// Bitmap of compression algorithms used by the filesystem.
    pub s_algorithm_usage_bitmap: u32,
    /// Number of blocks to preallocate for regular files.
    pub s_prealloc_blocks: u8,
    /// Number of blocks to preallocate for directories.
    pub s_prealloc_dir_blocks: u8,
    /// Number of reserved group-descriptor blocks kept for online resize.
    pub s_reserved_gdt_blocks: u16,
    /// UUID identifying the journal associated with this filesystem.
    pub s_journal_uuid: [u8; 16],
    /// Inode number of the internal journal, or zero for no internal journal.
    pub s_journal_inum: u32,
    /// Device number of an external journal, or zero for an internal journal.
    pub s_journal_dev: u32,
    /// Inode number at the head of the legacy orphan inode list.
    pub s_last_orphan: u32,
    /// Four-word seed for directory hash functions.
    pub s_hash_seed: [u32; 4],
    /// Default directory hash algorithm version.
    pub s_def_hash_version: u8,
    /// Journal backup type stored in `s_jnl_blocks`.
    pub s_jnl_backup_type: u8,
    /// Size of each block-group descriptor in bytes.
    pub s_desc_size: u16,
    /// Default mount options stored as a bitmask.
    pub s_default_mount_opts: u32,
    /// First meta block group when `META_BG` is enabled.
    pub s_first_meta_bg: u32,
    /// Time at which the filesystem was created, lower 32 bits of Unix seconds.
    pub s_mkfs_time: u32,
    /// Backup copy of the journal inode's block map and size words.
    pub s_jnl_blocks: [u32; 17],
    /// High 32 bits of the total filesystem block count.
    pub s_blocks_count_hi: u32,
    /// High 32 bits of the reserved-block count.
    pub s_r_blocks_count_hi: u32,
    /// High 32 bits of the free-block count.
    pub s_free_blocks_count_hi: u32,
    /// Minimum extra inode-area size in bytes.
    pub s_min_extra_isize: u16,
    /// Desired extra inode-area size in bytes for newly created inodes.
    pub s_want_extra_isize: u16,
    /// Miscellaneous filesystem flags such as signed or unsigned directory hashes.
    pub s_flags: u32,
    /// RAID stride in filesystem blocks.
    pub s_raid_stride: u16,
    /// Multiple-mount-protection check interval in seconds.
    pub s_mmp_interval: u16,
    /// Physical block number of the MMP protection block.
    pub s_mmp_block: u64,
    /// RAID stripe width in filesystem blocks.
    pub s_raid_stripe_width: u32,
    /// Log2 number of block groups in each flexible block group.
    pub s_log_groups_per_flex: u8,
    /// Metadata checksum algorithm identifier.
    pub s_checksum_type: u8,
    /// Encryption policy level used by the filesystem.
    pub s_encryption_level: u8,
    /// Reserved alignment byte between the encryption and statistics fields.
    pub s_reserved_pad: u8,
    /// Total number of kilobytes written to the filesystem.
    pub s_kbytes_written: u64,
    /// Inode number of the active snapshot, or zero when absent.
    pub s_snapshot_inum: u32,
    /// Sequential snapshot identifier.
    pub s_snapshot_id: u32,
    /// Number of blocks reserved for snapshot data.
    pub s_snapshot_r_blocks_count: u64,
    /// Inode number at the head of the snapshot list.
    pub s_snapshot_list: u32,
    /// Number of filesystem errors recorded in the superblock.
    pub s_error_count: u32,
    /// Time of the first recorded error, lower 32 bits of Unix seconds.
    pub s_first_error_time: u32,
    /// Inode number associated with the first recorded error.
    pub s_first_error_ino: u32,
    /// Block number associated with the first recorded error.
    pub s_first_error_block: u64,
    /// NUL-padded name of the function where the first error occurred.
    pub s_first_error_func: [u8; 32],
    /// Source line where the first error occurred.
    pub s_first_error_line: u32,
    /// Time of the most recent error, lower 32 bits of Unix seconds.
    pub s_last_error_time: u32,
    /// Inode number associated with the most recent error.
    pub s_last_error_ino: u32,
    /// Source line where the most recent error occurred.
    pub s_last_error_line: u32,
    /// Block number associated with the most recent error.
    pub s_last_error_block: u64,
    /// NUL-padded name of the function where the most recent error occurred.
    pub s_last_error_func: [u8; 32],
    /// NUL-padded mount options used for this filesystem.
    pub s_mount_opts: [u8; 64],
    /// Inode number storing user-quota data, or zero when absent.
    pub s_usr_quota_inum: u32,
    /// Inode number storing group-quota data, or zero when absent.
    pub s_grp_quota_inum: u32,
    /// Filesystem-overhead block count reported for usage accounting.
    pub s_overhead_blocks: u32,
    /// Backup block-group numbers when `SPARSE_SUPER2` is enabled.
    pub s_backup_bgs: [u32; 2],
    /// Supported encryption algorithm identifiers.
    pub s_encrypt_algos: [u8; 4],
    /// Salt derived from the encryption password.
    pub s_encrypt_pw_salt: [u8; 16],
    /// Inode number of the `lost+found` directory.
    pub s_lpf_ino: u32,
    /// Inode number storing project-quota data, or zero when absent.
    pub s_prj_quota_inum: u32,
    /// Stored metadata checksum seed when `CSUM_SEED` is enabled.
    pub s_checksum_seed: u32,
    /// High 8 bits extending `s_wtime` to 40 bits.
    pub s_wtime_hi: u8,
    /// High 8 bits extending `s_mtime` to 40 bits.
    pub s_mtime_hi: u8,
    /// High 8 bits extending `s_mkfs_time` to 40 bits.
    pub s_mkfs_time_hi: u8,
    /// High 8 bits extending `s_lastcheck` to 40 bits.
    pub s_lastcheck_hi: u8,
    /// High 8 bits extending `s_first_error_time` to 40 bits.
    pub s_first_error_time_hi: u8,
    /// High 8 bits extending `s_last_error_time` to 40 bits.
    pub s_last_error_time_hi: u8,
    /// System error code recorded for the first filesystem error.
    pub s_first_error_errcode: u8,
    /// System error code recorded for the most recent filesystem error.
    pub s_last_error_errcode: u8,
    /// Filename character encoding identifier.
    pub s_encoding: u16,
    /// Modifier flags for the filename character encoding.
    pub s_encoding_flags: u16,
    /// Inode number of the orphan file, or zero when absent.
    pub s_orphan_file_inum: u32,
    /// Reserved words that must be zero for format compatibility.
    pub s_reserved: [u32; 94],
    /// Checksum of the superblock bytes before this field when metadata
    /// checksums are enabled.
    pub s_checksum: u32,
}
