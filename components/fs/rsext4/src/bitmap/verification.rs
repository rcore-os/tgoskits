//! Verus specifications and proof entries for block bitmap operations.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::BitmapError;

verus! {

/// Number of readable block bits: the declared capacity limited by stored bytes.
pub open spec fn readable_bits(data_len: int, blocks_per_group: u32) -> int {
    if data_len * 8 < blocks_per_group as int {
        data_len * 8
    } else {
        blocks_per_group as int
    }
}

/// Whether the bit at `idx` is set in `data`; positions outside storage are unreadable.
pub open spec fn bit_at(data: Seq<u8>, idx: int) -> bool {
    if 0 <= idx && idx < data.len() * 8 {
        (data[idx / 8] & (1u8 << ((idx % 8) as u8))) != 0
    } else {
        false
    }
}

/// Result of marking or clearing exactly one readable bit.
pub open spec fn bitmap_with_bit(data: Seq<u8>, idx: int, allocate: bool) -> Seq<u8> {
    if 0 <= idx && idx < data.len() * 8 {
        let byte_idx = idx / 8;
        let bit = 1u8 << ((idx % 8) as u8);
        let old = data[byte_idx];
        let new_byte = if allocate { old | bit } else { old & !bit };
        data.update(byte_idx, new_byte)
    } else {
        data
    }
}

/// Marks or clears `count` readable bits starting at `start`, processing in index order.
pub open spec fn set_range_bits(
    data: Seq<u8>,
    start: int,
    count: int,
    allocate: bool,
) -> Seq<u8>
    decreases count
{
    if count <= 0 || start < 0 || start + count > data.len() * 8 {
        data
    } else {
        bitmap_with_bit(
            set_range_bits(data, start, count - 1, allocate),
            start + count - 1,
            allocate,
        )
    }
}

/// Applies a bit mask update to one byte.
pub open spec fn apply_byte_mask(value: u8, mask: u8, set: bool) -> u8 {
    if set {
        value | mask
    } else {
        value & !mask
    }
}

/// Distinct in-byte bit positions produce disjoint masks.
pub proof fn lemma_bit_mask_disjoint(left_shift: u8, right_shift: u8)
    requires
        left_shift < 8,
        right_shift < 8,
        left_shift != right_shift,
    ensures
        ((1u8 << left_shift) & (1u8 << right_shift)) == 0,
{
    assert(
        left_shift < 8u8 && right_shift < 8u8 && left_shift != right_shift
            ==> (((1u8 << left_shift) & (1u8 << right_shift)) == 0u8)
    ) by (bit_vector);
}

/// Byte mask updates to disjoint bits commute.
pub proof fn lemma_byte_mask_commute(
    old: u8,
    left_mask: u8,
    right_mask: u8,
    left_set: bool,
    right_set: bool,
)
    requires
        (left_mask & right_mask) == 0,
    ensures
        apply_byte_mask(
            apply_byte_mask(old, left_mask, left_set),
            right_mask,
            right_set,
        ) == apply_byte_mask(
            apply_byte_mask(old, right_mask, right_set),
            left_mask,
            left_set,
        ),
{
    if left_set {
        if right_set {
            assert(((old | left_mask) | right_mask) == ((old | right_mask) | left_mask))
                by (bit_vector);
        } else {
            assert(
                ((left_mask & right_mask) == 0)
                    ==> (((old | left_mask) & !right_mask)
                        == ((old & !right_mask) | left_mask))
            ) by (bit_vector);
            assert(((old | left_mask) & !right_mask) == ((old & !right_mask) | left_mask));
        }
    } else {
        if right_set {
            assert(
                ((left_mask & right_mask) == 0)
                    ==> (((old & !left_mask) | right_mask)
                        == ((old | right_mask) & !left_mask))
            ) by (bit_vector);
            assert(((old & !left_mask) | right_mask) == ((old | right_mask) & !left_mask));
        } else {
            assert(
                ((old & !left_mask) & !right_mask)
                    == ((old & !right_mask) & !left_mask)
            ) by (bit_vector);
        }
    }
}

/// Updating one readable bit sets its state to `allocate`.
pub proof fn lemma_bitmap_with_bit_same_bit(
    data: Seq<u8>,
    idx: int,
    allocate: bool,
)
    requires
        0 <= idx < data.len() * 8,
    ensures
        bit_at(bitmap_with_bit(data, idx, allocate), idx) == allocate,
{
    let byte_idx = idx / 8;
    let shift = (idx % 8) as u8;
    let old = data[byte_idx];
    let mask = 1u8 << shift;
    assert(bitmap_with_bit(data, idx, allocate)[byte_idx] == apply_byte_mask(old, mask, allocate));
    assert(shift < 8);
    if allocate {
        assert(
            (shift < 8u8)
                ==> (((old | (1u8 << shift)) & (1u8 << shift)) != 0)
        ) by (bit_vector);
        assert(((old | (1u8 << shift)) & (1u8 << shift)) != 0);
    } else {
        assert(
            (shift < 8u8)
                ==> (((old & !(1u8 << shift)) & (1u8 << shift)) == 0)
        ) by (bit_vector);
        assert(((old & !(1u8 << shift)) & (1u8 << shift)) == 0);
    }
}

/// Updating one readable bit leaves every other readable bit unchanged.
pub proof fn lemma_bitmap_with_bit_other_bit(
    data: Seq<u8>,
    idx: int,
    other: int,
    allocate: bool,
)
    requires
        0 <= idx < data.len() * 8,
        0 <= other < data.len() * 8,
        idx != other,
    ensures
        bit_at(bitmap_with_bit(data, idx, allocate), other) == bit_at(data, other),
{
    let byte_idx = idx / 8;
    let other_byte = other / 8;
    if byte_idx != other_byte {
        assert(bitmap_with_bit(data, idx, allocate)[other_byte] == data[other_byte]);
    } else {
        let left_shift = (idx % 8) as u8;
        let right_shift = (other % 8) as u8;
        let old = data[byte_idx];
        let left_mask = 1u8 << left_shift;
        let right_mask = 1u8 << right_shift;
        assert(left_shift < 8 && right_shift < 8 && left_shift != right_shift);
        lemma_bit_mask_disjoint(left_shift, right_shift);
        assert((left_mask & right_mask) == 0);
        if allocate {
            assert(
                ((left_mask & right_mask) == 0)
                    ==> (((old | left_mask) & right_mask) == (old & right_mask))
            ) by (bit_vector);
            assert(((old | left_mask) & right_mask) == (old & right_mask));
        } else {
            assert(
                ((left_mask & right_mask) == 0)
                    ==> (((old & !left_mask) & right_mask) == (old & right_mask))
            ) by (bit_vector);
            assert(((old & !left_mask) & right_mask) == (old & right_mask));
        }
    }
}

/// Single-bit updates at distinct readable positions commute.
pub proof fn lemma_bitmap_with_bit_commute(
    data: Seq<u8>,
    left: int,
    right: int,
    left_allocate: bool,
    right_allocate: bool,
)
    requires
        0 <= left < data.len() * 8,
        0 <= right < data.len() * 8,
        left != right,
    ensures
        bitmap_with_bit(
            bitmap_with_bit(data, left, left_allocate),
            right,
            right_allocate,
        ) == bitmap_with_bit(
            bitmap_with_bit(data, right, right_allocate),
            left,
            left_allocate,
        ),
{
    let left_byte = left / 8;
    let right_byte = right / 8;
    let left_mask = 1u8 << ((left % 8) as u8);
    let right_mask = 1u8 << ((right % 8) as u8);
    let mid_left = bitmap_with_bit(data, left, left_allocate);
    let mid_right = bitmap_with_bit(data, right, right_allocate);
    let result_left = bitmap_with_bit(mid_left, right, right_allocate);
    let result_right = bitmap_with_bit(mid_right, left, left_allocate);
    assert(mid_left.len() == data.len() && mid_right.len() == data.len());
    assert(result_left.len() == data.len() && result_right.len() == data.len());
    assert(result_left =~= result_right) by {
        assert forall|byte_idx: int| 0 <= byte_idx < data.len() implies
            result_left[byte_idx] == result_right[byte_idx] by {
            let old = data[byte_idx];
            if byte_idx == left_byte && byte_idx == right_byte {
                let left_shift = (left % 8) as u8;
                let right_shift = (right % 8) as u8;
                assert(left_shift < 8 && right_shift < 8 && left_shift != right_shift);
                lemma_bit_mask_disjoint(left_shift, right_shift);
                assert((left_mask & right_mask) == 0);
                assert(result_left[byte_idx] == apply_byte_mask(
                    apply_byte_mask(old, left_mask, left_allocate),
                    right_mask,
                    right_allocate,
                ));
                assert(result_right[byte_idx] == apply_byte_mask(
                    apply_byte_mask(old, right_mask, right_allocate),
                    left_mask,
                    left_allocate,
                ));
                lemma_byte_mask_commute(
                    old,
                    left_mask,
                    right_mask,
                    left_allocate,
                    right_allocate,
                );
            } else if byte_idx == left_byte {
                assert(byte_idx != right_byte);
                assert(result_left[byte_idx] == apply_byte_mask(old, left_mask, left_allocate));
                assert(result_right[byte_idx] == apply_byte_mask(old, left_mask, left_allocate));
            } else if byte_idx == right_byte {
                assert(byte_idx != left_byte);
                assert(result_left[byte_idx] == apply_byte_mask(old, right_mask, right_allocate));
                assert(result_right[byte_idx] == apply_byte_mask(old, right_mask, right_allocate));
            } else {
                assert(result_left[byte_idx] == old);
                assert(result_right[byte_idx] == old);
            }
        }
    }
}

/// Expected result of `BlockBitmap::is_allocated` on the independent bit view.
pub open spec fn expected_allocated(
    data: Seq<u8>,
    blocks_per_group: u32,
    block_idx: u32,
) -> Option<bool> {
    if (block_idx as int) < readable_bits(data.len() as int, blocks_per_group) {
        Some(bit_at(data, block_idx as int))
    } else {
        None
    }
}

/// Bare-call contract for allocation queries with proof-note binding.
pub open spec fn expected_allocated_ensures(
    data: Seq<u8>,
    blocks_per_group: u32,
    block_idx: u32,
    ret: Option<bool>,
) -> bool {
    ret == expected_allocated(data, blocks_per_group, block_idx)
}

/// Expected result of `BlockBitmap::is_free`.
pub open spec fn expected_free(
    data: Seq<u8>,
    blocks_per_group: u32,
    block_idx: u32,
) -> Option<bool> {
    match expected_allocated(data, blocks_per_group, block_idx) {
        Some(allocated) => Some(!allocated),
        None => None,
    }
}

/// Bare-call contract for free queries with proof-note binding.
pub open spec fn expected_free_ensures(
    data: Seq<u8>,
    blocks_per_group: u32,
    block_idx: u32,
    ret: Option<bool>,
) -> bool {
    ret == expected_free(data, blocks_per_group, block_idx)
}

/// Bare-call contract for free-count queries with proof-note binding.
pub open spec fn count_free_ensures(
    data: Seq<u8>,
    blocks_per_group: u32,
    ret: u32,
) -> bool {
    &&& ret as int == free_count_prefix(
        data,
        readable_bits(data.len() as int, blocks_per_group) as nat,
    ) as int
    &&& ret as int <= readable_bits(data.len() as int, blocks_per_group)
}

/// Bare-call contract for allocated-count queries with proof-note binding.
pub open spec fn count_allocated_ensures(
    data: Seq<u8>,
    blocks_per_group: u32,
    ret: u32,
) -> bool {
    ret as int == blocks_per_group as int - free_count_prefix(
        data,
        readable_bits(data.len() as int, blocks_per_group) as nat,
    ) as int
}

/// Expected result and bytes of a single-block allocation or free.
pub open spec fn expected_single_update(
    data: Seq<u8>,
    blocks_per_group: u32,
    block_idx: u32,
    allocate: bool,
) -> (Result<(), BitmapError>, Seq<u8>) {
    let idx = block_idx as int;
    if idx >= readable_bits(data.len() as int, blocks_per_group) {
        (Err(BitmapError::IndexOutOfRange), data)
    } else {
        let set = bit_at(data, idx);
        if allocate && set {
            (Err(BitmapError::AlreadyAllocated), data)
        } else if !allocate && !set {
            (Err(BitmapError::AlreadyFree), data)
        } else {
            (Ok(()), bitmap_with_bit(data, idx, allocate))
        }
    }
}

/// Bare-call contract for single updates with proof-note binding.
pub open spec fn single_update_ensures(
    data: Seq<u8>,
    blocks_per_group: u32,
    block_idx: u32,
    allocate: bool,
    ret: Result<(), BitmapError>,
    data_after: Seq<u8>,
) -> bool {
    (ret, data_after) == expected_single_update(data, blocks_per_group, block_idx, allocate)
}

/// Whether `idx` conflicts with an allocation or free request.
pub open spec fn conflict_at(data: Seq<u8>, idx: int, allocate: bool) -> bool {
    if allocate {
        bit_at(data, idx)
    } else {
        !bit_at(data, idx)
    }
}

/// First conflict in a bounded scan.
pub open spec fn first_conflict_from(
    data: Seq<u8>,
    idx: int,
    remaining: nat,
    allocate: bool,
) -> Option<int>
    decreases remaining
{
    if remaining == 0 {
        None
    } else if conflict_at(data, idx, allocate) {
        Some(idx)
    } else {
        first_conflict_from(data, idx + 1, (remaining - 1) as nat, allocate)
    }
}

/// First conflict in `[start, scan_end)`.
pub open spec fn first_conflict(
    data: Seq<u8>,
    start: int,
    scan_end: int,
    allocate: bool,
) -> Option<int> {
    if start < scan_end {
        first_conflict_from(data, start, (scan_end - start) as nat, allocate)
    } else {
        None
    }
}

/// No conflict exists in `[start, limit)`.
pub open spec fn no_conflict_before(
    data: Seq<u8>,
    start: int,
    limit: int,
    allocate: bool,
) -> bool {
    forall|idx: int| start <= idx && idx < limit ==> !conflict_at(data, idx, allocate)
}

/// Expected result and bytes of a batch allocation or free.
pub open spec fn expected_batch_update(
    data: Seq<u8>,
    blocks_per_group: u32,
    start_idx: u32,
    count: u32,
    allocate: bool,
) -> (Result<(), BitmapError>, Seq<u8>) {
    if count == 0 {
        (Ok(()), data)
    } else {
        let start_i = start_idx as int;
        let end_i = start_i + count as int;
        let readable = readable_bits(data.len() as int, blocks_per_group);
        let scan_end = if end_i < readable { end_i } else { readable };
        match first_conflict(data, start_i, scan_end, allocate) {
            Some(_) => (
                Err(if allocate {
                    BitmapError::AlreadyAllocated
                } else {
                    BitmapError::AlreadyFree
                }),
                data,
            ),
            None => {
                if end_i > readable {
                    (Err(BitmapError::IndexOutOfRange), data)
                } else {
                    (Ok(()), set_range_bits(data, start_i, count as int, allocate))
                }
            }
        }
    }
}

/// Bare-call contract for batch updates with proof-note binding.
pub open spec fn batch_update_ensures(
    data: Seq<u8>,
    blocks_per_group: u32,
    start_idx: u32,
    count: u32,
    allocate: bool,
    ret: Result<(), BitmapError>,
    data_after: Seq<u8>,
) -> bool {
    (ret, data_after)
        == expected_batch_update(data, blocks_per_group, start_idx, count, allocate)
}

/// Lowest readable free bit result.
pub open spec fn first_free_is(data: Seq<u8>, limit: int, ret: Option<u32>) -> bool {
    match ret {
        Some(i) => {
            &&& 0 <= i
            &&& (i as int) < limit
            &&& !bit_at(data, i as int)
            &&& (forall|j: int| 0 <= j && j < i as int ==> bit_at(data, j))
        }
        None => forall|j: int| 0 <= j && j < limit ==> bit_at(data, j),
    }
}

/// Number of zero bits among the first `limit` readable positions.
pub open spec fn free_count_prefix(data: Seq<u8>, limit: nat) -> nat
    decreases limit
{
    if limit == 0 {
        0
    } else {
        free_count_prefix(data, (limit - 1) as nat)
            + (if bit_at(data, (limit - 1) as int) {
                0nat
            } else {
                1nat
            })
    }
}

/// All bits in `[start, end)` are readable and clear.
pub open spec fn all_free(data: Seq<u8>, start: int, end: int) -> bool {
    &&& 0 <= start
    &&& end <= data.len() as int * 8
    &&& (forall|j: int| start <= j && j < end ==> !bit_at(data, j))
}

/// No complete run of `count` clear bits starts at `start`.
pub open spec fn no_run_at(data: Seq<u8>, start: int, count: u32) -> bool {
    !all_free(data, start, start + count as int)
}

/// No run of `count` clear bits fits in `[0, limit)`.
pub open spec fn no_free_run(data: Seq<u8>, limit: int, count: u32) -> bool {
    forall|start: int| {
        &&& 0 <= start
        &&& start + count as int <= limit
    } ==> #[trigger] no_run_at(data, start, count)
}

/// Lowest contiguous free range result.
pub open spec fn contiguous_free_is(
    data: Seq<u8>,
    limit: int,
    count: u32,
    ret: Option<u32>,
) -> bool {
    if count == 0 {
        ret is None
    } else {
        match ret {
            Some(i) => {
                &&& 0 <= i
                &&& (i as int) + count as int <= limit
                &&& all_free(data, i as int, (i as int) + count as int)
                &&& (forall|start: int| {
                    &&& 0 <= start
                    &&& start < i as int
                    &&& start + count as int <= limit
                } ==> #[trigger] no_run_at(data, start, count))
            }
            None => no_free_run(data, limit, count),
        }
    }
}

/// State of the linear run-length scan at position `idx`.
pub open spec fn run_state_ok(
    data: Seq<u8>,
    idx: int,
    consecutive: int,
    start_idx: int,
    count: u32,
) -> bool {
    &&& 0 <= consecutive
    &&& consecutive < count as int
    &&& consecutive <= idx
    &&& (consecutive > 0 ==> {
        &&& start_idx == idx - consecutive
        &&& 0 <= start_idx
        &&& start_idx < idx
        &&& all_free(data, start_idx, idx)
        &&& (start_idx > 0 ==> bit_at(data, start_idx - 1))
    })
    &&& (consecutive == 0 ==> (idx == 0 || bit_at(data, idx - 1)))
}

/// A complete free bit at the first-free position makes single allocation succeed.
pub proof fn lemma_first_free_allocate_ok(
    data: Seq<u8>,
    capacity: u32,
    start: u32,
)
    requires
        first_free_is(
            data,
            readable_bits(data.len() as int, capacity),
            Some(start),
        ),
    ensures
        expected_single_update(data, capacity, start, true)
            == (Ok(()), bitmap_with_bit(data, start as int, true)),
{
    assert((start as int) < readable_bits(data.len() as int, capacity));
    assert(!bit_at(data, start as int));
    assert(expected_single_update(data, capacity, start, true)
        == (Ok(()), bitmap_with_bit(data, start as int, true)));
}

/// A complete free range makes batch allocation succeed with the updated bytes.
pub proof fn lemma_contiguous_implies_allocate_ok(
    data: Seq<u8>,
    capacity: u32,
    start: u32,
    count: u32,
)
    requires
        count > 0,
        contiguous_free_is(
            data,
            readable_bits(data.len() as int, capacity),
            count,
            Some(start),
        ),
    ensures
        expected_batch_update(data, capacity, start, count, true)
            == (Ok(()), set_range_bits(data, start as int, count as int, true)),
{
    let limit = readable_bits(data.len() as int, capacity);
    assert((start as int) + count as int <= limit);
    assert(all_free(data, start as int, (start as int) + count as int));
    assert forall|j: int| {
        &&& start as int <= j
        &&& j < (start as int) + count as int
    } implies !conflict_at(data, j, true) by {
        lemma_all_free_bit(
            data,
            start as int,
            (start as int) + count as int,
            j,
        );
    }
    assert(limit <= data.len() as int * 8);
    assert((start as int) + count as int <= data.len() as int * 8);
    assert forall|j: int| {
        &&& start as int <= j
        &&& j < start as int + count as int
    } implies !conflict_at(data, j, true) by {
        lemma_all_free_bit(
            data,
            start as int,
            start as int + count as int,
            j,
        );
    }
    lemma_first_conflict_none(data, start as int, count as nat, true);
    assert(first_conflict(
        data,
        start as int,
        start as int + count as int,
        true,
    ) is None);
    assert(expected_batch_update(data, capacity, start, count, true)
        == (Ok(()), set_range_bits(data, start as int, count as int, true)));
}

/// Linear scan model used by `find_contiguous_free`.
pub open spec fn scan_run(
    data: Seq<u8>,
    limit: int,
    count: u32,
    idx: int,
    consecutive: int,
    start_idx: int,
) -> Option<int>
    decreases if idx < limit { (limit - idx) as nat } else { 0 }
{
    if idx >= limit {
        None
    } else if !bit_at(data, idx) {
        let next_consecutive = consecutive + 1;
        let next_start = if consecutive == 0 { idx } else { start_idx };
        if next_consecutive == count as int {
            Some(next_start)
        } else {
            scan_run(
                data,
                limit,
                count,
                idx + 1,
                next_consecutive,
                next_start,
            )
        }
    } else {
        scan_run(data, limit, count, idx + 1, 0, start_idx)
    }
}

/// Result of the linear scan converted to the public index type.
pub open spec fn scan_run_result(
    data: Seq<u8>,
    limit: int,
    count: u32,
) -> Option<u32> {
    match scan_run(data, limit, count, 0, 0, 0) {
        Some(idx) => {
            if 0 <= idx && idx <= u32::MAX {
                Some(idx as u32)
            } else {
                None
            }
        }
        None => None,
    }
}

/// Extending a processed range by one bit matches the recursive range update.
pub proof fn lemma_set_range_step(
    data: Seq<u8>,
    start: int,
    processed: int,
    allocate: bool,
)
    requires
        processed >= 0,
        start >= 0,
        start + processed + 1 <= data.len() * 8,
    ensures
        bitmap_with_bit(
            set_range_bits(data, start, processed, allocate),
            start + processed,
            allocate,
        ) == set_range_bits(data, start, processed + 1, allocate),
{
}

/// A complete range update of disjoint bits commutes with a higher-index bit update.
pub proof fn lemma_set_range_bits_commute_outside_high(
    data: Seq<u8>,
    start: int,
    count: int,
    allocate: bool,
    idx: int,
    bit_allocate: bool,
)
    requires
        0 <= start,
        0 <= count,
        start + count <= idx,
        0 <= idx < data.len() * 8,
    ensures
        set_range_bits(bitmap_with_bit(data, idx, bit_allocate), start, count, allocate)
            == bitmap_with_bit(
                set_range_bits(data, start, count, allocate),
                idx,
                bit_allocate,
            ),
    decreases count,
{
    if count == 0 {
        assert(set_range_bits(bitmap_with_bit(data, idx, bit_allocate), start, 0, allocate)
            == bitmap_with_bit(data, idx, bit_allocate));
        assert(set_range_bits(data, start, 0, allocate) == data);
    } else {
        let last = start + count - 1;
        assert(last < idx);
        assert(start + count <= data.len() * 8);
        assert(bitmap_with_bit(data, idx, bit_allocate).len() == data.len());
        lemma_set_range_bits_commute_outside_high(
            data,
            start,
            count - 1,
            allocate,
            idx,
            bit_allocate,
        );
        let mid = set_range_bits(data, start, count - 1, allocate);
        lemma_set_range_bits_len(data, start, count - 1, allocate);
        assert(mid.len() == data.len());
        assert(set_range_bits(
            bitmap_with_bit(data, idx, bit_allocate),
            start,
            count,
            allocate,
        ) == bitmap_with_bit(
            bitmap_with_bit(mid, idx, bit_allocate),
            last,
            allocate,
        ));
        assert(set_range_bits(data, start, count, allocate)
            == bitmap_with_bit(mid, last, allocate));
        lemma_bitmap_with_bit_commute(mid, last, idx, allocate, bit_allocate);
    }
}

/// Every bit written by a successful range update receives the requested state.
pub proof fn lemma_set_range_bits_inside(
    data: Seq<u8>,
    start: int,
    count: int,
    allocate: bool,
)
    requires
        0 <= start,
        0 <= count,
        start + count <= data.len() * 8,
    ensures
        forall|j: int| start <= j && j < start + count
            ==> bit_at(set_range_bits(data, start, count, allocate), j) == allocate,
    decreases count,
{
    if count == 0 {
    } else {
        let last = start + count - 1;
        let mid = set_range_bits(data, start, count - 1, allocate);
        lemma_set_range_bits_len(data, start, count - 1, allocate);
        lemma_set_range_bits_inside(data, start, count - 1, allocate);
        assert(mid.len() == data.len());
        assert(set_range_bits(data, start, count, allocate)
            == bitmap_with_bit(mid, last, allocate));
        assert(0 <= last < mid.len() * 8);
        assert forall|j: int| start <= j && j < start + count implies
            bit_at(set_range_bits(data, start, count, allocate), j) == allocate by {
            if j == last {
                lemma_bitmap_with_bit_same_bit(mid, last, allocate);
            } else {
                assert(j < last);
                assert(0 <= j < mid.len() * 8);
                lemma_bitmap_with_bit_other_bit(mid, last, j, allocate);
                assert(bit_at(mid, j) == allocate);
            }
        }
    }
}

/// Reversing a successful range update restores the original bytes, including
/// the zero-length case.
pub proof fn lemma_set_range_bits_inverse(
    data: Seq<u8>,
    start: int,
    count: int,
    allocate: bool,
)
    requires
        0 <= start,
        0 <= count,
        start + count <= data.len() * 8,
        forall|j: int| start <= j && j < start + count
            ==> bit_at(data, j) == !allocate,
    ensures
        set_range_bits(
            set_range_bits(data, start, count, allocate),
            start,
            count,
            !allocate,
        ) == data,
    decreases count,
{
    if count == 0 {
        assert(set_range_bits(data, start, 0, allocate) == data);
        assert(set_range_bits(data, start, 0, !allocate) == data);
    } else {
        let last = start + count - 1;
        let mid = set_range_bits(data, start, count - 1, allocate);
        lemma_set_range_bits_len(data, start, count - 1, allocate);
        assert(mid.len() == data.len());
        lemma_set_range_bits_inverse(data, start, count - 1, allocate);
        assert(set_range_bits(mid, start, count - 1, !allocate) == data);
        assert(start + (count - 1) <= last);
        assert(0 <= last < mid.len() * 8);
        lemma_set_range_bits_commute_outside_high(
            mid,
            start,
            count - 1,
            !allocate,
            last,
            allocate,
        );
        assert(set_range_bits(data, start, count, allocate)
            == bitmap_with_bit(mid, last, allocate));
        lemma_set_range_bits_len(data, start, count, allocate);
        assert(set_range_bits(
            set_range_bits(data, start, count, allocate),
            start,
            count,
            !allocate,
        ) == bitmap_with_bit(
            bitmap_with_bit(
                set_range_bits(mid, start, count - 1, !allocate),
                last,
                allocate,
            ),
            last,
            !allocate,
        ));
        assert(bit_at(data, last) == !allocate);
        lemma_bitmap_with_bit_inverse(data, last, allocate);
        assert(set_range_bits(
            set_range_bits(data, start, count, allocate),
            start,
            count,
            !allocate,
        ) == data);
    }
}

/// Range updates never change the stored byte length.
pub proof fn lemma_set_range_bits_len(
    data: Seq<u8>,
    start: int,
    count: int,
    allocate: bool,
)
    ensures
        set_range_bits(data, start, count, allocate).len() == data.len(),
    decreases count,
{
    if count <= 0 || start < 0 || start + count > data.len() * 8 {
    } else {
        lemma_set_range_bits_len(data, start, count - 1, allocate);
        assert(bitmap_with_bit(
            set_range_bits(data, start, count - 1, allocate),
            start + count - 1,
            allocate,
        ).len() == data.len());
    }
}

/// A successful single-bit update is reversed by toggling the same bit.
pub proof fn lemma_bitmap_with_bit_inverse(
    data: Seq<u8>,
    idx: int,
    allocate: bool,
)
    requires
        0 <= idx < data.len() * 8,
        bit_at(data, idx) == !allocate,
    ensures
        bitmap_with_bit(bitmap_with_bit(data, idx, allocate), idx, !allocate) == data,
{
    let byte_idx = idx / 8;
    let shift = (idx % 8) as u8;
    let bit = 1u8 << shift;
    let old = data[byte_idx];
    assert(bit_at(data, idx) == ((old & bit) != 0));
    if allocate {
        assert((old & (1u8 << shift)) == 0);
        assert(
            ((old & (1u8 << shift)) == 0)
                ==> (((old | (1u8 << shift)) & !(1u8 << shift)) == old)
        ) by (bit_vector);
    } else {
        assert((old & (1u8 << shift)) != 0);
        assert(
            ((old & (1u8 << shift)) != 0)
                ==> (((old & !(1u8 << shift)) | (1u8 << shift)) == old)
        ) by (bit_vector);
    }
    assert(bitmap_with_bit(data, idx, allocate).len() == data.len());
    assert(bitmap_with_bit(bitmap_with_bit(data, idx, allocate), idx, !allocate).len() == data.len());
    assert(bitmap_with_bit(bitmap_with_bit(data, idx, allocate), idx, !allocate) =~= data) by {
        let after = bitmap_with_bit(bitmap_with_bit(data, idx, allocate), idx, !allocate);
        assert(after[byte_idx] == data[byte_idx]);
        assert forall|j: int| 0 <= j < data.len() implies after[j] == data[j] by {
            if j == byte_idx {
            } else {
            }
        }
    }
}

/// A complete `None` first-conflict scan means no position conflicts.
pub proof fn lemma_first_conflict_none_implies_no_conflict(
    data: Seq<u8>,
    idx: int,
    remaining: nat,
    allocate: bool,
)
    requires
        first_conflict_from(data, idx, remaining, allocate) is None,
    ensures
        forall|j: int| idx <= j && j < idx + remaining as int
            ==> !conflict_at(data, j, allocate),
    decreases remaining,
{
    if remaining == 0 {
    } else {
        assert(!conflict_at(data, idx, allocate));
        lemma_first_conflict_none_implies_no_conflict(
            data,
            idx + 1,
            (remaining - 1) as nat,
            allocate,
        );
        assert forall|j: int| idx <= j && j < idx + remaining as int implies
            !conflict_at(data, j, allocate) by {
            if j != idx {
                assert(idx + 1 <= j);
            }
        }
    }
}

/// A conflict at a known position with no earlier conflict proves the first conflict.
pub proof fn lemma_first_conflict_found(
    data: Seq<u8>,
    idx: int,
    remaining: nat,
    found: int,
    allocate: bool,
)
    requires
        idx <= found,
        found - idx < remaining as int,
        forall|j: int| idx <= j && j < found ==> !conflict_at(data, j, allocate),
        conflict_at(data, found, allocate),
    ensures
        first_conflict_from(data, idx, remaining, allocate) == Some(found),
    decreases (found - idx) as nat,
{
    if idx == found {
        assert(conflict_at(data, idx, allocate));
        assert(first_conflict_from(data, idx, remaining, allocate) == Some(found));
    } else {
        assert(idx < found);
        assert(!conflict_at(data, idx, allocate));
        assert(0 < remaining);
        lemma_first_conflict_found(
            data,
            idx + 1,
            (remaining - 1) as nat,
            found,
            allocate,
        );
        assert(first_conflict_from(data, idx, remaining, allocate) == Some(found));
    }
}

/// No conflict in a range proves the recursive scan returns `None`.
pub proof fn lemma_first_conflict_none(
    data: Seq<u8>,
    idx: int,
    remaining: nat,
    allocate: bool,
)
    requires
        forall|j: int| idx <= j && j < idx + remaining as int ==> !conflict_at(data, j, allocate),
    ensures
        first_conflict_from(data, idx, remaining, allocate) is None,
    decreases remaining,
{
    if remaining == 0 {
    } else {
        assert(!conflict_at(data, idx, allocate));
        lemma_first_conflict_none(data, idx + 1, (remaining - 1) as nat, allocate);
    }
}

/// A specific clear bit with the same bounds proves the range is not all free.
pub proof fn lemma_bit_breaks_all_free(
    data: Seq<u8>,
    start: int,
    end: int,
    idx: int,
)
    requires
        start <= idx && idx < end,
        bit_at(data, idx),
    ensures
        !all_free(data, start, end),
{
    if all_free(data, start, end) {
        assert(!bit_at(data, idx));
    }
}

/// All-free directly gives the clear bit for any index inside the range.
pub proof fn lemma_all_free_bit(
    data: Seq<u8>,
    start: int,
    end: int,
    idx: int,
)
    requires
        all_free(data, start, end),
        start <= idx && idx < end,
    ensures
        !bit_at(data, idx),
{
    assert(!bit_at(data, idx));
}

/// Appending a free bit to a non-complete run preserves the scan state.
pub proof fn lemma_run_state_step_free(
    data: Seq<u8>,
    idx: int,
    consecutive: int,
    start_idx: int,
    count: u32,
)
    requires
        0 <= idx,
        count > 0,
        run_state_ok(data, idx, consecutive, start_idx, count),
        0 <= idx < data.len() * 8,
        !bit_at(data, idx),
    ensures
        {
            let next_consecutive = consecutive + 1;
            let next_start = if consecutive == 0 { idx } else { start_idx };
            &&& next_consecutive <= count as int
            &&& next_consecutive == count as int ==> all_free(data, next_start, idx + 1)
            &&& next_consecutive < count as int ==> run_state_ok(
                data,
                idx + 1,
                next_consecutive,
                next_start,
                count,
            )
        },
{
    let next_consecutive = consecutive + 1;
    let next_start = if consecutive == 0 { idx } else { start_idx };
    if consecutive == 0 {
        assert(next_start == idx);
        assert(all_free(data, idx, idx + 1)) by {
            assert forall|j: int| idx <= j && j < idx + 1 implies !bit_at(data, j) by {
                assert(j == idx);
            }
        };
        if next_consecutive < count as int {
            assert(run_state_ok(
                data,
                idx + 1,
                next_consecutive,
                next_start,
                count,
            ));
        }
    } else {
        assert(start_idx == idx - consecutive);
        assert(next_start == start_idx);
        assert(all_free(data, start_idx, idx + 1)) by {
            assert forall|j: int| start_idx <= j && j < idx + 1 implies !bit_at(data, j) by {
                if j < idx {
                    lemma_all_free_bit(data, start_idx, idx, j);
                } else {
                    assert(j == idx);
                }
            }
        };
        if next_consecutive < count as int {
            assert(next_consecutive > 0);
            assert(next_start == idx + 1 - next_consecutive);
            assert(run_state_ok(
                data,
                idx + 1,
                next_consecutive,
                next_start,
                count,
            ));
        }
    }
}

/// Reading an allocated bit resets the run state.
pub proof fn lemma_run_state_step_allocated(
    data: Seq<u8>,
    idx: int,
    consecutive: int,
    start_idx: int,
    count: u32,
)
    requires
        0 <= idx,
        count > 0,
        run_state_ok(data, idx, consecutive, start_idx, count),
        bit_at(data, idx),
    ensures
        run_state_ok(data, idx + 1, 0, start_idx, count),
{
    assert(run_state_ok(data, idx + 1, 0, start_idx, count));
}

/// Instantiates a prefix no-run fact at one candidate start.
pub proof fn lemma_no_free_run_at(
    data: Seq<u8>,
    limit: int,
    count: u32,
    start: int,
)
    requires
        no_free_run(data, limit, count),
        0 <= start,
        start + count as int <= limit,
    ensures
        no_run_at(data, start, count),
{
    assert(no_run_at(data, start, count));
}

/// Adding an allocated bit at `idx` keeps the prefix free of complete runs shorter than `count`.
pub proof fn lemma_no_free_run_after_allocated(
    data: Seq<u8>,
    idx: int,
    count: u32,
)
    requires
        0 <= idx,
        count > 0,
        no_free_run(data, idx, count),
        bit_at(data, idx),
    ensures
        no_free_run(data, idx + 1, count),
{
    assert forall|start: int| {
        &&& 0 <= start
        &&& start + count as int <= idx + 1
    } implies #[trigger] no_run_at(data, start, count) by {
        if start + count as int <= idx {
            lemma_no_free_run_at(data, idx, count, start);
            assert(!all_free(data, start, start + count as int));
        } else {
            assert(start + count as int == idx + 1);
            assert(start <= idx && idx < start + count as int);
            lemma_bit_breaks_all_free(data, start, start + count as int, idx);
        }
    }
}

/// Extending a non-complete run with a free bit does not complete an earlier run.
pub proof fn lemma_no_free_run_after_free(
    data: Seq<u8>,
    idx: int,
    consecutive: int,
    start_idx: int,
    count: u32,
)
    requires
        0 <= idx,
        count > 0,
        run_state_ok(data, idx, consecutive, start_idx, count),
        no_free_run(data, idx, count),
        0 <= idx < data.len() * 8,
        !bit_at(data, idx),
        consecutive + 1 < count as int,
    ensures
        no_free_run(data, idx + 1, count),
{
    let next_consecutive = consecutive + 1;
    let next_start = if consecutive == 0 { idx } else { start_idx };
    assert forall|start: int| {
        &&& 0 <= start
        &&& start + count as int <= idx + 1
    } implies #[trigger] no_run_at(data, start, count) by {
        if start + count as int <= idx {
            lemma_no_free_run_at(data, idx, count, start);
            assert(!all_free(data, start, start + count as int));
        } else {
            assert(start + count as int == idx + 1);
            assert(start < next_start);
            assert(next_start > 0);
            if consecutive == 0 {
                assert(idx > 0);
                assert(bit_at(data, idx - 1));
                assert(next_start == idx);
            } else {
                assert(start_idx > 0);
                assert(bit_at(data, start_idx - 1));
                assert(next_start == start_idx);
            }
            assert(start <= next_start - 1 && next_start - 1 < start + count as int);
            lemma_bit_breaks_all_free(
                data,
                start,
                start + count as int,
                next_start - 1,
            );
        }
    }
}

