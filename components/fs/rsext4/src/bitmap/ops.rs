//! Shared production bitmap operations on raw storage slices.

#[cfg(feature = "verus")]
use vstd::prelude::*;

use super::BitmapError;

/// Returns the number of readable bits in `data` for the declared capacity.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires
            data@.len() <= 2,
            blocks_per_group <= 17,
        ensures
            ret as int == super::verification::readable_bits(
                data@.len() as int,
                blocks_per_group,
            )
    )
)]
pub(crate) fn readable_bits_for(data: &[u8], blocks_per_group: u32) -> u64 {
    u64::from(blocks_per_group).min((data.len() as u64).saturating_mul(8))
}

/// Returns whether a bit is set, or `None` when the index is unreadable.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires
            data@.len() <= 2,
            blocks_per_group <= 17,
        ensures
            #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
            super::verification::expected_allocated_ensures(
                data@,
                blocks_per_group,
                block_idx,
                ret,
            )
    )
)]
pub(crate) fn is_allocated_bitmap(
    data: &[u8],
    blocks_per_group: u32,
    block_idx: u32,
) -> Option<bool> {
    if block_idx >= blocks_per_group {
        #[cfg(verus_only)]
        proof! {
            assert(super::verification::readable_bits(
                data@.len() as int,
                blocks_per_group,
            ) <= blocks_per_group as int);
            assert(!((block_idx as int) < super::verification::readable_bits(
                data@.len() as int,
                blocks_per_group,
            )));
        }
        return None;
    }

    let byte_idx = (block_idx / 8) as usize;
    let bit_idx = (block_idx % 8) as u8;

    if byte_idx >= data.len() {
        #[cfg(verus_only)]
        proof! {
            assert(byte_idx as int == block_idx as int / 8);
            assert(block_idx as int >= data@.len() as int * 8);
            assert(super::verification::readable_bits(
                data@.len() as int,
                blocks_per_group,
            ) <= data@.len() as int * 8);
            assert(!((block_idx as int) < super::verification::readable_bits(
                data@.len() as int,
                blocks_per_group,
            )));
        }
        return None;
    }

    #[cfg(verus_only)]
    proof! {
        assert(byte_idx as int == block_idx as int / 8);
        assert((byte_idx as int) < data@.len() as int);
        assert(bit_idx as int == block_idx as int % 8);
        assert((block_idx as int) < blocks_per_group as int);
        assert((block_idx as int) < data@.len() as int * 8);
        assert((block_idx as int) < super::verification::readable_bits(
            data@.len() as int,
            blocks_per_group,
        ));
        assert((1u8 << bit_idx) == (1u8 << ((block_idx as int % 8) as u8)));
    }
    Some((data[byte_idx] & (1 << bit_idx)) != 0)
}

/// Returns the lowest free readable bit.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires
            data@.len() <= 2,
            blocks_per_group <= 17,
        ensures
            #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
            super::verification::first_free_is(
                data@,
                super::verification::readable_bits(
                    data@.len() as int,
                    blocks_per_group,
                ),
                ret,
            )
    )
)]
pub(crate) fn find_first_free_bitmap(data: &[u8], blocks_per_group: u32) -> Option<u32> {
    let mut block_idx = 0u32;
    #[cfg_attr(
        all(feature = "verus", verus_only),
        verus_spec(
            invariant
                block_idx <= blocks_per_group,
                data@.len() <= 2,
                blocks_per_group <= 17,
                forall|j: int| {
                    &&& 0 <= j
                    &&& j < block_idx as int
                    &&& j < super::verification::readable_bits(
                        data@.len() as int,
                        blocks_per_group,
                    )
                } ==> super::verification::bit_at(data@, j),
            decreases blocks_per_group - block_idx
        )
    )]
    while block_idx < blocks_per_group {
        let allocated = is_allocated_bitmap(data, blocks_per_group, block_idx);
        if allocated == Some(false) {
            #[cfg(verus_only)]
            proof! {
                assert(allocated == super::verification::expected_allocated(
                    data@,
                    blocks_per_group,
                    block_idx,
                ));
                assert((block_idx as int) < super::verification::readable_bits(
                    data@.len() as int,
                    blocks_per_group,
                ));
                assert(!super::verification::bit_at(data@, block_idx as int));
                assert forall|j: int| 0 <= j && j < block_idx as int implies
                    super::verification::bit_at(data@, j) by {
                }
            }
            return Some(block_idx);
        }
        #[cfg(verus_only)]
        proof! {
            assert(block_idx < u32::MAX);
        }
        block_idx += 1;
    }
    #[cfg(verus_only)]
    proof! {
        let limit = super::verification::readable_bits(
            data@.len() as int,
            blocks_per_group,
        );
        assert forall|j: int| 0 <= j && j < limit implies
            super::verification::bit_at(data@, j) by {
            assert(j < block_idx as int);
            assert(j < blocks_per_group as int);
        }
    }
    None
}

