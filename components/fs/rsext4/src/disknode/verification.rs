//! Verus specifications for extent record decoding.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::{Ext4Extent, Ext4ExtentHeader, Ext4ExtentIdx};
#[cfg(verus_only)]
use crate::endian::verification::{le_u16_at, le_u32_at};

verus! {

pub open spec fn header_decode_matches(bytes: Seq<u8>, header: Ext4ExtentHeader) -> bool {
    &&& header.eh_magic == le_u16_at(bytes, 0)
    &&& header.eh_entries == le_u16_at(bytes, 2)
    &&& header.eh_max == le_u16_at(bytes, 4)
    &&& header.eh_depth == le_u16_at(bytes, 6)
    &&& header.eh_generation == le_u32_at(bytes, 8)
}

pub open spec fn idx_decode_matches(bytes: Seq<u8>, idx: Ext4ExtentIdx) -> bool {
    &&& idx.ei_block == le_u32_at(bytes, 0)
    &&& idx.ei_leaf_lo == le_u32_at(bytes, 4)
    &&& idx.ei_leaf_hi == le_u16_at(bytes, 8)
    &&& idx.ei_unused == le_u16_at(bytes, 10)
}

pub open spec fn extent_decode_matches(bytes: Seq<u8>, extent: Ext4Extent) -> bool {
    &&& extent.ee_block == le_u32_at(bytes, 0)
    &&& extent.ee_len == le_u16_at(bytes, 4)
    &&& extent.ee_start_hi == le_u16_at(bytes, 6)
    &&& extent.ee_start_lo == le_u32_at(bytes, 8)
}


pub proof fn extent_records_decode_reads_only_twelve_bytes(
    record: Seq<u8>,
    longer: Seq<u8>,
    header: Ext4ExtentHeader,
    idx: Ext4ExtentIdx,
    extent: Ext4Extent,
)
    requires
        record.len() == 12,
        longer.len() == 16,
        forall|i: int| 0 <= i < 12 ==> record[i] == longer[i],
    ensures
        header_decode_matches(record, header) == header_decode_matches(longer, header),
        idx_decode_matches(record, idx) == idx_decode_matches(longer, idx),
        extent_decode_matches(record, extent) == extent_decode_matches(longer, extent),
{
    assert forall|i: int| 0 <= i < 12 implies record[i] == longer[i] by { }
    assert(le_u16_at(record, 0) == le_u16_at(longer, 0));
    assert(le_u16_at(record, 2) == le_u16_at(longer, 2));
    assert(le_u16_at(record, 4) == le_u16_at(longer, 4));
    assert(le_u16_at(record, 6) == le_u16_at(longer, 6));
    assert(le_u16_at(record, 8) == le_u16_at(longer, 8));
    assert(le_u16_at(record, 10) == le_u16_at(longer, 10));
    assert(le_u32_at(record, 0) == le_u32_at(longer, 0));
    assert(le_u32_at(record, 4) == le_u32_at(longer, 4));
    assert(le_u32_at(record, 8) == le_u32_at(longer, 8));
}

} // verus!