/// Correctness of the linear scan from a valid run state.
pub proof fn lemma_scan_run_correct_state(
    data: Seq<u8>,
    limit: int,
    idx: int,
    consecutive: int,
    start_idx: int,
    count: u32,
)
    requires
        0 <= idx <= limit,
        limit <= data.len() * 8,
        count > 0,
        run_state_ok(data, idx, consecutive, start_idx, count),
        no_free_run(data, idx, count),
    ensures
        match scan_run(data, limit, count, idx, consecutive, start_idx) {
            Some(found) => {
                &&& 0 <= found
                &&& found + count as int <= limit
                &&& all_free(data, found, found + count as int)
                &&& (forall|start: int| {
                    &&& 0 <= start
                    &&& start < found
                    &&& start + count as int <= limit
                } ==> #[trigger] no_run_at(data, start, count))
            }
            None => no_free_run(data, limit, count),
        },
    decreases (limit - idx) as nat,
{
    if idx >= limit {
        assert(idx == limit);
        assert(no_free_run(data, limit, count));
    } else if !bit_at(data, idx) {
        let next_consecutive = consecutive + 1;
        let next_start = if consecutive == 0 { idx } else { start_idx };
        if next_consecutive == count as int {
            lemma_run_state_step_free(
                data,
                idx,
                consecutive,
                start_idx,
                count,
            );
            assert(all_free(data, next_start, idx + 1));
            assert(next_start + count as int == idx + 1);
            assert(next_start + count as int <= limit);
            assert forall|start: int| {
                &&& 0 <= start
                &&& start < next_start
                &&& start + count as int <= limit
            } implies #[trigger] no_run_at(data, start, count) by {
                assert(start + count as int <= idx);
                lemma_no_free_run_at(data, idx, count, start);
                assert(!all_free(data, start, start + count as int));
            }
        } else {
            lemma_run_state_step_free(
                data,
                idx,
                consecutive,
                start_idx,
                count,
            );
            lemma_no_free_run_after_free(
                data,
                idx,
                consecutive,
                start_idx,
                count,
            );
            lemma_scan_run_correct_state(
                data,
                limit,
                idx + 1,
                next_consecutive,
                next_start,
                count,
            );
        }
    } else {
        lemma_run_state_step_allocated(
            data,
            idx,
            consecutive,
            start_idx,
            count,
        );
        lemma_no_free_run_after_allocated(data, idx, count);
        lemma_scan_run_correct_state(
            data,
            limit,
            idx + 1,
            0,
            start_idx,
            count,
        );
    }
}