/// Returns the lowest contiguous free range.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires
            data@.len() <= 2,
            blocks_per_group <= 17,
        ensures
            #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
            super::verification::contiguous_free_is(
                data@,
                super::verification::readable_bits(
                    data@.len() as int,
                    blocks_per_group,
                ),
                count,
                ret,
            )
    )
)]
pub(crate) fn find_contiguous_free_bitmap(
    data: &[u8],
    blocks_per_group: u32,
    count: u32,
) -> Option<u32> {
    if count == 0 {
        return None;
    }

    let readable = readable_bits_for(data, blocks_per_group);
    #[cfg(verus_only)]
    proof! {
        assert(0 <= (readable as int) && (readable as int) <= data@.len() as int * 8);
        assert(readable as int == super::verification::readable_bits(
            data@.len() as int,
            blocks_per_group,
        ));
        assert(readable <= 16u64);
        super::verification::lemma_scan_run_correct(
            data@,
            readable as int,
            count,
        );
    }
    let mut block_idx = 0u32;
    let mut consecutive = 0u32;
    let mut start_idx = 0u32;
    #[cfg_attr(
        all(feature = "verus", verus_only),
        verus_spec(
            invariant
                block_idx as u64 <= readable,
                readable <= 16u64,
                readable as int == super::verification::readable_bits(
                    data@.len() as int,
                    blocks_per_group,
                ),
                data@.len() <= 2,
                blocks_per_group <= 17,
                count > 0,
                super::verification::run_state_ok(
                    data@,
                    block_idx as int,
                    consecutive as int,
                    start_idx as int,
                    count,
                ),
                super::verification::scan_run(
                    data@,
                    readable as int,
                    count,
                    0,
                    0,
                    0,
                ) == super::verification::scan_run(
                    data@,
                    readable as int,
                    count,
                    block_idx as int,
                    consecutive as int,
                    start_idx as int,
                ),
            decreases readable - block_idx as u64
        )
    )]
    while (block_idx as u64) < readable {
        let allocated = is_allocated_bitmap(data, blocks_per_group, block_idx);
        let free = match allocated {
            Some(true) => Some(false),
            Some(false) => Some(true),
            None => None,
        };
        #[cfg(verus_only)]
        proof! {
            assert((block_idx as int) < readable as int);
            assert((block_idx as int) < data@.len() as int * 8);
            assert(free == super::verification::expected_free(
                data@,
                blocks_per_group,
                block_idx,
            ));
            assert(free == Some(!super::verification::bit_at(data@, block_idx as int)));
        }
        if free == Some(true) {
            #[cfg(verus_only)]
            proof! {
                assert(!super::verification::bit_at(data@, block_idx as int));
                assert(consecutive < u32::MAX);
                super::verification::lemma_run_state_step_free(
                    data@,
                    block_idx as int,
                    consecutive as int,
                    start_idx as int,
                    count,
                );
                assert(super::verification::scan_run(
                    data@,
                    readable as int,
                    count,
                    block_idx as int,
                    consecutive as int,
                    start_idx as int,
                ) == if consecutive as int + 1 == count as int {
                    Some(if consecutive == 0 {
                        block_idx as int
                    } else {
                        start_idx as int
                    })
                } else {
                    super::verification::scan_run(
                        data@,
                        readable as int,
                        count,
                        block_idx as int + 1,
                        consecutive as int + 1,
                        if consecutive == 0 {
                            block_idx as int
                        } else {
                            start_idx as int
                        },
                    )
                });
            }
            if consecutive == 0 {
                start_idx = block_idx;
            }
            consecutive += 1;
            if consecutive == count {
                #[cfg(verus_only)]
                proof! {
                    assert(super::verification::scan_run(
                        data@,
                        readable as int,
                        count,
                        0,
                        0,
                        0,
                    ) == Some(start_idx as int));
                    assert(super::verification::scan_run_result(
                        data@,
                        readable as int,
                        count,
                    ) == Some(start_idx));
                    super::verification::lemma_scan_run_correct(
                        data@,
                        readable as int,
                        count,
                    );
                    assert(super::verification::contiguous_free_is(
                        data@,
                        readable as int,
                        count,
                        Some(start_idx),
                    ));
                }
                return Some(start_idx);
            }
        } else {
            #[cfg(verus_only)]
            proof! {
                assert(free == Some(false));
                assert(super::verification::bit_at(data@, block_idx as int));
                super::verification::lemma_run_state_step_allocated(
                    data@,
                    block_idx as int,
                    consecutive as int,
                    start_idx as int,
                    count,
                );
                assert(super::verification::scan_run(
                    data@,
                    readable as int,
                    count,
                    block_idx as int,
                    consecutive as int,
                    start_idx as int,
                ) == super::verification::scan_run(
                    data@,
                    readable as int,
                    count,
                    block_idx as int + 1,
                    0,
                    start_idx as int,
                ));
            }
            consecutive = 0;
        }
        #[cfg(verus_only)]
        proof! {
            assert(block_idx < u32::MAX);
        }
        block_idx += 1;
    }
    #[cfg(verus_only)]
    proof! {
        assert(block_idx as u64 == readable);
        assert(super::verification::scan_run(
            data@,
            readable as int,
            count,
            0,
            0,
            0,
        ) is None);
        assert(super::verification::scan_run_result(
            data@,
            readable as int,
            count,
        ) is None);
        super::verification::lemma_scan_run_correct(
            data@,
            readable as int,
            count,
        );
        assert(super::verification::contiguous_free_is(
            data@,
            readable as int,
            count,
            None,
        ));
    }
    None
}

