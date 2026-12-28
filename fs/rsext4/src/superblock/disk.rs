//! Disk serialization for the ext4 superblock.

#[cfg(feature = "verus")]
use vstd::prelude::*;

use super::Ext4Superblock;
use crate::endian::*;

#[cfg_attr(feature = "verus", verus_verify)]
impl Ext4Superblock {
    /// Decodes the fixed 1024-byte on-disk superblock record.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires bytes@.len() >= Self::SUPERBLOCK_SIZE,
            ensures
                #[verifier::proof_note("superblock_decode_reads_only_its_record")]
                super::verification::superblock_decode_ensures(bytes@, ret)
        )
    )]
    pub(crate) fn decode_disk_bytes(bytes: &[u8]) -> Self {
        let mut sb = Self::default();

        macro_rules! read_u32_at {
            ($off:expr) => {{
                #[cfg(verus_only)]
                proof! {
                    assert(bytes@.len() >= $off + 4);
                }
                read_u32_le(&bytes[$off..$off + 4])
            }};
        }

        macro_rules! read_u16_at {
            ($off:expr) => {{
                #[cfg(verus_only)]
                proof! {
                    assert(bytes@.len() >= $off + 2);
                }
                read_u16_le(&bytes[$off..$off + 2])
            }};
        }

        macro_rules! read_u64_at {
            ($off:expr) => {{
                #[cfg(verus_only)]
                proof! {
                    assert(bytes@.len() >= $off + 8);
                }
                read_u64_le(&bytes[$off..$off + 8])
            }};
        }

        macro_rules! read_u8_at {
            ($off:expr) => {{
                #[cfg(verus_only)]
                proof! {
                    assert(bytes@.len() >= $off + 1);
                }
                bytes[$off]
            }};
        }

        macro_rules! read_bytes_at {
            ($off:expr, $len:expr) => {{
                #[cfg(verus_only)]
                proof! {
                    assert(bytes@.len() >= $off + $len);
                }
                let slice = &bytes[$off..$off + $len];
                let mut arr = [0u8; $len];
                let mut i = 0usize;
                #[cfg_attr(
                                                        all(feature = "verus", verus_only),
                                                        verus_spec(
                                                            invariant
                                                                i <= $len,
                                                                slice@.len() == $len,
                                                            decreases $len - i
                                                        )
                                                    )]
                while i < $len {
                    arr[i] = slice[i];
                    i += 1;
                }
                arr
            }};
        }

        macro_rules! read_u32_array_at {
            ($off:expr, $len:expr) => {{
                let mut arr = [0u32; $len];
                let mut i = 0usize;
                #[cfg_attr(
                                all(feature = "verus", verus_only),
                                verus_spec(
                                    invariant
                                        i <= $len,
                                        ($off as int) + ($len as int) * 4 <= bytes@.len(),
                                    decreases $len - i
                                )
                            )]
                while i < $len {
                    #[cfg(verus_only)]
                    proof! {
                        assert(i < $len);
                        assert($off + i * 4 + 4 <= $off + $len * 4);
                        assert($off + $len * 4 <= bytes@.len());
                    }
                    let item_offset = $off + i * 4;
                    arr[i] = read_u32_le(&bytes[item_offset..item_offset + 4]);
                    i += 1;
                }
                arr
            }};
        }

        sb.s_inodes_count = read_u32_at!(0);
        sb.s_blocks_count_lo = read_u32_at!(4);
        sb.s_r_blocks_count_lo = read_u32_at!(8);
        sb.s_free_blocks_count_lo = read_u32_at!(12);
        sb.s_free_inodes_count = read_u32_at!(16);
        sb.s_first_data_block = read_u32_at!(20);
        sb.s_log_block_size = read_u32_at!(24);
        sb.s_log_cluster_size = read_u32_at!(28);
        sb.s_blocks_per_group = read_u32_at!(32);
        sb.s_clusters_per_group = read_u32_at!(36);
        sb.s_inodes_per_group = read_u32_at!(40);
        sb.s_mtime = read_u32_at!(44);
        sb.s_wtime = read_u32_at!(48);
        sb.s_mnt_count = read_u16_at!(52);
        sb.s_max_mnt_count = read_u16_at!(54);
        sb.s_magic = read_u16_at!(56);
        sb.s_state = read_u16_at!(58);
        sb.s_errors = read_u16_at!(60);
        sb.s_minor_rev_level = read_u16_at!(62);
        sb.s_lastcheck = read_u32_at!(64);
        sb.s_checkinterval = read_u32_at!(68);
        sb.s_creator_os = read_u32_at!(72);
        sb.s_rev_level = read_u32_at!(76);
        sb.s_def_resuid = read_u16_at!(80);
        sb.s_def_resgid = read_u16_at!(82);
        sb.s_first_ino = read_u32_at!(84);
        sb.s_inode_size = read_u16_at!(88);
        sb.s_block_group_nr = read_u16_at!(90);
        sb.s_feature_compat = read_u32_at!(92);
        sb.s_feature_incompat = read_u32_at!(96);
        sb.s_feature_ro_compat = read_u32_at!(100);
        sb.s_uuid = read_bytes_at!(104, 16);
        sb.s_volume_name = read_bytes_at!(120, 16);
        sb.s_last_mounted = read_bytes_at!(136, 64);
        sb.s_algorithm_usage_bitmap = read_u32_at!(200);
        sb.s_prealloc_blocks = read_u8_at!(204);
        sb.s_prealloc_dir_blocks = read_u8_at!(205);
        sb.s_reserved_gdt_blocks = read_u16_at!(206);
        sb.s_journal_uuid = read_bytes_at!(208, 16);
        sb.s_journal_inum = read_u32_at!(224);
        sb.s_journal_dev = read_u32_at!(228);
        sb.s_last_orphan = read_u32_at!(232);
        sb.s_hash_seed = read_u32_array_at!(236, 4);
        sb.s_def_hash_version = read_u8_at!(252);
        sb.s_jnl_backup_type = read_u8_at!(253);
        sb.s_desc_size = read_u16_at!(254);
        sb.s_default_mount_opts = read_u32_at!(256);
        sb.s_first_meta_bg = read_u32_at!(260);
        sb.s_mkfs_time = read_u32_at!(264);
        sb.s_jnl_blocks = read_u32_array_at!(268, 17);
        sb.s_blocks_count_hi = read_u32_at!(336);
        sb.s_r_blocks_count_hi = read_u32_at!(340);
        sb.s_free_blocks_count_hi = read_u32_at!(344);
        sb.s_min_extra_isize = read_u16_at!(348);
        sb.s_want_extra_isize = read_u16_at!(350);
        sb.s_flags = read_u32_at!(352);
        sb.s_raid_stride = read_u16_at!(356);
        sb.s_mmp_interval = read_u16_at!(358);
        sb.s_mmp_block = read_u64_at!(360);
        sb.s_raid_stripe_width = read_u32_at!(368);
        sb.s_log_groups_per_flex = read_u8_at!(372);
        sb.s_checksum_type = read_u8_at!(373);
        sb.s_encryption_level = read_u8_at!(374);
        sb.s_reserved_pad = read_u8_at!(375);
        sb.s_kbytes_written = read_u64_at!(376);
        sb.s_snapshot_inum = read_u32_at!(384);
        sb.s_snapshot_id = read_u32_at!(388);
        sb.s_snapshot_r_blocks_count = read_u64_at!(392);
        sb.s_snapshot_list = read_u32_at!(400);
        sb.s_error_count = read_u32_at!(404);
        sb.s_first_error_time = read_u32_at!(408);
        sb.s_first_error_ino = read_u32_at!(412);
        sb.s_first_error_block = read_u64_at!(416);
        sb.s_first_error_func = read_bytes_at!(424, 32);
        sb.s_first_error_line = read_u32_at!(456);
        sb.s_last_error_time = read_u32_at!(460);
        sb.s_last_error_ino = read_u32_at!(464);
        sb.s_last_error_line = read_u32_at!(468);
        sb.s_last_error_block = read_u64_at!(472);
        sb.s_last_error_func = read_bytes_at!(480, 32);
        sb.s_mount_opts = read_bytes_at!(512, 64);
        sb.s_usr_quota_inum = read_u32_at!(576);
        sb.s_grp_quota_inum = read_u32_at!(580);
        sb.s_overhead_blocks = read_u32_at!(584);
        sb.s_backup_bgs = [read_u32_at!(588), read_u32_at!(592)];
        sb.s_encrypt_algos = read_bytes_at!(596, 4);
        sb.s_encrypt_pw_salt = read_bytes_at!(600, 16);
        sb.s_lpf_ino = read_u32_at!(616);
        sb.s_prj_quota_inum = read_u32_at!(620);
        sb.s_checksum_seed = read_u32_at!(624);
        sb.s_wtime_hi = read_u8_at!(628);
        sb.s_mtime_hi = read_u8_at!(629);
        sb.s_mkfs_time_hi = read_u8_at!(630);
        sb.s_lastcheck_hi = read_u8_at!(631);
        sb.s_first_error_time_hi = read_u8_at!(632);
        sb.s_last_error_time_hi = read_u8_at!(633);
        sb.s_first_error_errcode = read_u8_at!(634);
        sb.s_last_error_errcode = read_u8_at!(635);
        sb.s_encoding = read_u16_at!(636);
        sb.s_encoding_flags = read_u16_at!(638);
        sb.s_orphan_file_inum = read_u32_at!(640);
        sb.s_reserved = read_u32_array_at!(644, 94);
        sb.s_checksum = read_u32_at!(1020);

        sb
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            ensures
                #[verifier::proof_note("superblock_decode_reads_only_its_record")]
                super::verification::disk_size_ensures(ret)
        )
    )]
    pub(crate) const fn disk_size_verified() -> usize {
        Self::SUPERBLOCK_SIZE
    }
}

