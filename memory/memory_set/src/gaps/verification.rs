//! Mathematical views, specifications, and lemmas for the single-gap search.
//!
//! Proof notes identify the reviewed obligations, but label presence does not prove that a
//! contract still expresses the intended mathematical property; changes to these definitions
//! and the production contracts remain subject to manual review.

use vstd::prelude::*;
#[cfg(verus_only)]
use vstd::{
    arithmetic::{div_mod::*, mul::*},
    std_specs::num::next_multiple_of,
};

verus! {

pub open spec fn is_power_of_two(value: usize) -> bool {
    value != 0 && (value & ((value - 1) as usize)) == 0
}

pub open spec fn request_is_valid(lower: usize, upper: usize, size: usize, align: usize) -> bool {
    size > 0
        && is_power_of_two(align)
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
    let nm = next_multiple_of(x, align);
    let r = x % align;
    assert(x == align * (x / align) + r) by {
        lemma_fundamental_div_mod(x, align);
    }
    if r == 0 {
        assert(nm == x);
        assert(nm % align == 0) by {
            lemma_mod_multiples_basic(x / align, align);
        }
    } else {
        assert(0 < r < align) by {
            lemma_remainder_upper(x, align);
            lemma_remainder_lower(x, align);
        }
        assert(nm == x + align - r);
        assert(nm >= x);
        assert(x + align - r == align * (x / align + 1)) by (nonlinear_arith)
            requires
                x == align * (x / align) + r,
        ;
        assert(nm == align * (x / align + 1));
        assert(nm % align == 0) by {
            lemma_mod_multiples_basic(x / align + 1, align);
        }
        assert forall|y: int| y >= x && #[trigger] (y % align) == 0 implies y >= nm by {
            if y < nm {
                assert(y <= x - r) by {
                    let qy = y / align;
                    assert(y == align * qy) by {
                        lemma_fundamental_div_mod(y, align);
                        lemma_mod_multiples_basic(qy, align);
                    }
                    assert(qy <= x / align) by {
                        if qy >= x / align + 1 {
                            lemma_mul_inequality(x / align + 1, qy, align);
                        }
                    }
                    lemma_mul_inequality(qy, x / align, align);
                    lemma_mul_is_commutative(qy, align);
                    lemma_mul_is_commutative(x / align, align);
                    assert(align * qy <= align * (x / align));
                    assert(y <= x - r) by (nonlinear_arith)
                        requires
                            y == align * qy,
                            align * qy <= align * (x / align),
                            x == align * (x / align) + r,
                    ;
                }
            }
        }
    }
}

} // verus!