/// Marks one block allocated in raw bitmap storage.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires
            old(data)@.len() <= 2,
            blocks_per_group <= 17,
        ensures
            #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
            super::verification::single_update_ensures(
                old(data)@,
                blocks_per_group,
                block_idx,
                true,
                ret,
                final(data)@,
            )
    )
)]
pub(crate) fn allocate_bitmap(
    data: &mut [u8],
    blocks_per_group: u32,
    block_idx: u32,
) -> Result<(), BitmapError> {
    if block_idx >= blocks_per_group {
        return Err(BitmapError::IndexOutOfRange);
    }

    let byte_idx = (block_idx / 8) as usize;
    let bit_idx = (block_idx % 8) as u8;

    if byte_idx >= data.len() {
        return Err(BitmapError::IndexOutOfRange);
    }

    if (data[byte_idx] & (1 << bit_idx)) != 0 {
        return Err(BitmapError::AlreadyAllocated);
    }

    #[cfg(verus_only)]
    proof! {
        assert((block_idx as int) < super::verification::readable_bits(
            old(data)@.len() as int,
            blocks_per_group,
        ));
        assert(byte_idx as int == block_idx as int / 8);
        assert(bit_idx as int == block_idx as int % 8);
    }
    data[byte_idx] |= 1 << bit_idx;
    #[cfg(verus_only)]
    proof! {
        assert(final(data)@ == super::verification::bitmap_with_bit(
            old(data)@,
            block_idx as int,
            true,
        ));
    }
    Ok(())
}

/// Marks one block free in raw bitmap storage.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires
            old(data)@.len() <= 2,
            blocks_per_group <= 17,
        ensures
            #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
            super::verification::single_update_ensures(
                old(data)@,
                blocks_per_group,
                block_idx,
                false,
                ret,
                final(data)@,
            )
    )
)]
pub(crate) fn free_bitmap(
    data: &mut [u8],
    blocks_per_group: u32,
    block_idx: u32,
) -> Result<(), BitmapError> {
    if block_idx >= blocks_per_group {
        return Err(BitmapError::IndexOutOfRange);
    }

    let byte_idx = (block_idx / 8) as usize;
    let bit_idx = (block_idx % 8) as u8;

    if byte_idx >= data.len() {
        return Err(BitmapError::IndexOutOfRange);
    }

    if (data[byte_idx] & (1 << bit_idx)) == 0 {
        return Err(BitmapError::AlreadyFree);
    }

    #[cfg(verus_only)]
    proof! {
        assert((block_idx as int) < super::verification::readable_bits(
            old(data)@.len() as int,
            blocks_per_group,
        ));
        assert(byte_idx as int == block_idx as int / 8);
        assert(bit_idx as int == block_idx as int % 8);
    }
    data[byte_idx] &= !(1 << bit_idx);
    #[cfg(verus_only)]
    proof! {
        assert(final(data)@ == super::verification::bitmap_with_bit(
            old(data)@,
            block_idx as int,
            false,
        ));
    }
    Ok(())
}