impl DiskFormat for Ext4Superblock {
    fn from_disk_bytes(bytes: &[u8]) -> Self {
        Self::decode_disk_bytes(bytes)
    }

    fn to_disk_bytes(&self, bytes: &mut [u8]) {
        let need = Self::min_disk_bytes();
        if bytes.len() < need {
            crate::endian::reject_short(core::any::type_name::<Self>(), need, bytes.len(), bytes);
            return;
        }
        let mut offset = 0;

        macro_rules! write_u32 {
            ($val:expr) => {{
                write_u32_le($val, &mut bytes[offset..]);
                offset += 4;
            }};
        }

        macro_rules! write_u16 {
            ($val:expr) => {{
                write_u16_le($val, &mut bytes[offset..]);
                offset += 2;
            }};
        }

        macro_rules! write_u64 {
            ($val:expr) => {{
                write_u64_le($val, &mut bytes[offset..]);
                offset += 8;
            }};
        }

        macro_rules! write_u8 {
            ($val:expr) => {{
                bytes[offset] = $val;
                offset += 1;
            }};
        }

        macro_rules! write_bytes {
            ($arr:expr) => {{
                let len = $arr.len();
                bytes[offset..offset + len].copy_from_slice(&$arr);
                offset += len;
            }};
        }

        macro_rules! write_u32_array {
            ($arr:expr) => {{
                for val in $arr.iter() {
                    write_u32!(*val);
                }
            }};
        }

        write_u32!(self.s_inodes_count);
        write_u32!(self.s_blocks_count_lo);
        write_u32!(self.s_r_blocks_count_lo);
        write_u32!(self.s_free_blocks_count_lo);
        write_u32!(self.s_free_inodes_count);
        write_u32!(self.s_first_data_block);
        write_u32!(self.s_log_block_size);
        write_u32!(self.s_log_cluster_size);
        write_u32!(self.s_blocks_per_group);
        write_u32!(self.s_clusters_per_group);
        write_u32!(self.s_inodes_per_group);
        write_u32!(self.s_mtime);
        write_u32!(self.s_wtime);

        write_u16!(self.s_mnt_count);
        write_u16!(self.s_max_mnt_count);
        write_u16!(self.s_magic);
        write_u16!(self.s_state);
        write_u16!(self.s_errors);
        write_u16!(self.s_minor_rev_level);
        write_u32!(self.s_lastcheck);
        write_u32!(self.s_checkinterval);
        write_u32!(self.s_creator_os);
        write_u32!(self.s_rev_level);
        write_u16!(self.s_def_resuid);
        write_u16!(self.s_def_resgid);

        write_u32!(self.s_first_ino);
        write_u16!(self.s_inode_size);
        write_u16!(self.s_block_group_nr);
        write_u32!(self.s_feature_compat);
        write_u32!(self.s_feature_incompat);
        write_u32!(self.s_feature_ro_compat);
        write_bytes!(self.s_uuid);
        write_bytes!(self.s_volume_name);
        write_bytes!(self.s_last_mounted);
        write_u32!(self.s_algorithm_usage_bitmap);

        write_u8!(self.s_prealloc_blocks);
        write_u8!(self.s_prealloc_dir_blocks);
        write_u16!(self.s_reserved_gdt_blocks);

        write_bytes!(self.s_journal_uuid);
        write_u32!(self.s_journal_inum);
        write_u32!(self.s_journal_dev);
        write_u32!(self.s_last_orphan);
        write_u32_array!(self.s_hash_seed);
        write_u8!(self.s_def_hash_version);
        write_u8!(self.s_jnl_backup_type);
        write_u16!(self.s_desc_size);
        write_u32!(self.s_default_mount_opts);
        write_u32!(self.s_first_meta_bg);

        write_u32!(self.s_mkfs_time);
        write_u32_array!(self.s_jnl_blocks);

        write_u32!(self.s_blocks_count_hi);
        write_u32!(self.s_r_blocks_count_hi);
        write_u32!(self.s_free_blocks_count_hi);
        write_u16!(self.s_min_extra_isize);
        write_u16!(self.s_want_extra_isize);
        write_u32!(self.s_flags);
        write_u16!(self.s_raid_stride);
        write_u16!(self.s_mmp_interval);
        write_u64!(self.s_mmp_block);
        write_u32!(self.s_raid_stripe_width);

        write_u8!(self.s_log_groups_per_flex);
        write_u8!(self.s_checksum_type);
        write_u8!(self.s_encryption_level);
        write_u8!(self.s_reserved_pad);
        write_u64!(self.s_kbytes_written);
        write_u32!(self.s_snapshot_inum);
        write_u32!(self.s_snapshot_id);
        write_u64!(self.s_snapshot_r_blocks_count);
        write_u32!(self.s_snapshot_list);

        write_u32!(self.s_error_count);
        write_u32!(self.s_first_error_time);
        write_u32!(self.s_first_error_ino);
        write_u64!(self.s_first_error_block);
        write_bytes!(self.s_first_error_func);
        write_u32!(self.s_first_error_line);
        write_u32!(self.s_last_error_time);
        write_u32!(self.s_last_error_ino);
        write_u32!(self.s_last_error_line);
        write_u64!(self.s_last_error_block);
        write_bytes!(self.s_last_error_func);

        write_bytes!(self.s_mount_opts);

        write_u32!(self.s_usr_quota_inum);
        write_u32!(self.s_grp_quota_inum);
        write_u32!(self.s_overhead_blocks);
        write_u32!(self.s_backup_bgs[0]);
        write_u32!(self.s_backup_bgs[1]);

        write_bytes!(self.s_encrypt_algos);
        write_bytes!(self.s_encrypt_pw_salt);

        write_u32!(self.s_lpf_ino);
        write_u32!(self.s_prj_quota_inum);
        write_u32!(self.s_checksum_seed);
        write_u8!(self.s_wtime_hi);
        write_u8!(self.s_mtime_hi);
        write_u8!(self.s_mkfs_time_hi);
        write_u8!(self.s_lastcheck_hi);
        write_u8!(self.s_first_error_time_hi);
        write_u8!(self.s_last_error_time_hi);
        write_u8!(self.s_first_error_errcode);
        write_u8!(self.s_last_error_errcode);
        write_u16!(self.s_encoding);
        write_u16!(self.s_encoding_flags);
        write_u32!(self.s_orphan_file_inum);

        write_u32_array!(self.s_reserved);
        write_u32!(self.s_checksum);

        let _ = offset;
    }

    fn disk_size() -> usize {
        Self::disk_size_verified()
    }
}