/// The linear scan result is the lowest contiguous free range.
pub proof fn lemma_scan_run_correct(
    data: Seq<u8>,
    limit: int,
    count: u32,
)
    requires
        0 <= limit <= data.len() * 8,
        data.len() <= 2,
        count > 0,
    ensures
        contiguous_free_is(data, limit, count, scan_run_result(data, limit, count)),
{
    assert(run_state_ok(data, 0, 0, 0, count));
    assert forall|start: int| {
        &&& 0 <= start
        &&& start + count as int <= 0
    } implies #[trigger] no_run_at(data, start, count) by {
    }
    assert(no_free_run(data, 0, count));
    lemma_scan_run_correct_state(data, limit, 0, 0, 0, count);
    let ret = scan_run(data, limit, count, 0, 0, 0);
    match ret {
        Some(found) => {
            assert(0 <= found && found <= limit);
            assert(found <= u32::MAX);
            assert(scan_run_result(data, limit, count) == Some(found as u32));
        }
        None => {
            assert(scan_run_result(data, limit, count) is None);
        }
    }
}

/// Lowest contiguous search result matches the independent run-free predicate.
pub proof fn block_bitmap_queries_match_readable_view(
    data: Seq<u8>,
    limit: int,
    count: u32,
)
    requires
        data.len() <= 2,
        0 <= limit <= data.len() * 8,
        count > 0,
    ensures
        contiguous_free_is(data, limit, count, scan_run_result(data, limit, count)),
{
    lemma_scan_run_correct(data, limit, count);
}

