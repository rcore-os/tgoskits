//! Mathematical views, specifications, and lemmas for the single-gap search.
//!
//! Proof notes identify the reviewed obligations, but label presence does not prove that a
//! contract still expresses the intended mathematical property; changes to these definitions
//! and the production contracts remain subject to manual review.

use vstd::prelude::*;
#[cfg(verus_only)]
use vstd::std_specs::num::next_multiple_of;

verus! {

pub open spec fn request_is_valid(lower: usize, upper: usize, size: usize, align: usize) -> bool {
    size > 0
        && ax_memory_addr::verification::is_power_of_two(align)
        && (size as int) % (align as int) == 0
        && lower as int + size as int <= upper as int
}

pub open spec fn gap_search_new_accepts_exactly_valid_requests(
    lower: usize,
    upper: usize,
    size: usize,
    align: usize,
    result_is_some: bool,
) -> bool {
    request_is_valid(lower, upper, size, align) <==> result_is_some
}

pub open spec fn in_gap_candidate(
    lower: usize,
    upper: usize,
    range_start: usize,
    range_end: usize,
    size: usize,
    align: usize,
    x: int,
) -> bool {
    let l = vstd::math::max(lower as int, range_start as int);
    let u = vstd::math::min(upper as int, range_end as int);
    l <= x && x + size as int <= u && x % (align as int) == 0
}

pub open spec fn gap_search_returns_lowest_candidate(
    lower: usize,
    upper: usize,
    range_start: usize,
    range_end: usize,
    size: usize,
    align: usize,
    result: Option<usize>,
) -> bool {
    result is Some ==> {
        &&& in_gap_candidate(
            lower, upper, range_start, range_end, size, align, result->0 as int
        )
        &&& forall|y: int|
            #[trigger] in_gap_candidate(
                lower, upper, range_start, range_end, size, align, y
            ) ==> (result->0 as int) <= y
    }
}

pub open spec fn gap_search_none_implies_no_candidate(
    lower: usize,
    upper: usize,
    range_start: usize,
    range_end: usize,
    size: usize,
    align: usize,
    result: Option<usize>,
) -> bool {
    result is None ==> forall|y: int|
        #[trigger] in_gap_candidate(
            lower, upper, range_start, range_end, size, align, y
        ) ==> false
}

pub proof fn lemma_next_multiple_props(x: int, align: int)
    requires
        x >= 0,
        align > 0,
    ensures
        next_multiple_of(x, align) >= x,
        next_multiple_of(x, align) % align == 0,
        forall|y: int| y >= x && #[trigger] (y % align) == 0 ==> y >= next_multiple_of(x, align),
{
    ax_memory_addr::verification::lemma_next_multiple_props(x, align);
}

} // verus!
