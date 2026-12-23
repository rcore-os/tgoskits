//! Kani harnesses for the block bitmap and block allocator: queries, counts, searches and updates
//! are checked against an independent bit view on bitmaps of up to two bytes and declared
//! capacities of up to seventeen blocks. Behind `#[cfg(kani)]`, so only `cargo kani` compiles them.

use super::{BitmapError, BlockBitmap};
use crate::{
    blockgroup_description::Ext4GroupDesc,
    bmalloc::{AbsoluteBN, BGIndex, BlockAllocator, RelativeBN},
    error::Ext4ErrorKind,
    superblock::Ext4Superblock,
};

type Storage = [u8; 2];

const MAX_DECLARED_BLOCKS: u32 = 17;

fn readable_bits(storage_len: usize, blocks_per_group: u32) -> u64 {
    let stored = (storage_len as u64).saturating_mul(8);
    u64::from(blocks_per_group).min(stored)
}

fn bit_is_set(storage: &Storage, index: u64) -> bool {
    let index = usize::try_from(index).expect("readable index fits in usize");
    (storage[index / 8] & (1u8 << (index % 8))) != 0
}

fn expected_allocated(
    storage: &Storage,
    storage_len: usize,
    blocks_per_group: u32,
    block_idx: u32,
) -> Option<bool> {
    let readable = readable_bits(storage_len, blocks_per_group);
    if u64::from(block_idx) < readable {
        Some(bit_is_set(storage, u64::from(block_idx)))
    } else {
        None
    }
}

fn expected_count_free(storage: &Storage, storage_len: usize, blocks_per_group: u32) -> u32 {
    let readable = readable_bits(storage_len, blocks_per_group);
    let mut count = 0;
    let mut index = 0;
    while index < readable {
        if !bit_is_set(storage, index) {
            count += 1;
        }
        index += 1;
    }
    count
}

fn expected_first_free(
    storage: &Storage,
    storage_len: usize,
    blocks_per_group: u32,
) -> Option<u32> {
    let readable = readable_bits(storage_len, blocks_per_group);
    let mut index = 0;
    while index < readable {
        if !bit_is_set(storage, index) {
            return Some(index as u32);
        }
        index += 1;
    }
    None
}

fn expected_contiguous_free(
    storage: &Storage,
    storage_len: usize,
    blocks_per_group: u32,
    count: u32,
) -> Option<u32> {
    if count == 0 {
        return None;
    }
    let readable = readable_bits(storage_len, blocks_per_group);
    if u64::from(count) > readable {
        return None;
    }

    let mut run = 0u64;
    let mut start = 0u64;
    let mut index = 0u64;
    while index < readable {
        if bit_is_set(storage, index) {
            run = 0;
        } else {
            if run == 0 {
                start = index;
            }
            run += 1;
            if run == u64::from(count) {
                return Some(start as u32);
            }
        }
        index += 1;
    }
    None
}

fn expected_single_update(
    original: &Storage,
    storage_len: usize,
    blocks_per_group: u32,
    block_idx: u32,
    allocate: bool,
) -> (Result<(), BitmapError>, Storage) {
    if expected_allocated(original, storage_len, blocks_per_group, block_idx).is_none() {
        return (Err(BitmapError::IndexOutOfRange), *original);
    }

    let set = bit_is_set(original, u64::from(block_idx));
    if allocate && set {
        return (Err(BitmapError::AlreadyAllocated), *original);
    }
    if !allocate && !set {
        return (Err(BitmapError::AlreadyFree), *original);
    }

    let mut expected = *original;
    let byte_idx = (block_idx / 8) as usize;
    let mask = 1u8 << (block_idx % 8);
    if allocate {
        expected[byte_idx] |= mask;
    } else {
        expected[byte_idx] &= !mask;
    }
    (Ok(()), expected)
}

fn expected_batch_update(
    original: &Storage,
    storage_len: usize,
    blocks_per_group: u32,
    start_idx: u32,
    count: u32,
    allocate: bool,
) -> (Result<(), BitmapError>, Storage) {
    if count == 0 {
        return (Ok(()), *original);
    }

    let readable = readable_bits(storage_len, blocks_per_group);
    let end = u64::from(start_idx) + u64::from(count);
    let mut index = u64::from(start_idx);
    while index < end.min(readable) {
        let set = bit_is_set(original, index);
        if allocate && set {
            return (Err(BitmapError::AlreadyAllocated), *original);
        }
        if !allocate && !set {
            return (Err(BitmapError::AlreadyFree), *original);
        }
        index += 1;
    }
    if end > readable {
        return (Err(BitmapError::IndexOutOfRange), *original);
    }

    let mut expected = *original;
    let mut index = u64::from(start_idx);
    while index < end {
        let byte_idx = (index / 8) as usize;
        let mask = 1u8 << (index % 8);
        if allocate {
            expected[byte_idx] |= mask;
        } else {
            expected[byte_idx] &= !mask;
        }
        index += 1;
    }
    (Ok(()), expected)
}