/// Single-block updates leave every byte unchanged on failure and restore the
/// original bytes when reversed on success.
pub proof fn block_bitmap_single_updates_commit_or_leave_bytes(
    data: Seq<u8>,
    capacity: u32,
    block_idx: u32,
    allocate: bool,
)
    requires
        data.len() <= 2,
        capacity <= 17,
    ensures
        match expected_single_update(data, capacity, block_idx, allocate) {
            (Err(_), after) => after == data,
            (Ok(()), after) => {
                &&& after.len() == data.len()
                &&& expected_single_update(after, capacity, block_idx, !allocate)
                    == (Ok(()), data)
            }
        },
{
    let idx = block_idx as int;
    let limit = readable_bits(data.len() as int, capacity);
    if idx < limit {
        if !conflict_at(data, idx, allocate) {
            assert(0 <= idx < data.len() * 8);
            assert(bit_at(data, idx) == !allocate);
            let after = bitmap_with_bit(data, idx, allocate);
            assert(after.len() == data.len());
            lemma_bitmap_with_bit_same_bit(data, idx, allocate);
            assert(idx < readable_bits(after.len() as int, capacity));
            assert(!conflict_at(after, idx, !allocate));
            lemma_bitmap_with_bit_inverse(data, idx, allocate);
            assert(expected_single_update(data, capacity, block_idx, allocate)
                == (Ok(()), after));
            assert(expected_single_update(after, capacity, block_idx, !allocate)
                == (Ok(()), data));
        }
    }
}

