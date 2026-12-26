//! Verus specifications and proof entries for block bitmap allocation.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::{AbsoluteBN, block::BlockAlloc};
#[cfg(verus_only)]
use crate::{
    bitmap::{
        BitmapError,
        verification::{
            bitmap_with_bit, contiguous_free_is, expected_batch_update, expected_single_update,
            first_free_is, readable_bits, scan_run_result, set_range_bits,
        },
    },
    blockgroup_description::Ext4GroupDesc,
    error::{Ext4Error, Ext4ErrorKind},
};

verus! {

/// Whether the descriptor reports at least one free block.
pub open spec fn group_desc_reported_free(desc: &Ext4GroupDesc) -> bool {
    ((desc.bg_free_blocks_count_hi as u32) << 16 | desc.bg_free_blocks_count_lo as u32) != 0
}

/// Maps a bitmap error to the allocator-level error category.
pub open spec fn bitmap_error_kind(error: BitmapError) -> Ext4ErrorKind {
    match error {
        BitmapError::IndexOutOfRange => Ext4ErrorKind::InvalidInput,
        BitmapError::AlreadyAllocated => Ext4ErrorKind::AlreadyExists,
        BitmapError::AlreadyFree => Ext4ErrorKind::NotFound,
    }
}

/// Bare-call contract for error mapping with proof-note binding.
pub open spec fn map_bitmap_error_ensures(error: BitmapError, ret: Ext4Error) -> bool {
    ret.kind_spec() == bitmap_error_kind(error)
}

/// Bare-call contract for `BGIndex::absolute_block` with proof-note binding.
pub open spec fn absolute_block_ensures(block_raw: u32, ret: AbsoluteBN) -> bool {
    ret.raw_spec() == block_raw as u64
}

/// Bare-call contract for allocator block-to-global conversion with proof-note binding.
pub open spec fn block_to_global_ensures(block_raw: u32, ret: AbsoluteBN) -> bool {
    ret.raw_spec() == block_raw as u64
}

/// Contract of `BlockAllocator::free_block`.
pub open spec fn free_block_ensures(
    data_before: Seq<u8>,
    capacity: u32,
    block_idx: u32,
    ret: Result<(), Ext4Error>,
    data_after: Seq<u8>,
) -> bool {
    let expected = expected_single_update(data_before, capacity, block_idx, false);
    match ret {
        Ok(()) => expected.0 == Ok(()) && data_after == expected.1,
        Err(error) => match expected.0 {
            Err(bitmap_error) => {
                error.kind_spec() == bitmap_error_kind(bitmap_error)
                    && data_after == expected.1
            }
            Ok(()) => false,
        },
    }
}

/// Contract of `BlockAllocator::free_blocks`.
pub open spec fn free_blocks_ensures(
    data_before: Seq<u8>,
    capacity: u32,
    start_idx: u32,
    count: u32,
    ret: Result<(), Ext4Error>,
    data_after: Seq<u8>,
) -> bool {
    let expected = expected_batch_update(data_before, capacity, start_idx, count, false);
    match ret {
        Ok(()) => expected.0 == Ok(()) && data_after == expected.1,
        Err(error) => match expected.0 {
            Err(bitmap_error) => {
                error.kind_spec() == bitmap_error_kind(bitmap_error)
                    && data_after == expected.1
            }
            Ok(()) => false,
        },
    }
}

/// Contract of `BlockAllocator::find_free_block`.
pub open spec fn find_free_block_ensures(
    data: Seq<u8>,
    capacity: u32,
    ret: Result<Option<u32>, Ext4Error>,
) -> bool {
    match ret {
        Ok(index) => first_free_is(
            data,
            readable_bits(data.len() as int, capacity),
            index,
        ),
        Err(_) => false,
    }
}

/// Contract of `BlockAllocator::find_contiguous_free_blocks`.
pub open spec fn find_contiguous_free_blocks_ensures(
    data: Seq<u8>,
    capacity: u32,
    count: u32,
    ret: Result<Option<u32>, Ext4Error>,
) -> bool {
    match ret {
        Ok(index) => contiguous_free_is(
            data,
            readable_bits(data.len() as int, capacity),
            count,
            index,
        ),
        Err(_) => false,
    }
}

/// Contract of `BlockAllocator::alloc_block_in_group` on group zero.
pub open spec fn alloc_block_ensures(
    data_before: Seq<u8>,
    capacity: u32,
    group_raw: u32,
    reported_free: bool,
    ret: Result<BlockAlloc, Ext4Error>,
    data_after: Seq<u8>,
) -> bool {
    let limit = readable_bits(data_before.len() as int, capacity);
    if !reported_free {
        match ret {
            Ok(_) => false,
            Err(error) => {
                error.kind_spec() == Ext4ErrorKind::NoSpace && data_after == data_before
            }
        }
    } else {
        match ret {
            Err(error) => {
                &&& error.kind_spec() == Ext4ErrorKind::NoSpace
                &&& first_free_is(data_before, limit, None)
                &&& data_after == data_before
            }
            Ok(alloc) => {
                let start = alloc.block_in_group.raw_spec();
                &&& first_free_is(data_before, limit, Some(start))
                &&& alloc.group_idx.raw_spec() == group_raw
                &&& alloc.global_block.raw_spec() == start as u64
                &&& data_after == bitmap_with_bit(data_before, start as int, true)
            }
        }
    }
}

/// Contract of `BlockAllocator::alloc_contiguous_blocks` on group zero.
pub open spec fn alloc_contiguous_ensures(
    data_before: Seq<u8>,
    capacity: u32,
    group_raw: u32,
    count: u32,
    ret: Result<BlockAlloc, Ext4Error>,
    data_after: Seq<u8>,
) -> bool {
    let limit = readable_bits(data_before.len() as int, capacity);
    if count == 0 {
        match ret {
            Ok(_) => false,
            Err(error) => {
                error.kind_spec() == Ext4ErrorKind::InvalidInput && data_after == data_before
            }
        }
    } else {
        match ret {
            Err(error) => {
                &&& error.kind_spec() == Ext4ErrorKind::NoSpace
                &&& contiguous_free_is(data_before, limit, count, None)
                &&& data_after == data_before
            }
            Ok(alloc) => {
                let start = alloc.block_in_group.raw_spec();
                let expected = expected_batch_update(
                    data_before,
                    capacity,
                    start,
                    count,
                    true,
                );
                &&& contiguous_free_is(data_before, limit, count, Some(start))
                &&& alloc.group_idx.raw_spec() == group_raw
                &&& alloc.global_block.raw_spec() == start as u64
                &&& expected.0 == Ok(())
                &&& data_after == expected.1
            }
        }
    }
}

/// Allocator scan obligations use the same lowest-range result as the bitmap view.
pub proof fn block_allocator_scans_and_updates_bitmap(
    data: Seq<u8>,
    capacity: u32,
    count: u32,
)
    requires
        data.len() <= 2,
        capacity <= 17,
        count > 0,
    ensures
        contiguous_free_is(
            data,
            readable_bits(data.len() as int, capacity),
            count,
            scan_run_result(data, readable_bits(data.len() as int, capacity), count),
        ),
{
    crate::bitmap::verification::lemma_scan_run_correct(
        data,
        readable_bits(data.len() as int, capacity),
        count,
    );
}

/// A witness that allocator-sized input can select and commit a cross-byte run.
pub proof fn witness_allocator_cross_byte_allocation()
    ensures
        contiguous_free_is(
            seq![0x3fu8, 0x00u8],
            readable_bits(2, 12),
            3,
            Some(6),
        ),
        expected_batch_update(
            seq![0x3fu8, 0x00u8],
            12,
            6,
            3,
            true,
        ).0 == Ok(()),
{
    assert(scan_run_result(seq![0x3fu8, 0x00u8], readable_bits(2, 12), 3) == Some(6))
        by (compute_only);
    crate::bitmap::verification::lemma_scan_run_correct(
        seq![0x3fu8, 0x00u8],
        readable_bits(2, 12),
        3,
    );
    assert(contiguous_free_is(
        seq![0x3fu8, 0x00u8],
        readable_bits(2, 12),
        3,
        Some(6),
    ));
    assert(expected_batch_update(
        seq![0x3fu8, 0x00u8],
        12,
        6,
        3,
        true,
    ) == (Ok(()), seq![0xffu8, 0x01u8])) by (compute_only);
}

/// A witness that an allocator query can find no complete free range.
pub proof fn witness_allocator_no_solution()
    ensures
        contiguous_free_is(
            seq![0xfeu8],
            readable_bits(1, 8),
            8,
            None,
        ),
{
    crate::bitmap::verification::witness_no_contiguous_solution();
}

/// A witness that a zero-count allocation request is outside the valid count domain.
pub proof fn witness_allocator_zero_count_rejected()
    ensures
        contiguous_free_is(
            seq![0x00u8],
            readable_bits(1, 8),
            0,
            None,
        ),
{
    assert(contiguous_free_is(
        seq![0x00u8],
        readable_bits(1, 8),
        0,
        None,
    ));
}

} // verus!
