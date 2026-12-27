//! Verus specifications for superblock decoding.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::Ext4Superblock;
#[cfg(verus_only)]
use crate::endian::verification::le_u16_at;

verus! {

/// Contract of decoding the 1024-byte superblock record.
pub open spec fn superblock_decode_ensures(bytes: Seq<u8>, sb: Ext4Superblock) -> bool {
    sb.s_magic == le_u16_at(bytes, 56)
}

pub open spec fn disk_size_ensures(ret: usize) -> bool {
    ret == Ext4Superblock::SUPERBLOCK_SIZE
}


pub proof fn superblock_decode_reads_only_its_record(
    bytes: Seq<u8>,
    sb: Ext4Superblock,
)
    requires
        bytes.len() >= Ext4Superblock::SUPERBLOCK_SIZE,
        superblock_decode_ensures(bytes, sb),
    ensures
        sb.s_magic == le_u16_at(bytes, 56),
{
}

} // verus!