/// Batch updates leave every byte unchanged on failure and restore the
/// original bytes when reversed on success, including zero-length updates.
pub proof fn block_bitmap_batch_updates_commit_or_leave_bytes(
    data: Seq<u8>,
    capacity: u32,
    start_idx: u32,
    count: u32,
    allocate: bool,
)
    requires
        data.len() <= 2,
        capacity <= 17,
    ensures
        match expected_batch_update(data, capacity, start_idx, count, allocate) {
            (Err(_), after) => after == data,
            (Ok(()), after) => {
                &&& after.len() == data.len()
                &&& expected_batch_update(after, capacity, start_idx, count, !allocate)
                    == (Ok(()), data)
            }
        },
{
    let start = start_idx as int;
    let count_int = count as int;
    let readable = readable_bits(data.len() as int, capacity);
    let end = start + count_int;
    lemma_set_range_bits_len(data, start, count_int, allocate);
    if count_int > 0 && end <= readable {
        if first_conflict(data, start, end, allocate) is None {
            assert(start + count_int <= data.len() * 8);
            lemma_first_conflict_none_implies_no_conflict(
                data,
                start,
                (end - start) as nat,
                allocate,
            );
            assert forall|j: int| start <= j && j < end implies
                bit_at(data, j) == !allocate by {
                assert(!conflict_at(data, j, allocate));
                if allocate {
                    assert(bit_at(data, j) == false);
                } else {
                    assert(bit_at(data, j) == true);
                }
            }
            lemma_set_range_bits_inverse(data, start, count_int, allocate);
            lemma_set_range_bits_inside(data, start, count_int, allocate);
            let after = set_range_bits(data, start, count_int, allocate);
            assert(after.len() == data.len());
            assert(readable_bits(after.len() as int, capacity) == readable);
            let inverse_allocate = !allocate;
            assert forall|j: int| start <= j && j < end implies
                #[trigger] conflict_at(after, j, inverse_allocate) == false by {
                assert(bit_at(after, j) == allocate);
                if allocate {
                    assert(bit_at(after, j) == true);
                } else {
                    assert(bit_at(after, j) == false);
                }
            }
            lemma_first_conflict_none(after, start, count as nat, !allocate);
            assert(first_conflict(after, start, end, !allocate) is None);
            assert(expected_batch_update(after, capacity, start_idx, count, !allocate)
                == (Ok(()), set_range_bits(after, start, count_int, !allocate)));
            assert(set_range_bits(after, start, count_int, !allocate) == data);
            assert(expected_batch_update(after, capacity, start_idx, count, !allocate)
                == (Ok(()), data));
        }
    }
    if count_int == 0 {
        assert(expected_batch_update(data, capacity, start_idx, 0, allocate)
            == (Ok(()), data));
        assert(expected_batch_update(data, capacity, start_idx, 0, !allocate)
            == (Ok(()), data));
    }
}

