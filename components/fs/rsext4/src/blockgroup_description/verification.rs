//! Verus specifications for block group descriptor decoding.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::Ext4GroupDesc;
#[cfg(verus_only)]
use crate::endian::verification::{le_u16_at, le_u32_at};

verus! {

/// Record sizes ext4 accepts for a group descriptor.
pub open spec fn supported_record_size(size: usize) -> bool {
    size == Ext4GroupDesc::GOOD_OLD_DESC_SIZE
        || (size >= Ext4GroupDesc::EXT4_DESC_SIZE_64BIT
            && size <= Ext4GroupDesc::MAX_DESC_SIZE
            && (size & ((size - 1) as usize)) == 0)
}

/// Field values decoded from a group descriptor record.
pub open spec fn group_desc_decode_matches(bytes: Seq<u8>, desc: Ext4GroupDesc) -> bool {
    &&& desc.bg_block_bitmap_lo == le_u32_at(bytes, 0)
    &&& desc.bg_inode_bitmap_lo == le_u32_at(bytes, 4)
    &&& desc.bg_inode_table_lo == le_u32_at(bytes, 8)
    &&& desc.bg_free_blocks_count_lo == le_u16_at(bytes, 12)
    &&& desc.bg_free_inodes_count_lo == le_u16_at(bytes, 14)
    &&& desc.bg_used_dirs_count_lo == le_u16_at(bytes, 16)
    &&& desc.bg_flags == le_u16_at(bytes, 18)
    &&& desc.bg_exclude_bitmap_lo == le_u32_at(bytes, 20)
    &&& desc.bg_block_bitmap_csum_lo == le_u16_at(bytes, 24)
    &&& desc.bg_inode_bitmap_csum_lo == le_u16_at(bytes, 26)
    &&& desc.bg_itable_unused_lo == le_u16_at(bytes, 28)
    &&& desc.bg_checksum == le_u16_at(bytes, 30)
    &&& if bytes.len() == Ext4GroupDesc::GOOD_OLD_DESC_SIZE {
        &&& desc.bg_block_bitmap_hi == 0
        &&& desc.bg_inode_bitmap_hi == 0
        &&& desc.bg_inode_table_hi == 0
        &&& desc.bg_free_blocks_count_hi == 0
        &&& desc.bg_free_inodes_count_hi == 0
        &&& desc.bg_used_dirs_count_hi == 0
        &&& desc.bg_itable_unused_hi == 0
        &&& desc.bg_exclude_bitmap_hi == 0
        &&& desc.bg_block_bitmap_csum_hi == 0
        &&& desc.bg_inode_bitmap_csum_hi == 0
        &&& desc.bg_reserved == 0
    } else {
        &&& desc.bg_block_bitmap_hi == le_u32_at(bytes, 32)
        &&& desc.bg_inode_bitmap_hi == le_u32_at(bytes, 36)
        &&& desc.bg_inode_table_hi == le_u32_at(bytes, 40)
        &&& desc.bg_free_blocks_count_hi == le_u16_at(bytes, 44)
        &&& desc.bg_free_inodes_count_hi == le_u16_at(bytes, 46)
        &&& desc.bg_used_dirs_count_hi == le_u16_at(bytes, 48)
        &&& desc.bg_itable_unused_hi == le_u16_at(bytes, 50)
        &&& desc.bg_exclude_bitmap_hi == le_u32_at(bytes, 52)
        &&& desc.bg_block_bitmap_csum_hi == le_u16_at(bytes, 56)
        &&& desc.bg_inode_bitmap_csum_hi == le_u16_at(bytes, 58)
        &&& desc.bg_reserved == le_u32_at(bytes, 60)
    }
}

/// Contract of `Ext4GroupDesc::decode_checked`.
pub open spec fn decode_checked_ensures(bytes: Seq<u8>, ret: Result<Ext4GroupDesc, crate::error::Ext4Error>) -> bool {
    &&& (ret is Ok) <==> supported_record_size(bytes.len() as usize)
    &&& match ret {
        Ok(desc) => group_desc_decode_matches(bytes, desc),
        Err(_) => true,
    }
}


pub proof fn group_descriptor_decode_is_total_and_stays_in_its_record(
    bytes: Seq<u8>,
    ret: Result<Ext4GroupDesc, crate::error::Ext4Error>,
)
    requires
        bytes.len() <= 128,
        decode_checked_ensures(bytes, ret),
    ensures
        (ret is Ok) <==> supported_record_size(bytes.len() as usize),
        ret is Ok ==> match ret {
            Ok(desc) => group_desc_decode_matches(bytes, desc),
            Err(_) => true,
        },
        ret is Ok && bytes.len() == Ext4GroupDesc::GOOD_OLD_DESC_SIZE ==> match ret {
            Ok(desc) => {
                &&& desc.bg_block_bitmap_hi == 0
                &&& desc.bg_inode_bitmap_hi == 0
                &&& desc.bg_inode_table_hi == 0
                &&& desc.bg_free_blocks_count_hi == 0
                &&& desc.bg_free_inodes_count_hi == 0
                &&& desc.bg_used_dirs_count_hi == 0
                &&& desc.bg_itable_unused_hi == 0
            }
            Err(_) => true,
        },
{
}

} // verus!