/// Marks a contiguous range allocated in raw bitmap storage.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires
            old(data)@.len() <= 2,
            blocks_per_group <= 17,
        ensures
            #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
            super::verification::batch_update_ensures(
                old(data)@,
                blocks_per_group,
                start_idx,
                count,
                true,
                ret,
                final(data)@,
            )
    )
)]
pub(crate) fn allocate_range_bitmap(
    data: &mut [u8],
    blocks_per_group: u32,
    start_idx: u32,
    count: u32,
) -> Result<(), BitmapError> {
    if count == 0 {
        return Ok(());
    }

    let start_u64 = u64::from(start_idx);
    let end = u64::from(start_idx) + u64::from(count);
    let readable = readable_bits_for(data, blocks_per_group);
    let scan_end = end.min(readable);
    let mut cursor = start_u64;
    #[cfg_attr(
        all(feature = "verus", verus_only),
        verus_spec(
            invariant
                start_u64 as int == start_idx as int,
                end as int == start_idx as int + count as int,
                readable as int == super::verification::readable_bits(
                    data@.len() as int,
                    blocks_per_group,
                ),
                scan_end as int == if end < readable {
                    end as int
                } else {
                    readable as int
                },
                readable <= 16u64,
                data@.len() <= 2,
                blocks_per_group <= 17,
                data@ == old(data)@,
                cursor as int >= start_idx as int,
                cursor as int <= end as int,
                (cursor as int) <= scan_end as int || cursor as int == start_idx as int,
                super::verification::no_conflict_before(
                    old(data)@,
                    start_idx as int,
                    cursor as int,
                    true,
                ),
            decreases if cursor < scan_end {
                (scan_end - cursor) as nat
            } else {
                0nat
            }
        )
    )]
    while cursor < scan_end {
        let block_idx = cursor as u32;
        let allocated = is_allocated_bitmap(data, blocks_per_group, block_idx);
        #[cfg(verus_only)]
        proof! {
            assert(cursor < readable);
            assert(cursor <= 16u64);
            assert(cursor <= u32::MAX);
            assert(block_idx as int == cursor as int);
            assert(allocated == super::verification::expected_allocated(
                data@,
                blocks_per_group,
                block_idx,
            ));
            assert((block_idx as int) < super::verification::readable_bits(
                data@.len() as int,
                blocks_per_group,
            ));
            assert(super::verification::expected_allocated(
                data@,
                blocks_per_group,
                block_idx,
            ) == Some(super::verification::bit_at(data@, block_idx as int)));
        }
        if allocated == Some(true) {
            #[cfg(verus_only)]
            proof! {
                assert(super::verification::conflict_at(
                    old(data)@,
                    cursor as int,
                    true,
                ));
                super::verification::lemma_first_conflict_found(
                    old(data)@,
                    start_idx as int,
                    (scan_end as int - start_idx as int) as nat,
                    cursor as int,
                    true,
                );
            }
            return Err(BitmapError::AlreadyAllocated);
        }
        cursor += 1;
        #[cfg(verus_only)]
        proof! {
            assert(super::verification::no_conflict_before(
                old(data)@,
                start_idx as int,
                cursor as int,
                true,
            ));
        }
    }
    #[cfg(verus_only)]
    proof! {
        let base = old(data)@;
        let start_i = start_idx as int;
        let scan_i = scan_end as int;
        if start_i < scan_i {
            assert(cursor as int == scan_i);
            assert forall|j: int| start_i <= j && j < scan_i implies
                !super::verification::conflict_at(base, j, true) by {
                assert(j < cursor as int);
            }
            super::verification::lemma_first_conflict_none(
                base,
                start_i,
                (scan_i - start_i) as nat,
                true,
            );
        }
        assert(super::verification::first_conflict(
            base,
            start_i,
            scan_i,
            true,
        ) is None);
    }
    if end > readable {
        return Err(BitmapError::IndexOutOfRange);
    }

    let mut cursor = start_u64;
    #[cfg_attr(
        all(feature = "verus", verus_only),
        verus_spec(
            invariant
                start_u64 as int == start_idx as int,
                end as int == start_idx as int + count as int,
                readable as int == super::verification::readable_bits(
                    data@.len() as int,
                    blocks_per_group,
                ),
                end <= readable,
                (readable as int) <= data@.len() as int * 8,
                data@.len() == old(data)@.len(),
                data@.len() <= 2,
                blocks_per_group <= 17,
                cursor as int >= start_idx as int,
                (cursor as int) <= end as int,
                (cursor as int) - start_idx as int == (cursor - start_u64) as int,
                data@ == super::verification::set_range_bits(
                    old(data)@,
                    start_idx as int,
                    (cursor - start_u64) as int,
                    true,
                ),
            decreases end - cursor
        )
    )]
    while cursor < end {
        let byte_idx = (cursor / 8) as usize;
        let bit_idx = (cursor % 8) as u8;
        #[cfg(verus_only)]
        proof! {
            assert(cursor < end);
            assert(end <= readable);
            assert((readable as int) <= data@.len() as int * 8);
            assert((cursor as int) < data@.len() as int * 8);
            assert(byte_idx as int == cursor as int / 8);
            assert((byte_idx as int) < data@.len() as int);
            assert(bit_idx as int == cursor as int % 8);
        }
        data[byte_idx] |= 1 << bit_idx;
        #[cfg(verus_only)]
        proof! {
            let processed: int = (cursor - start_u64) as int;
            assert(processed == cursor as int - start_idx as int);
            assert(processed >= 0);
            assert(start_idx as int + processed == cursor as int);
            assert(data@.len() == old(data)@.len());
            assert(start_idx as int + processed + 1 <= data@.len() as int * 8);
            assert(start_idx as int + processed + 1 <= old(data)@.len() as int * 8);
            assert(data@ == super::verification::bitmap_with_bit(
                super::verification::set_range_bits(
                    old(data)@,
                    start_idx as int,
                    processed,
                    true,
                ),
                cursor as int,
                true,
            ));
            super::verification::lemma_set_range_step(
                old(data)@,
                start_idx as int,
                processed,
                true,
            );
            assert(data@ == super::verification::set_range_bits(
                old(data)@,
                start_idx as int,
                processed + 1,
                true,
            ));
        }
        cursor += 1;
    }
    #[cfg(verus_only)]
    proof! {
        assert(cursor == end);
        assert(final(data)@ == super::verification::set_range_bits(
            old(data)@,
            start_idx as int,
            count as int,
            true,
        ));
    }
    Ok(())
}

