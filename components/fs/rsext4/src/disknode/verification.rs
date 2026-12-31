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

/// `0x8000` encodes 32768 initialized blocks; only larger values are unwritten.
pub proof fn witness_extent_length_boundaries()
    ensures
        crate::verification::decode_extent_len(0u16) == 0u32,
        crate::verification::decode_extent_len(0x8000u16) == 32768u32,
        crate::verification::decode_extent_len(0x8001u16) == 1u32,
        crate::verification::decode_extent_len(0xffffu16) == 32767u32,
        crate::verification::extent_raw_is_unwritten(0x8000u16) == false,
        crate::verification::extent_raw_is_unwritten(0x8001u16) == true,
        crate::verification::encode_len_result(32768u32, false, Some(0x8000u16)),
        crate::verification::encode_len_result(32767u32, true, Some(0xffffu16)),
        crate::verification::encode_len_result(32768u32, true, None),
{
    assert(crate::verification::decode_extent_len(0u16) == 0u32) by (compute_only);
    assert(crate::verification::decode_extent_len(0x8000u16) == 32768u32) by (compute_only);
    assert(crate::verification::decode_extent_len(0x8001u16) == 1u32) by (compute_only);
    assert(crate::verification::decode_extent_len(0xffffu16) == 32767u32) by (compute_only);
    assert(crate::verification::extent_raw_is_unwritten(0x8000u16) == false) by (compute_only);
    assert(crate::verification::extent_raw_is_unwritten(0x8001u16) == true) by (compute_only);
    assert(crate::verification::encode_len_result(32768u32, false, Some(0x8000u16)))
        by (compute_only);
    assert(crate::verification::encode_len_result(32767u32, true, Some(0xffffu16)))
        by (compute_only);
    assert(crate::verification::encode_len_result(32768u32, true, None)) by (compute_only);
}

pub open spec fn highest_48_bit_extent() -> Ext4Extent {
    Ext4Extent {
        ee_block: 0u32,
        ee_len: 1u16,
        ee_start_hi: 0xffffu16,
        ee_start_lo: 0xffff_ffffu32,
    }
}

pub proof fn witness_constructed_highest_48_bit_physical_start()
    ensures
        crate::verification::extent_physical_start(highest_48_bit_extent())
            == 0x0000_FFFF_FFFF_FFFF,
        crate::verification::extent_constructed(
            highest_48_bit_extent(),
            0u32,
            0x0000_FFFF_FFFF_FFFFu64,
            1u16,
        ),
{
    assert(crate::verification::extent_physical_start(highest_48_bit_extent())
        == 0x0000_FFFF_FFFF_FFFF) by (compute_only);
    assert(crate::verification::extent_constructed(
        highest_48_bit_extent(),
        0u32,
        0x0000_FFFF_FFFF_FFFFu64,
        1u16,
    )) by (compute_only);
}

#[cfg(verus_only)]
pub(crate) fn witness_checked_physical_starts() {
    let max = 0x0000_FFFF_FFFF_FFFFu64;
    let valid = Ext4Extent::try_new(4, max, 2, false);
    let at_limit = Ext4Extent::new_unwritten(5, max + 1, 1);
    let above_limit = Ext4Extent::try_new(5, max + 38, 1, false);
    proof {
        assert(valid is Some);
        assert(at_limit is None);
        assert(above_limit is None);
    }
    if let Some(original) = valid {
        let decoded = original.start_block();
        let beyond = original.with_range(5, max + 1, 1);
        let nonzero_low = original.with_range(5, max + 38, 1);
        proof {
            assert(decoded == max);
            assert(beyond is None && nonzero_low is None);
        }
    }
}

pub proof fn witness_unwritten_extent_encoding()
    ensures
        crate::verification::extent_new_unwritten_result(
            0u32,
            1u64,
            1u32,
            Some(Ext4Extent {
                ee_block: 0u32,
                ee_len: 0x8001u16,
                ee_start_hi: 0u16,
                ee_start_lo: 1u32,
            }),
        ),
{
    assert(crate::verification::extent_new_unwritten_result(
        0u32,
        1u64,
        1u32,
        Some(Ext4Extent {
            ee_block: 0u32,
            ee_len: 0x8001u16,
            ee_start_hi: 0u16,
            ee_start_lo: 1u32,
        }),
    )) by (compute_only);
}

} // verus!