/// A witness that a no-solution query exists in the declared input domain.
pub proof fn witness_no_contiguous_solution()
    ensures
        contiguous_free_is(seq![0xfeu8], readable_bits(1, 8), 8, None),
{
    assert(bit_at(seq![0xfeu8], 1)) by (compute_only);
    assert forall|start: int| {
        &&& 0 <= start
        &&& start + 8 <= readable_bits(1, 8)
    } implies #[trigger] no_run_at(seq![0xfeu8], start, 8) by {
        assert(start == 0);
        lemma_bit_breaks_all_free(seq![0xfeu8], start, start + 8, 1);
    }
}

/// A witness that a cross-byte free range exists.
pub proof fn witness_cross_byte_allocation()
    ensures
        expected_batch_update(seq![0x3fu8, 0x00u8], 12, 6, 3, true).0 == Ok(()),
{
    assert(
        expected_batch_update(seq![0x3fu8, 0x00u8], 12, 6, 3, true)
            == (Ok(()), seq![0xffu8, 0x01u8])
    ) by (compute_only);
}

/// A witness that a valid prefix is followed by an unreadable index.
pub proof fn witness_out_of_range_after_prefix()
    ensures
        expected_batch_update(seq![0x00u8], 8, 6, 4, true)
            == (Err(BitmapError::IndexOutOfRange), seq![0x00u8]),
{
    assert(
        expected_batch_update(seq![0x00u8], 8, 6, 4, true)
            == (Err(BitmapError::IndexOutOfRange), seq![0x00u8])
    ) by (compute_only);
}