/// Marks a contiguous range free in raw bitmap storage.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires
            old(data)@.len() <= 2,
            blocks_per_group <= 17,
        ensures
            #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
            super::verification::batch_update_ensures(
                old(data)@,
                blocks_per_group,
                start_idx,
                count,
                false,
                ret,
                final(data)@,
            )
    )
)]
pub(crate) fn free_range_bitmap(
    data: &mut [u8],
    blocks_per_group: u32,
    start_idx: u32,
    count: u32,
) -> Result<(), BitmapError> {
    if count == 0 {
        return Ok(());
    }

    let start_u64 = u64::from(start_idx);
    let end = u64::from(start_idx) + u64::from(count);
    let readable = readable_bits_for(data, blocks_per_group);
    let scan_end = end.min(readable);
    let mut cursor = start_u64;
    #[cfg_attr(
        all(feature = "verus", verus_only),
        verus_spec(
            invariant
                start_u64 as int == start_idx as int,
                end as int == start_idx as int + count as int,
                readable as int == super::verification::readable_bits(
                    data@.len() as int,
                    blocks_per_group,
                ),
                scan_end as int == if end < readable {
                    end as int
                } else {
                    readable as int
                },
                readable <= 16u64,
                data@.len() <= 2,
                blocks_per_group <= 17,
                data@ == old(data)@,
                cursor as int >= start_idx as int,
                cursor as int <= end as int,
                (cursor as int) <= scan_end as int || cursor as int == start_idx as int,
                super::verification::no_conflict_before(
                    old(data)@,
                    start_idx as int,
                    cursor as int,
                    false,
                ),
            decreases if cursor < scan_end {
                (scan_end - cursor) as nat
            } else {
                0nat
            }
        )
    )]
    while cursor < scan_end {
        let block_idx = cursor as u32;
        let allocated = is_allocated_bitmap(data, blocks_per_group, block_idx);
        #[cfg(verus_only)]
        proof! {
            assert(cursor < readable);
            assert(cursor <= 16u64);
            assert(cursor <= u32::MAX);
            assert(block_idx as int == cursor as int);
            assert(allocated == super::verification::expected_allocated(
                data@,
                blocks_per_group,
                block_idx,
            ));
            assert((block_idx as int) < super::verification::readable_bits(
                data@.len() as int,
                blocks_per_group,
            ));
            assert(super::verification::expected_allocated(
                data@,
                blocks_per_group,
                block_idx,
            ) == Some(super::verification::bit_at(data@, block_idx as int)));
        }
        if allocated == Some(false) {
            #[cfg(verus_only)]
            proof! {
                assert(super::verification::conflict_at(
                    old(data)@,
                    cursor as int,
                    false,
                ));
                super::verification::lemma_first_conflict_found(
                    old(data)@,
                    start_idx as int,
                    (scan_end as int - start_idx as int) as nat,
                    cursor as int,
                    false,
                );
            }
            return Err(BitmapError::AlreadyFree);
        }
        cursor += 1;
        #[cfg(verus_only)]
        proof! {
            assert(super::verification::no_conflict_before(
                old(data)@,
                start_idx as int,
                cursor as int,
                false,
            ));
        }
    }
    #[cfg(verus_only)]
    proof! {
        let base = old(data)@;
        let start_i = start_idx as int;
        let scan_i = scan_end as int;
        if start_i < scan_i {
            assert(cursor as int == scan_i);
            assert forall|j: int| start_i <= j && j < scan_i implies
                !super::verification::conflict_at(base, j, false) by {
                assert(j < cursor as int);
            }
            super::verification::lemma_first_conflict_none(
                base,
                start_i,
                (scan_i - start_i) as nat,
                false,
            );
        }
        assert(super::verification::first_conflict(
            base,
            start_i,
            scan_i,
            false,
        ) is None);
    }
    if end > readable {
        return Err(BitmapError::IndexOutOfRange);
    }

    let mut cursor = start_u64;
    #[cfg_attr(
        all(feature = "verus", verus_only),
        verus_spec(
            invariant
                start_u64 as int == start_idx as int,
                end as int == start_idx as int + count as int,
                readable as int == super::verification::readable_bits(
                    data@.len() as int,
                    blocks_per_group,
                ),
                end <= readable,
                (readable as int) <= data@.len() as int * 8,
                data@.len() == old(data)@.len(),
                data@.len() <= 2,
                blocks_per_group <= 17,
                cursor as int >= start_idx as int,
                (cursor as int) <= end as int,
                (cursor as int) - start_idx as int == (cursor - start_u64) as int,
                data@ == super::verification::set_range_bits(
                    old(data)@,
                    start_idx as int,
                    (cursor - start_u64) as int,
                    false,
                ),
            decreases end - cursor
        )
    )]
    while cursor < end {
        let byte_idx = (cursor / 8) as usize;
        let bit_idx = (cursor % 8) as u8;
        #[cfg(verus_only)]
        proof! {
            assert(cursor < end);
            assert(end <= readable);
            assert((readable as int) <= data@.len() as int * 8);
            assert((cursor as int) < data@.len() as int * 8);
            assert(byte_idx as int == cursor as int / 8);
            assert((byte_idx as int) < data@.len() as int);
            assert(bit_idx as int == cursor as int % 8);
        }
        data[byte_idx] &= !(1 << bit_idx);
        #[cfg(verus_only)]
        proof! {
            let processed: int = (cursor - start_u64) as int;
            assert(processed == cursor as int - start_idx as int);
            assert(processed >= 0);
            assert(start_idx as int + processed == cursor as int);
            assert(data@.len() == old(data)@.len());
            assert(start_idx as int + processed + 1 <= data@.len() as int * 8);
            assert(start_idx as int + processed + 1 <= old(data)@.len() as int * 8);
            assert(data@ == super::verification::bitmap_with_bit(
                super::verification::set_range_bits(
                    old(data)@,
                    start_idx as int,
                    processed,
                    false,
                ),
                cursor as int,
                false,
            ));
            super::verification::lemma_set_range_step(
                old(data)@,
                start_idx as int,
                processed,
                false,
            );
            assert(data@ == super::verification::set_range_bits(
                old(data)@,
                start_idx as int,
                processed + 1,
                false,
            ));
        }
        cursor += 1;
    }
    #[cfg(verus_only)]
    proof! {
        assert(cursor == end);
        assert(final(data)@ == super::verification::set_range_bits(
            old(data)@,
            start_idx as int,
            count as int,
            false,
        ));
    }
    Ok(())
}