fn assert_bytes(actual: Storage, expected: Storage) {
    assert_eq!(actual[0], expected[0]);
    assert_eq!(actual[1], expected[1]);
}

/// **Every bitmap query on an arbitrary slice of up to two bytes and a declared capacity up to 17
/// blocks matches the independent bit view.** Reads outside the readable set are unreadable,
/// counts exclude missing bits, and the lowest single and contiguous free positions are exact.
#[kani::proof]
#[kani::unwind(19)]
#[kani::solver(cadical)]
fn block_bitmap_queries_match_readable_view() {
    let original: Storage = kani::any();
    let storage_len: usize = kani::any();
    kani::assume(storage_len <= original.len());
    let blocks_per_group: u32 = kani::any();
    kani::assume(blocks_per_group <= MAX_DECLARED_BLOCKS);
    let block_idx: u32 = kani::any();
    let count: u32 = kani::any();

    let mut storage = original;
    let bitmap = BlockBitmap::new(&mut storage[..storage_len], blocks_per_group);

    assert_eq!(
        bitmap.is_allocated(block_idx),
        expected_allocated(&original, storage_len, blocks_per_group, block_idx)
    );
    assert_eq!(
        bitmap.is_free(block_idx),
        expected_allocated(&original, storage_len, blocks_per_group, block_idx).map(|set| !set)
    );

    let first_free = expected_first_free(&original, storage_len, blocks_per_group);
    assert_eq!(bitmap.find_first_free(), first_free);
    assert_eq!(bitmap.find_contiguous_free(0), None);
    assert_eq!(bitmap.find_contiguous_free(1), first_free);

    let contiguous = bitmap.find_contiguous_free(count);
    assert_eq!(
        contiguous,
        expected_contiguous_free(&original, storage_len, blocks_per_group, count)
    );
    let free = expected_count_free(&original, storage_len, blocks_per_group);
    assert_eq!(bitmap.count_free(), free);
    assert_eq!(bitmap.count_allocated(), blocks_per_group - free);

    kani::cover!(count > 0 && contiguous.is_none(), "no_contiguous_solution");
}

/// **Single-block updates on an arbitrary bitmap of up to two bytes succeed only for a readable
/// bit in the expected state, change only that bit, and leave every byte unchanged on failure.**
/// The inverse operation restores the original bytes.
#[kani::proof]
#[kani::unwind(2)]
fn block_bitmap_single_updates_commit_or_leave_bytes() {
    let original: Storage = kani::any();
    let storage_len: usize = kani::any();
    kani::assume(storage_len <= original.len());
    let blocks_per_group: u32 = kani::any();
    kani::assume(blocks_per_group <= MAX_DECLARED_BLOCKS);
    let block_idx: u32 = kani::any();

    let mut storage = original;
    let result = {
        let mut bitmap = BlockBitmap::new(&mut storage[..storage_len], blocks_per_group);
        bitmap.allocate(block_idx)
    };
    let expected =
        expected_single_update(&original, storage_len, blocks_per_group, block_idx, true);
    assert_eq!(result, expected.0);
    assert_bytes(storage, expected.1);
    if result.is_ok() {
        let mut restored = storage;
        let mut bitmap = BlockBitmap::new(&mut restored[..storage_len], blocks_per_group);
        assert_eq!(bitmap.free(block_idx), Ok(()));
        assert_bytes(restored, original);
    }

    let mut storage = original;
    let result = {
        let mut bitmap = BlockBitmap::new(&mut storage[..storage_len], blocks_per_group);
        bitmap.free(block_idx)
    };
    let expected =
        expected_single_update(&original, storage_len, blocks_per_group, block_idx, false);
    assert_eq!(result, expected.0);
    assert_bytes(storage, expected.1);
    if result.is_ok() {
        let mut restored = storage;
        let mut bitmap = BlockBitmap::new(&mut restored[..storage_len], blocks_per_group);
        assert_eq!(bitmap.allocate(block_idx), Ok(()));
        assert_bytes(restored, original);
    }
}