/// A witness that a conflict takes precedence over a later unreadable index.
pub proof fn witness_conflict_before_out_of_range()
    ensures
        expected_batch_update(seq![0x03u8], 8, 0, 9, false)
            == (Err(BitmapError::AlreadyFree), seq![0x03u8]),
        expected_batch_update(seq![0x03u8], 8, 1, 9, true)
            == (Err(BitmapError::AlreadyAllocated), seq![0x03u8]),
{
    assert(
        expected_batch_update(seq![0x03u8], 8, 0, 9, false)
            == (Err(BitmapError::AlreadyFree), seq![0x03u8])
    ) by (compute_only);
    assert(
        expected_batch_update(seq![0x03u8], 8, 1, 9, true)
            == (Err(BitmapError::AlreadyAllocated), seq![0x03u8])
    ) by (compute_only);
}

/// A witness that `u32::MAX` starts with zero count succeed and with two blocks fail.
pub proof fn witness_u32_max_boundary_requests()
    ensures
        expected_batch_update(seq![0x03u8], 8, u32::MAX, 0, true)
            == (Ok(()), seq![0x03u8]),
        expected_batch_update(seq![0x03u8], 8, u32::MAX, 2, false)
            == (Err(BitmapError::IndexOutOfRange), seq![0x03u8]),
{
    assert(
        expected_batch_update(seq![0x03u8], 8, u32::MAX, 0, true)
            == (Ok(()), seq![0x03u8])
    ) by (compute_only);
    assert(
        expected_batch_update(seq![0x03u8], 8, u32::MAX, 2, false)
            == (Err(BitmapError::IndexOutOfRange), seq![0x03u8])
    ) by (compute_only);
}

} // verus!