/// **Batch updates on an arbitrary bitmap of up to two bytes and every u32 start and count commit
/// all requested bits or leave every byte unchanged.** The first error in address order wins, a
/// legal prefix followed by an unreadable index reports `IndexOutOfRange`, and inverse operations
/// restore the original bytes.
#[kani::proof]
#[kani::unwind(19)]
#[kani::solver(cadical)]
fn block_bitmap_batch_updates_commit_or_leave_bytes() {
    let original: Storage = kani::any();
    let storage_len: usize = kani::any();
    kani::assume(storage_len <= original.len());
    let blocks_per_group: u32 = kani::any();
    kani::assume(blocks_per_group <= MAX_DECLARED_BLOCKS);
    let start_idx: u32 = kani::any();
    let count: u32 = kani::any();
    let readable = readable_bits(storage_len, blocks_per_group);
    let end = u64::from(start_idx) + u64::from(count);

    let mut storage = original;
    let result = {
        let mut bitmap = BlockBitmap::new(&mut storage[..storage_len], blocks_per_group);
        bitmap.allocate_range(start_idx, count)
    };
    let expected = expected_batch_update(
        &original,
        storage_len,
        blocks_per_group,
        start_idx,
        count,
        true,
    );
    assert_eq!(result, expected.0);
    assert_bytes(storage, expected.1);
    kani::cover!(
        result.is_ok() && u64::from(start_idx) < 8 && end > 8,
        "cross_byte_success"
    );
    kani::cover!(
        result == Err(BitmapError::IndexOutOfRange)
            && u64::from(start_idx) < readable
            && end > readable,
        "out_of_range_after_prefix"
    );
    if result.is_ok() {
        let mut restored = storage;
        let mut bitmap = BlockBitmap::new(&mut restored[..storage_len], blocks_per_group);
        assert_eq!(bitmap.free_range(start_idx, count), Ok(()));
        assert_bytes(restored, original);
    }

    let mut storage = original;
    let free_result = {
        let mut bitmap = BlockBitmap::new(&mut storage[..storage_len], blocks_per_group);
        bitmap.free_range(start_idx, count)
    };
    let expected = expected_batch_update(
        &original,
        storage_len,
        blocks_per_group,
        start_idx,
        count,
        false,
    );
    assert_eq!(free_result, expected.0);
    assert_bytes(storage, expected.1);
    if free_result.is_ok() {
        let mut restored = storage;
        let mut bitmap = BlockBitmap::new(&mut restored[..storage_len], blocks_per_group);
        assert_eq!(bitmap.allocate_range(start_idx, count), Ok(()));
        assert_bytes(restored, original);
    }

    kani::cover!(
        free_result == Err(BitmapError::AlreadyFree)
            && end > readable
            && expected_allocated(&original, storage_len, blocks_per_group, start_idx)
                == Some(true),
        "conflict_before_out_of_range"
    );
}

/// **Requests at `u32::MAX` do not wrap.** Zero-length batch updates succeed without changing any
/// byte, and two-block updates at that start return `IndexOutOfRange` without changing any byte.
#[kani::proof]
#[kani::unwind(2)]
fn block_bitmap_u32_max_boundary_requests() {
    let original: Storage = kani::any();
    let storage_len: usize = kani::any();
    kani::assume(storage_len <= original.len());
    let blocks_per_group: u32 = kani::any();
    kani::assume(blocks_per_group <= MAX_DECLARED_BLOCKS);

    let mut storage = original;
    {
        let mut bitmap = BlockBitmap::new(&mut storage[..storage_len], blocks_per_group);
        assert_eq!(bitmap.allocate_range(u32::MAX, 0), Ok(()));
        assert_eq!(bitmap.free_range(u32::MAX, 0), Ok(()));
    }
    assert_bytes(storage, original);
    {
        let mut bitmap = BlockBitmap::new(&mut storage[..storage_len], blocks_per_group);
        assert_eq!(
            bitmap.allocate_range(u32::MAX, 2),
            Err(BitmapError::IndexOutOfRange)
        );
        assert_eq!(
            bitmap.free_range(u32::MAX, 2),
            Err(BitmapError::IndexOutOfRange)
        );
    }
    assert_bytes(storage, original);
}

/// **The block allocator's real scans choose the same lowest free positions as the independent
/// bitmap view, update only the selected bits, restore them on free, and leave bytes unchanged on
/// absent space, invalid zero counts or conflicts.**
#[kani::proof]
#[kani::unwind(19)]
#[kani::solver(cadical)]
fn block_allocator_scans_and_updates_bitmap() {
    let original: Storage = kani::any();
    let storage_len: usize = kani::any();
    kani::assume(storage_len <= original.len());
    let blocks_per_group: u32 = kani::any();
    kani::assume(blocks_per_group <= MAX_DECLARED_BLOCKS);
    let count: u32 = kani::any();
    let free_start: u32 = kani::any();

    let superblock = Ext4Superblock {
        s_blocks_per_group: blocks_per_group,
        s_first_data_block: 0,
        ..Default::default()
    };
    let allocator = BlockAllocator::new(&superblock);
    let group = BGIndex::new(0);

    let expected_start = expected_contiguous_free(&original, storage_len, blocks_per_group, count);
    let mut storage = original;
    let result = allocator.alloc_contiguous_blocks(&mut storage[..storage_len], group, count);
    kani::cover!(
        result.is_ok() && expected_start.is_some_and(|start| start < 8 && count > 8 - start),
        "allocator_cross_byte_allocation"
    );
    kani::cover!(
        count > 0 && expected_start.is_none(),
        "allocator_no_solution"
    );
    kani::cover!(count == 0, "allocator_zero_count_rejected");
    match result {
        Ok(alloc) => {
            let start = expected_start.expect("successful allocation has a free run");
            assert!(count != 0);
            assert_eq!(alloc.group_idx, group);
            assert_eq!(alloc.block_in_group, RelativeBN::new(start));
            assert_eq!(alloc.global_block, AbsoluteBN::new(u64::from(start)));
            let expected =
                expected_batch_update(&original, storage_len, blocks_per_group, start, count, true);
            assert_eq!(expected.0, Ok(()));
            assert_bytes(storage, expected.1);

            let mut restored = storage;
            let free_result =
                allocator.free_blocks(&mut restored[..storage_len], alloc.block_in_group, count);
            assert!(free_result.is_ok());
            assert_bytes(restored, original);
        }
        Err(error) => {
            if count == 0 {
                assert_eq!(error.kind(), Ext4ErrorKind::InvalidInput);
            } else {
                assert!(expected_start.is_none());
                assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
            }
            assert_bytes(storage, original);
        }
    }

    let reported_free: bool = kani::any();
    let desc = Ext4GroupDesc {
        bg_free_blocks_count_lo: u16::from(reported_free),
        ..Default::default()
    };
    let expected_first = expected_first_free(&original, storage_len, blocks_per_group);
    let mut storage = original;
    let result = allocator.alloc_block_in_group(&mut storage[..storage_len], group, &desc);
    if !reported_free {
        let error = result.expect_err("zero reported blocks cannot allocate");
        assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
        assert_bytes(storage, original);
    } else {
        match result {
            Ok(alloc) => {
                let start = expected_first.expect("successful allocation has a free block");
                assert_eq!(alloc.group_idx, group);
                assert_eq!(alloc.block_in_group, RelativeBN::new(start));
                assert_eq!(alloc.global_block, AbsoluteBN::new(u64::from(start)));
                let expected =
                    expected_single_update(&original, storage_len, blocks_per_group, start, true);
                assert_eq!(expected.0, Ok(()));
                assert_bytes(storage, expected.1);

                let mut restored = storage;
                let free_result =
                    allocator.free_block(&mut restored[..storage_len], alloc.block_in_group);
                assert!(free_result.is_ok());
                assert_bytes(restored, original);
            }
            Err(error) => {
                assert!(expected_first.is_none());
                assert_eq!(error.kind(), Ext4ErrorKind::NoSpace);
                assert_bytes(storage, original);
            }
        }
    }

    let mut storage = original;
    let result = allocator.free_blocks(
        &mut storage[..storage_len],
        RelativeBN::new(free_start),
        count,
    );
    let expected = expected_batch_update(
        &original,
        storage_len,
        blocks_per_group,
        free_start,
        count,
        false,
    );
    match (result, expected.0) {
        (Ok(()), Ok(())) => assert_bytes(storage, expected.1),
        (Err(error), Err(bitmap_error)) => {
            let expected_kind = match bitmap_error {
                BitmapError::IndexOutOfRange => Ext4ErrorKind::InvalidInput,
                BitmapError::AlreadyAllocated => Ext4ErrorKind::AlreadyExists,
                BitmapError::AlreadyFree => Ext4ErrorKind::NotFound,
            };
            assert_eq!(error.kind(), expected_kind);
            assert_bytes(storage, original);
        }
        (Ok(()), Err(_)) => panic!("free_blocks accepted a rejected request"),
        (Err(_), Ok(())) => panic!("free_blocks rejected a valid request"),
    }
}
