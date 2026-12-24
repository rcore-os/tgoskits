//! Mathematical views, specifications, and lemmas for address alignment,
//! half-open ranges, and page iterators.

#[cfg(verus_only)]
use core::cmp::Ordering::{Equal, Greater, Less};

use vstd::prelude::*;
#[cfg(verus_only)]
use vstd::{
    arithmetic::{div_mod::*, mul::*, power::pow, power2::*},
    layout::unsigned_int_max_values,
    std_specs::cmp::{OrdSpec, PartialOrdSpec},
    std_specs::num::next_multiple_of,
};

verus! {


pub open spec fn is_power_of_two(value: usize) -> bool {
    value != 0 && (value & ((value - 1) as usize)) == 0
}


pub open spec fn alignment_helpers_match_u128_quotient_and_remainder(
    addr: usize,
    align: usize,
    offset: usize,
    down: usize,
    aligned: bool,
) -> bool {
    is_power_of_two(align)
        ==> offset as int == alignment_offset(addr, align)
            && down as int == align_down_value(addr, align)
            && aligned == (alignment_offset(addr, align) == 0)
}

pub open spec fn align_down_matches_remainder(addr: usize, align: usize, result: usize) -> bool {
    is_power_of_two(align) ==> result as int == align_down_value(addr, align)
}

pub open spec fn align_offset_matches_remainder(addr: usize, align: usize, result: usize) -> bool {
    is_power_of_two(align) ==> result as int == alignment_offset(addr, align)
}

pub open spec fn is_aligned_matches_remainder_zero(
    addr: usize,
    align: usize,
    result: bool,
) -> bool {
    is_power_of_two(align) ==> result == (alignment_offset(addr, align) == 0)
}

pub open spec fn align_up_matches_ceiling_when_representable(
    addr: usize,
    align: usize,
    result: usize,
) -> bool {
    is_power_of_two(align) && align_up_value(addr, align) <= usize::MAX as int
        ==> result as int == align_up_value(addr, align)
            && result as int >= addr as int
            && alignment_offset(result, align) == 0
}

pub open spec fn alignment_offset(addr: usize, align: usize) -> int
    recommends
        is_power_of_two(align),
{
    (addr as int) % (align as int)
}

pub open spec fn align_down_value(addr: usize, align: usize) -> int
    recommends
        is_power_of_two(align),
{
    (addr as int) - alignment_offset(addr, align)
}

pub open spec fn align_up_value(addr: usize, align: usize) -> int
    recommends
        is_power_of_two(align),
{
    next_multiple_of(addr as int, align as int)
}

pub proof fn lemma_align_mask_mod(addr: usize, align: usize)
    requires
        is_power_of_two(align),
    ensures
        (addr & ((align - 1) as usize)) as int == (addr as int) % (align as int),
{
    assert((addr & ((align - 1) as usize)) as int == (addr as int) % (align as int)) by (bit_vector)
        requires
            align != 0,
            (align & ((align - 1) as usize)) == 0,
    ;
}

pub proof fn lemma_align_down_mask(addr: usize, align: usize)
    requires
        is_power_of_two(align),
    ensures
        (addr & !((align - 1) as usize)) as int == align_down_value(addr, align),
{
    assert((addr & !((align - 1) as usize)) == addr - (addr & ((align - 1) as usize))) by (bit_vector)
        requires
            align != 0,
            (align & ((align - 1) as usize)) == 0,
    ;
    lemma_align_mask_mod(addr, align);
    assert((addr & !((align - 1) as usize)) as int == align_down_value(addr, align));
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
                            lemma_mul_is_commutative(x / align + 1, align);
                            lemma_mul_is_commutative(qy, align);
                            assert(align * (x / align + 1) <= align * qy);
                            assert(nm <= y);
                            assert(false);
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

pub proof fn lemma_align_up_mask(addr: usize, align: usize, shifted: usize)
    requires
        is_power_of_two(align),
        shifted as int == (addr as int) + (align as int) - 1,
        (shifted as int) <= usize::MAX as int,
    ensures
        (shifted & !((align - 1) as usize)) as int == align_up_value(addr, align),
{
    let low: usize = (align - 1) as usize;
    lemma_align_down_mask(shifted, align);
    lemma_align_mask_mod(shifted, align);
    let rem: int = (shifted as int) % (align as int);
    let a: int = addr as int;
    let al: int = align as int;
    let r: int = a % al;
    assert(a >= 0 && al > 0);
    assert(0 <= r < al) by {
        lemma_remainder_upper(a, al);
        lemma_remainder_lower(a, al);
    }
    lemma_fundamental_div_mod(a, al);
    if r == 0 {
        assert(shifted as int == a + al - 1);
        assert(a == al * (a / al));
        assert(shifted as int == (a / al) * al + (al - 1)) by (nonlinear_arith)
            requires
                shifted as int == a + al - 1,
                a == al * (a / al),
        ;
        assert(0 <= al - 1 < al);
        lemma_fundamental_div_mod_converse_mod(shifted as int, al, a / al, al - 1);
        assert(rem == al - 1);
        assert(shifted as int - rem == a);
        assert(align_up_value(addr, align) == a);
    } else {
        assert(1 <= r < al);
        assert(shifted as int == (a / al + 1) * al + (r - 1)) by (nonlinear_arith)
            requires
                shifted as int == a + al - 1,
                a == al * (a / al) + r,
        ;
        assert(0 <= r - 1 < al);
        lemma_fundamental_div_mod_converse_mod(shifted as int, al, a / al + 1, r - 1);
        assert(rem == r - 1);
        assert(shifted as int - rem == a + al - r);
        assert(align_up_value(addr, align) == a + al - r);
    }
    assert((shifted & !low) as int == align_up_value(addr, align));
}

pub proof fn lemma_power_of_two_is_pow2(value: usize)
    requires
        is_power_of_two(value),
    ensures
        is_pow2(value as int),
    decreases value as int,
{
    reveal(is_pow2);
    if value == 1 {
        assert(is_pow2(1int));
    } else {
        let low: usize = (value - 1) as usize;
        assert((value & 1usize) == 0usize) by (bit_vector)
            requires
                value != 0,
                value != 1,
                low == ((value - 1) as usize),
                (value & low) == 0,
        ;
        let half: usize = (value / 2) as usize;
        assert((half & ((half - 1) as usize)) == 0usize) by (bit_vector)
            requires
                value != 0,
                (value & 1usize) == 0usize,
                (value & low) == 0,
                low == ((value - 1) as usize),
                half == ((value / 2) as usize),
        ;
        lemma_power_of_two_is_pow2(half);
        assert((half as int) < (value as int));
        assert((value & 1usize) as int == (value as int) % 2) by (bit_vector);
        assert(value as int % 2 == 0);
        assert(value as int / 2 == half as int);
        assert(is_pow2(value as int));
    }
}

pub proof fn lemma_align_power_of_two_divides_max_plus_one(align: usize)
    requires
        is_power_of_two(align),
    ensures
        ((usize::MAX as int) + 1) % (align as int) == 0,
{
    lemma_power_of_two_is_pow2(align);
    broadcast use is_pow2_equiv;
    let exp = choose|i: nat| pow(2, i) == align as int;
    assert(pow(2, exp) == align as int);
    lemma_pow2(exp);
    assert(align as int == pow2(exp));
    let bits: nat = usize::BITS as nat;
    unsigned_int_max_values();
    assert(exp < bits) by {
        if exp >= bits {
            if exp == bits {
                assert(pow2(exp) == pow2(bits));
            } else {
                lemma_pow2_strictly_increases(bits, exp);
            }
            assert(pow2(exp) > usize::MAX as int);
            assert(align as int <= usize::MAX as int);
            assert(false);
        }
    }
    assert((usize::MAX as int) + 1 == (pow2(bits) as int)) by {
        assert(usize::MAX as nat == pow2(bits) - 1);
    }
    let rest: nat = (bits - exp) as nat;
    assert(exp + rest == bits);
    lemma_pow2_adds(exp, rest);
    assert(pow2(bits) == pow2(exp) * pow2(rest));
    assert((usize::MAX as int) + 1 == (align as int) * (pow2(rest) as int));
    assert(pow2(rest) > 0) by {
        lemma_pow2_pos(rest);
    }
    lemma_mul_is_commutative(pow2(rest) as int, align as int);
    assert((usize::MAX as int) + 1 == (pow2(rest) as int) * (align as int));
    lemma_mod_multiples_basic(pow2(rest) as int, align as int);
    assert(((usize::MAX as int) + 1) % (align as int) == 0);
}

pub open spec fn align_up_safe(addr: usize, align: usize) -> bool {
    is_power_of_two(align)
        && (addr as int) + (align as int) - 1 <= usize::MAX as int
        && align_up_value(addr, align) <= usize::MAX as int
}

pub proof fn lemma_align_up_safe_from_ceiling(addr: usize, align: usize)
    requires
        is_power_of_two(align),
        align_up_value(addr, align) <= usize::MAX as int,
    ensures
        align_up_safe(addr, align),
{
    let a: int = addr as int;
    let al: int = align as int;
    let r: int = a % al;
    assert(al > 0);
    assert(0 <= r < al) by {
        lemma_remainder_upper(a, al);
        lemma_remainder_lower(a, al);
    }
    lemma_fundamental_div_mod(a, al);
    lemma_align_power_of_two_divides_max_plus_one(align);
    let k: int = ((usize::MAX as int) + 1) / al;
    assert(((usize::MAX as int) + 1) % al == 0);
    assert((usize::MAX as int) + 1 == al * k) by {
        lemma_fundamental_div_mod((usize::MAX as int) + 1, al);
        assert(((usize::MAX as int) + 1) % al == 0);
    }
    if r == 0 {
        assert(align_up_value(addr, align) == a);
        if a / al >= k {
            assert(a >= al * k) by (nonlinear_arith)
                requires
                    a == al * (a / al),
                    k <= a / al,
                    al > 0,
            ;
            assert(a >= (usize::MAX as int) + 1);
        }
        assert(a / al <= k - 1);
        assert(a + al - 1 <= usize::MAX as int) by (nonlinear_arith)
            requires
                a == al * (a / al),
                a / al <= k - 1,
                al > 0,
                (usize::MAX as int) + 1 == al * k,
        ;
    } else {
        assert(align_up_value(addr, align) == a + al - r);
        assert(a + al - r <= usize::MAX as int);
        assert(a + al - r == al * (a / al + 1)) by (nonlinear_arith)
            requires
                a == al * (a / al) + r,
        ;
        if a / al + 1 >= k {
            assert(a + al - r >= al * k) by (nonlinear_arith)
                requires
                    a + al - r == al * (a / al + 1),
                    k <= a / al + 1,
                    al > 0,
            ;
            assert(a + al - r >= (usize::MAX as int) + 1);
        }
        assert(a / al + 1 <= k - 1);
        assert(a + al - 1 <= usize::MAX as int) by (nonlinear_arith)
            requires
                a + al - r == al * (a / al + 1),
                a / al + 1 <= k - 1,
                al > 0,
                (usize::MAX as int) + 1 == al * k,
                r >= 1,
        ;
    }
    assert(align_up_safe(addr, align));
}


pub open spec fn highest_aligned_address(align: usize) -> usize {
    (usize::MAX & !((align - 1) as usize)) as usize
}

pub open spec fn align_up_highest_aligned_address_is_unchanged(
    addr: usize,
    align: usize,
    result: usize,
) -> bool {
    is_power_of_two(align) && addr == highest_aligned_address(align)
        ==> result == addr
}

proof fn lemma_and_not_low_clears(value: usize, low: usize)
    ensures
        ((value & !low) & low) == 0usize,
{
    assert(((value & !low) & low) == 0usize) by (bit_vector);
}

pub proof fn lemma_align_up_highest_unchanged(align: usize)
    requires
        is_power_of_two(align),
    ensures
        highest_aligned_address(align) as int <= usize::MAX as int,
        align_up_value(highest_aligned_address(align), align)
            == highest_aligned_address(align) as int,
{
    let low: usize = (align - 1) as usize;
    let top: usize = usize::MAX & !low;
    lemma_and_not_low_clears(usize::MAX, low);
    assert((top & low) == 0usize);
    lemma_align_mask_mod(top, align);
    assert((top as int) % (align as int) == 0);
    assert(top == highest_aligned_address(align));
    assert(align_up_value(top, align) == top as int);
}

pub open spec fn addr_to_usize<A: core::convert::Into<usize>>(a: A) -> int {
    let v: usize = <A as vstd::std_specs::convert::IntoSpec<usize>>::into_spec(a);
    v as int
}

pub open spec fn ordering_is_le(order: Option<core::cmp::Ordering>) -> bool {
    match order {
        Some(core::cmp::Ordering::Less | core::cmp::Ordering::Equal) => true,
        _ => false,
    }
}

pub open spec fn addr_order_matches<A: core::convert::Into<usize> + core::cmp::Ord>(
    a: A,
    b: A,
) -> bool {
    ordering_is_le(a.partial_cmp_spec(&b)) <==> (addr_to_usize(a) <= addr_to_usize(b))
}

pub open spec fn addr_ordering_consistent<A: core::convert::Into<usize> + core::cmp::Ord>() -> bool {
    <A as vstd::std_specs::cmp::PartialOrdSpec>::obeys_partial_cmp_spec()
        && <A as vstd::std_specs::cmp::OrdSpec>::obeys_cmp_spec()
        && forall|a: A, b: A|
            #![trigger a.cmp_spec(&b)]
            match a.cmp_spec(&b) {
                core::cmp::Ordering::Less => addr_to_usize(a) < addr_to_usize(b),
                core::cmp::Ordering::Equal => addr_to_usize(a) == addr_to_usize(b),
                core::cmp::Ordering::Greater => addr_to_usize(a) > addr_to_usize(b),
            }
        && forall|a: A, b: A|
            #![trigger a.partial_cmp_spec(&b)]
            a.partial_cmp_spec(&b) == Some(a.cmp_spec(&b))
}

pub proof fn lemma_addr_le_matches<A: core::convert::Into<usize> + core::cmp::Ord>(
    a: A,
    b: A,
)
    requires
        addr_ordering_consistent::<A>(),
    ensures
        ordering_is_le(a.partial_cmp_spec(&b)) <==> (addr_to_usize(a) <= addr_to_usize(b)),
{
    let p = a.partial_cmp_spec(&b);
    let c = a.cmp_spec(&b);
    assert(p == Some(c));
    assert(match c {
        core::cmp::Ordering::Less => addr_to_usize(a) < addr_to_usize(b),
        core::cmp::Ordering::Equal => addr_to_usize(a) == addr_to_usize(b),
        core::cmp::Ordering::Greater => addr_to_usize(a) > addr_to_usize(b),
    });
    match c {
        core::cmp::Ordering::Less => {
            assert(ordering_is_le(p));
        },
        core::cmp::Ordering::Equal => {
            assert(ordering_is_le(p));
        },
        core::cmp::Ordering::Greater => {
            assert(!ordering_is_le(p));
        },
    }
}

pub open spec fn addr_range_try_new_matches_endpoint_order<A>(
    start: A,
    end: A,
    result_is_some: bool,
) -> bool
where
    A: core::convert::Into<usize> + core::cmp::Ord,
{
    result_is_some <==> (addr_to_usize(start) <= addr_to_usize(end))
}

pub open spec fn usize_to_addr<A: core::convert::From<usize>>(value: usize) -> A {
    <usize as vstd::std_specs::convert::IntoSpec<A>>::into_spec(value)
}

pub open spec fn addr_conversion_consistent<A>(
) -> bool
where
    A: core::convert::Into<usize> + core::convert::From<usize>,
{
    <A as vstd::std_specs::convert::IntoSpec<usize>>::obeys_into_spec()
        && <usize as vstd::std_specs::convert::IntoSpec<A>>::obeys_into_spec()
        && forall|v: usize|
            #[trigger] addr_to_usize(usize_to_addr::<A>(v)) == v as int
        && forall|a: A|
            #[trigger] usize_to_addr::<A>(addr_usize(a)) == a
}

pub open spec fn addr_laws<A>() -> bool
where
    A: core::convert::Into<usize> + core::convert::From<usize> + core::cmp::Ord,
{
    addr_conversion_consistent::<A>() && addr_ordering_consistent::<A>()
}

pub open spec fn checked_add_matches<A: core::convert::Into<usize>>(
    a: A,
    rhs: usize,
    result: Option<A>,
) -> bool {
    let x: int = addr_to_usize(a);
    if x + rhs as int <= crate::verification::usize_max_as_int() {
        result is Some && addr_to_usize(result->0) == x + rhs as int
    } else {
        result is None
    }
}

pub open spec fn usize_max_as_int() -> int {
    usize::MAX as int
}

pub open spec fn addr_usize<A: core::convert::Into<usize>>(a: A) -> usize {
    <A as vstd::std_specs::convert::IntoSpec<usize>>::into_spec(a)
}

pub open spec fn into_usize_obeys<U: core::convert::Into<usize>>() -> bool {
    <U as vstd::std_specs::convert::IntoSpec<usize>>::obeys_into_spec()
}

pub open spec fn checked_sub_matches<A: core::convert::Into<usize>>(
    a: A,
    rhs: usize,
    result: Option<A>,
) -> bool {
    let x: int = addr_to_usize(a);
    if x >= rhs as int {
        result is Some && addr_to_usize(result->0) == x - rhs as int
    } else {
        result is None
    }
}

pub open spec fn checked_sub_addr_matches<A: core::convert::Into<usize>>(
    a: A,
    b: A,
    result: Option<usize>,
) -> bool {
    let x: int = addr_to_usize(a);
    let y: int = addr_to_usize(b);
    if x >= y {
        result is Some && result->0 as int == x - y
    } else {
        result is None
    }
}

pub open spec fn sub_addr_matches<A: core::convert::Into<usize>>(
    a: A,
    b: A,
    result: usize,
) -> bool {
    addr_to_usize(a) >= addr_to_usize(b)
        ==> result as int == addr_to_usize(a) - addr_to_usize(b)
}

pub open spec fn wrapping_sub_value(x: int, y: int) -> int {
    if x >= y {
        x - y
    } else {
        x + (crate::verification::usize_max_as_int() + 1) - y
    }
}

pub open spec fn wrapping_sub_addr_matches<A: core::convert::Into<usize>>(
    a: A,
    b: A,
    result: usize,
) -> bool {
    result as int == wrapping_sub_value(addr_to_usize(a), addr_to_usize(b))
}

pub open spec fn addr_align_offset_matches<A: core::convert::Into<usize>>(
    a: A,
    align: usize,
    result: usize,
) -> bool {
    is_power_of_two(align) ==> result as int == addr_to_usize(a) % (align as int)
}

pub open spec fn addr_alignment_offset<A: core::convert::Into<usize>>(
    a: A,
    align: usize,
) -> int {
    addr_to_usize(a) % (align as int)
}

pub open spec fn addr_align_down_matches<A: core::convert::Into<usize>>(
    a: A,
    align: usize,
    result: A,
) -> bool {
    is_power_of_two(align) ==> addr_to_usize(result) == addr_to_usize(a)
        - addr_alignment_offset(a, align)
}

pub open spec fn addr_is_aligned_matches<A: core::convert::Into<usize>>(
    a: A,
    align: usize,
    result: bool,
) -> bool {
    is_power_of_two(align) ==> result == (addr_alignment_offset(a, align) == 0)
}

pub open spec fn addr_align_up_matches<A: core::convert::Into<usize>>(
    a: A,
    align: usize,
    result: A,
) -> bool {
    is_power_of_two(align) && align_up_value(addr_usize(a), align) <= usize::MAX as int
        ==> addr_to_usize(result) == align_up_value(addr_usize(a), align)
}

pub open spec fn addr_range_is_empty_matches<A: core::convert::Into<usize>>(
    start: A,
    end: A,
    result: bool,
) -> bool {
    result <==> (addr_to_usize(start) >= addr_to_usize(end))
}

pub open spec fn addr_range_size_matches<A: core::convert::Into<usize>>(
    start: A,
    end: A,
    result: usize,
) -> bool {
    addr_to_usize(start) <= addr_to_usize(end)
        ==> result as int == addr_to_usize(end) - addr_to_usize(start)
}

pub open spec fn ordering_is_lt(order: Option<core::cmp::Ordering>) -> bool {
    match order {
        Some(core::cmp::Ordering::Less) => true,
        _ => false,
    }
}

pub proof fn lemma_addr_lt_matches<A: core::convert::Into<usize> + core::cmp::Ord>(
    a: A,
    b: A,
)
    requires
        addr_ordering_consistent::<A>(),
    ensures
        ordering_is_lt(a.partial_cmp_spec(&b)) <==> (addr_to_usize(a) < addr_to_usize(b)),
{
    let p = a.partial_cmp_spec(&b);
    let c = a.cmp_spec(&b);
    assert(p == Some(c));
    assert(match c {
        core::cmp::Ordering::Less => addr_to_usize(a) < addr_to_usize(b),
        core::cmp::Ordering::Equal => addr_to_usize(a) == addr_to_usize(b),
        core::cmp::Ordering::Greater => addr_to_usize(a) > addr_to_usize(b),
    });
    match c {
        core::cmp::Ordering::Less => {
            assert(ordering_is_lt(p));
        },
        core::cmp::Ordering::Equal => {
            assert(!ordering_is_lt(p));
        },
        core::cmp::Ordering::Greater => {
            assert(!ordering_is_lt(p));
        },
    }
}

pub open spec fn addr_range_try_from_start_size_accepts(
    start_value: int,
    size: usize,
    result_is_some: bool,
) -> bool {
    result_is_some <==> (start_value + size as int <= usize::MAX as int)
}

pub open spec fn addr_range_try_from_start_size_end(
    start_value: int,
    size: usize,
    end_value: int,
) -> bool {
    end_value == start_value + size as int
}

pub open spec fn addr_range_contains_matches_membership<A>(
    start: A,
    end: A,
    addr: A,
    result: bool,
) -> bool
where
    A: core::convert::Into<usize> + core::cmp::Ord,
{
    result <==> (addr_to_usize(start) <= addr_to_usize(addr)
        && addr_to_usize(addr) < addr_to_usize(end))
}

pub open spec fn addr_range_overlaps_matches_set_semantics<A>(
    a_start: A,
    a_end: A,
    b_start: A,
    b_end: A,
    result: bool,
) -> bool
where
    A: core::convert::Into<usize> + core::cmp::Ord,
{
    result <==> (vstd::math::max(addr_to_usize(a_start), addr_to_usize(b_start))
        < vstd::math::min(addr_to_usize(a_end), addr_to_usize(b_end)))
}

pub open spec fn option_addr_value<A: core::convert::Into<usize>>(value: Option<A>) -> int {
    if value is Some {
        addr_to_usize(value->0)
    } else {
        0
    }
}

pub open spec fn page_iter_state_valid(
    start_value: int,
    end_value: int,
    page_size: usize,
) -> bool {
    if is_power_of_two(page_size) {
        start_value % (page_size as int) == 0 && end_value % (page_size as int) == 0
    } else {
        false
    }
}

pub open spec fn page_iter_new_accepts(
    page_size: usize,
    start_value: int,
    end_value: int,
    result_is_some: bool,
) -> bool {
    if is_power_of_two(page_size) {
        result_is_some <==> (start_value % (page_size as int) == 0
            && end_value % (page_size as int) == 0)
    } else {
        !result_is_some
    }
}

pub open spec fn page_iter_step(
    old_start_value: int,
    old_end_value: int,
    new_start_value: int,
    new_end_value: int,
    page_size: usize,
    result_is_some: bool,
    result_value: int,
) -> bool {
    if old_start_value < old_end_value {
        result_is_some
            && result_value == old_start_value
            && new_start_value == old_start_value + page_size as int
            && new_end_value == old_end_value
    } else {
        !result_is_some
            && new_start_value == old_start_value
            && new_end_value == old_end_value
    }
}

pub open spec fn page_iter_next_preserves_state(
    old_start_value: int,
    old_end_value: int,
    new_start_value: int,
    new_end_value: int,
    page_size: usize,
) -> bool {
    page_iter_state_valid(old_start_value, old_end_value, page_size)
        ==> page_iter_state_valid(new_start_value, new_end_value, page_size)
}

pub open spec fn page_iter_next_postcondition(
    conversion_consistent: bool,
    ordering_consistent: bool,
    old_start_value: int,
    old_end_value: int,
    new_start_value: int,
    new_end_value: int,
    page_size: usize,
    result_is_some: bool,
    result_value: int,
) -> bool {
    conversion_consistent && ordering_consistent
        && page_iter_state_valid(old_start_value, old_end_value, page_size)
        ==> page_iter_step(
                old_start_value,
                old_end_value,
                new_start_value,
                new_end_value,
                page_size,
                result_is_some,
                result_value,
            )
            && page_iter_next_preserves_state(
                old_start_value,
                old_end_value,
                new_start_value,
                new_end_value,
                page_size,
            )
}

pub proof fn lemma_next_page_fits(start_value: int, end_value: int, page_size: int)
    requires
        page_size > 0,
        start_value >= 0,
        end_value >= 0,
        start_value % page_size == 0,
        end_value % page_size == 0,
        start_value < end_value,
    ensures
        start_value + page_size <= end_value,
{
    let qs = start_value / page_size;
    let qe = end_value / page_size;
    lemma_fundamental_div_mod(start_value, page_size);
    lemma_fundamental_div_mod(end_value, page_size);
    assert(start_value == qs * page_size);
    assert(end_value == qe * page_size);
    assert(qs < qe) by (nonlinear_arith)
        requires
            page_size > 0,
            start_value == qs * page_size,
            end_value == qe * page_size,
            start_value < end_value,
    ;
    assert(qs + 1 <= qe);
    assert(start_value + page_size == (qs + 1) * page_size) by (nonlinear_arith)
        requires
            start_value == qs * page_size,
    ;
    lemma_mul_inequality(qs + 1, qe, page_size);
    assert((qs + 1) * page_size <= qe * page_size);
}

pub proof fn lemma_aligned_add_page_preserves_alignment(value: int, page_size: int)
    requires
        page_size > 0,
        value % page_size == 0,
    ensures
        (value + page_size) % page_size == 0,
{
    lemma_fundamental_div_mod(value, page_size);
    let q = value / page_size;
    assert(value == page_size * q + value % page_size);
    assert(value == page_size * q);
    assert(value + page_size == page_size * (q + 1)) by (nonlinear_arith)
        requires
            value == page_size * q,
    ;
    lemma_mul_is_commutative(page_size, q + 1);
    assert(value + page_size == (q + 1) * page_size);
    lemma_mod_multiples_basic(q + 1, page_size);
    assert((value + page_size) % page_size == 0);
}


pub proof fn lemma_is_power_of_two_1() ensures is_power_of_two(1) {
    assert((1usize & ((1usize - 1) as usize)) == 0) by (bit_vector);
}

pub proof fn lemma_is_power_of_two_4k() ensures is_power_of_two(0x1000) {
    assert((0x1000usize & ((0x1000usize - 1) as usize)) == 0) by (bit_vector);
}

pub proof fn lemma_is_power_of_two_2m() ensures is_power_of_two(0x20_0000) {
    assert((0x20_0000usize & ((0x20_0000usize - 1) as usize)) == 0) by (bit_vector);
}

pub proof fn lemma_is_power_of_two_1g() ensures is_power_of_two(0x4000_0000) {
    assert((0x4000_0000usize & ((0x4000_0000usize - 1) as usize)) == 0) by (bit_vector);
}

pub proof fn lemma_is_not_power_of_two_3() ensures !is_power_of_two(3) {
    assert((3usize & ((3usize - 1) as usize)) != 0) by (bit_vector);
}

pub proof fn lemma_is_not_power_of_two_4097() ensures !is_power_of_two(4097) {
    assert((4097usize & ((4097usize - 1) as usize)) != 0) by (bit_vector);
}

pub proof fn lemma_is_not_power_of_two_0x1001() ensures !is_power_of_two(0x1001) {
    assert((0x1001usize & ((0x1001usize - 1) as usize)) != 0) by (bit_vector);
}


pub proof fn lemma_usize_addr_laws()
    ensures
        addr_conversion_consistent::<usize>(),
        addr_ordering_consistent::<usize>(),
{
    assert(addr_conversion_consistent::<usize>()) by {
        assert forall|v: usize|
            #[trigger] addr_to_usize(usize_to_addr::<usize>(v)) == v as int by {
            assert(usize_to_addr::<usize>(v) == v);
        }
        assert forall|a: usize|
            #[trigger] usize_to_addr::<usize>(addr_usize(a)) == a by {
            assert(addr_usize(a) == a);
            assert(usize_to_addr::<usize>(a) == a);
        }
    }
    assert(addr_ordering_consistent::<usize>()) by {
        assert forall|a: usize, b: usize|
            #![trigger a.cmp_spec(&b)]
            match a.cmp_spec(&b) {
                core::cmp::Ordering::Less => addr_to_usize(a) < addr_to_usize(b),
                core::cmp::Ordering::Equal => addr_to_usize(a) == addr_to_usize(b),
                core::cmp::Ordering::Greater => addr_to_usize(a) > addr_to_usize(b),
            } by {
            let c = a.cmp_spec(&b);
            if a < b {
                assert(c is Less);
            } else if a > b {
                assert(c is Greater);
            } else {
                assert(c is Equal);
            }
            assert(addr_to_usize(a) == a as int);
            assert(addr_to_usize(b) == b as int);
        }
        assert forall|a: usize, b: usize|
            #![trigger a.partial_cmp_spec(&b)]
            a.partial_cmp_spec(&b) == Some(a.cmp_spec(&b)) by {
            let c = a.cmp_spec(&b);
            if a < b {
                assert(c is Less);
                assert(a.partial_cmp_spec(&b) == Some(core::cmp::Ordering::Less));
            } else if a > b {
                assert(c is Greater);
                assert(a.partial_cmp_spec(&b) == Some(core::cmp::Ordering::Greater));
            } else {
                assert(c is Equal);
                assert(a.partial_cmp_spec(&b) == Some(core::cmp::Ordering::Equal));
            }
        }
    }
}

pub proof fn witness_a1_aligned_remainder_zero() {
    let addr: usize = 0x1000;
    let align: usize = 0x1000;
    lemma_is_power_of_two_4k();
    lemma_align_mask_mod(addr, align);
    lemma_align_down_mask(addr, align);
    assert(alignment_offset(addr, align) == 0);
    assert(align_down_value(addr, align) == addr as int);
    assert(is_aligned_matches_remainder_zero(addr, align, true));
    assert(align_offset_matches_remainder(addr, align, 0));
}

pub proof fn witness_a1_unaligned_remainder_nonzero() {
    let addr: usize = 0x1234;
    let align: usize = 0x1000;
    lemma_is_power_of_two_4k();
    lemma_align_mask_mod(addr, align);
    lemma_align_down_mask(addr, align);
    assert(alignment_offset(addr, align) == 0x234);
    assert(align_down_value(addr, align) == 0x1000);
    assert(is_aligned_matches_remainder_zero(addr, align, false));
    assert(align_offset_matches_remainder(addr, align, 0x234));
}

pub proof fn witness_a2_round_up_when_unaligned() {
    let addr: usize = 0x1001;
    let align: usize = 0x1000;
    lemma_is_power_of_two_4k();
    lemma_align_up_safe_from_ceiling(addr, align);
    lemma_align_up_mask(addr, align, 0x2000);
    assert(align_up_value(addr, align) == 0x2000);
    assert(align_up_value(addr, align) <= usize::MAX as int);
    assert(is_power_of_two(align) && align_up_value(addr, align) <= usize::MAX as int);
}

pub proof fn witness_a2_highest_aligned_address_unchanged() {
    let align: usize = 0x1000;
    lemma_is_power_of_two_4k();
    lemma_align_up_highest_unchanged(align);
    let address: usize = highest_aligned_address(align);
    assert(align_up_value(address, align) == address as int);
    assert(align_up_highest_aligned_address_is_unchanged(address, align, address));
}

pub proof fn witness_a3_align_up_highest_aligned_unchanged() {
    let align: usize = 0x1000;
    lemma_is_power_of_two_4k();
    let address: usize = usize::MAX & !((align - 1) as usize);
    assert(address == highest_aligned_address(align));
    lemma_align_up_highest_unchanged(align);
    assert(align_up_value(address, align) == address as int);
    assert(align_up_highest_aligned_address_is_unchanged(address, align, address));
}

pub proof fn witness_a4_start_before_end() {
    let start: usize = 0x1000;
    let end: usize = 0x2000;
    assert(addr_to_usize(start) <= addr_to_usize(end));
    assert(addr_range_try_new_matches_endpoint_order(start, end, true));
}

pub proof fn witness_a4_empty_range() {
    let start: usize = 0x1000;
    let end: usize = 0x1000;
    assert(addr_to_usize(start) <= addr_to_usize(end));
    assert(addr_range_try_new_matches_endpoint_order(start, end, true));
}

pub proof fn witness_a4_start_after_end() {
    let start: usize = 0x2000;
    let end: usize = 0x1000;
    assert(addr_to_usize(start) > addr_to_usize(end));
    assert(addr_range_try_new_matches_endpoint_order(start, end, false));
}

pub proof fn witness_a5_max_start_zero_size() {
    let start: usize = usize::MAX;
    let size: usize = 0;
    assert(start as int + size as int <= usize::MAX as int);
    assert(addr_range_try_from_start_size_accepts(start as int, size, true));
    assert(addr_range_try_from_start_size_end(start as int, size, start as int));
}

pub proof fn witness_a5_max_start_one_size_overflow() {
    let start: usize = usize::MAX;
    let size: usize = 1;
    assert(start as int + size as int > usize::MAX as int);
    assert(addr_range_try_from_start_size_accepts(start as int, size, false));
}

pub proof fn witness_a5_small_start_size_overflow() {
    let start: usize = 0x1000;
    let size: usize = usize::MAX;
    assert(start as int + size as int > usize::MAX as int);
    assert(addr_range_try_from_start_size_accepts(start as int, size, false));
}

pub proof fn witness_a6_empty_range_inside_nonempty_range() {
    let a_start: usize = 0x1000;
    let a_end: usize = 0x3000;
    let b_start: usize = 0x2000;
    let b_end: usize = 0x2000;
    assert(a_start < b_start && b_start == b_end && b_end < a_end);
    assert(addr_range_contains_matches_membership(b_start, b_end, 0x2000, false));
    assert(addr_range_overlaps_matches_set_semantics(a_start, a_end, b_start, b_end, false));
}

pub proof fn witness_a6_endpoints_touch() {
    let a_start: usize = 0x1000;
    let a_end: usize = 0x2000;
    let b_start: usize = 0x2000;
    let b_end: usize = 0x3000;
    assert(addr_range_overlaps_matches_set_semantics(a_start, a_end, b_start, b_end, false));
}

pub proof fn witness_a6_overlapping_ranges() {
    let a_start: usize = 0x1000;
    let a_end: usize = 0x2000;
    let b_start: usize = 0x1800;
    let b_end: usize = 0x2800;
    assert(vstd::math::max(a_start as int, b_start as int)
        < vstd::math::min(a_end as int, b_end as int));
    assert(addr_range_overlaps_matches_set_semantics(a_start, a_end, b_start, b_end, true));
    assert(addr_range_overlaps_matches_set_semantics(b_start, b_end, a_start, a_end, true));
}

pub proof fn witness_a7_nonempty_aligned_range() {
    let page: usize = 0x1000;
    lemma_is_power_of_two_4k();
    assert(page_iter_new_accepts(page, 0x1000, 0x3000, true));
    assert(page_iter_step(0x1000, 0x3000, 0x2000, 0x3000, page, true, 0x1000));
    assert(page_iter_next_preserves_state(0x1000, 0x3000, 0x2000, 0x3000, page));
}

pub proof fn witness_a7_empty_aligned_range() {
    let page: usize = 0x1000;
    lemma_is_power_of_two_4k();
    assert(page_iter_new_accepts(page, 0x1000, 0x1000, true));
    assert(page_iter_step(0x1000, 0x1000, 0x1000, 0x1000, page, false, 0));
}

pub proof fn witness_a7_unaligned_bounds() {
    let page: usize = 0x1000;
    lemma_is_power_of_two_4k();
    assert(!page_iter_new_accepts(page, 0x1001, 0x3000, true));
    assert(page_iter_new_accepts(page, 0x1001, 0x3000, false));
}

pub proof fn witness_a8_nonempty_aligned_range() {
    let page: usize = 0x20_0000;
    lemma_is_power_of_two_2m();
    assert(page_iter_new_accepts(page, 0x20_0000, 0x60_0000, true));
    assert(page_iter_step(0x20_0000, 0x60_0000, 0x40_0000, 0x60_0000, page, true, 0x20_0000));
}

pub proof fn witness_a8_empty_aligned_range() {
    let page: usize = 0x20_0000;
    lemma_is_power_of_two_2m();
    assert(page_iter_new_accepts(page, 0x20_0000, 0x20_0000, true));
    assert(page_iter_step(0x20_0000, 0x20_0000, 0x20_0000, 0x20_0000, page, false, 0));
}

pub proof fn witness_a8_unaligned_bounds() {
    let page: usize = 0x20_0000;
    lemma_is_power_of_two_2m();
    assert(!page_iter_new_accepts(page, 0x20_0001, 0x60_0000, true));
    assert(page_iter_new_accepts(page, 0x20_0001, 0x60_0000, false));
}

pub proof fn witness_a9_nonempty_aligned_range() {
    let page: usize = 0x4000_0000;
    lemma_is_power_of_two_1g();
    assert(page_iter_new_accepts(page, 0x4000_0000, 0xC000_0000, true));
    assert(page_iter_step(0x4000_0000, 0xC000_0000, 0x8000_0000, 0xC000_0000, page, true, 0x4000_0000));
}

pub proof fn witness_a9_empty_aligned_range() {
    let page: usize = 0x4000_0000;
    lemma_is_power_of_two_1g();
    assert(page_iter_new_accepts(page, 0x4000_0000, 0x4000_0000, true));
    assert(page_iter_step(0x4000_0000, 0x4000_0000, 0x4000_0000, 0x4000_0000, page, false, 0));
}

pub proof fn witness_a9_unaligned_bounds() {
    let page: usize = 0x4000_0000;
    lemma_is_power_of_two_1g();
    assert(!page_iter_new_accepts(page, 0x4000_0001, 0xC000_0000, true));
    assert(page_iter_new_accepts(page, 0x4000_0001, 0xC000_0000, false));
}

pub proof fn witness_a10_rejects_invalid_page_sizes() {
    assert(!is_power_of_two(0));
    lemma_is_not_power_of_two_3();
    lemma_is_not_power_of_two_4097();
    assert(page_iter_new_accepts(0, 0, 0x1000, false));
    assert(page_iter_new_accepts(3, 0, 0x1000, false));
    assert(page_iter_new_accepts(4097, 0, 0x1000, false));
    assert(addr_range_try_new_matches_endpoint_order(0usize, 0usize, true));
}

pub proof fn witness_a11_valid_nonempty_aligned_range() {
    let page: usize = 0x1000;
    lemma_is_power_of_two_4k();
    assert(page_iter_new_accepts(page, 0x1000, 0x3000, true));
    assert(page_iter_step(0x1000, 0x3000, 0x2000, 0x3000, page, true, 0x1000));
}

pub proof fn witness_a11_invalid_page_size() {
    let page: usize = 0x1001;
    lemma_is_not_power_of_two_0x1001();
    assert(page_iter_new_accepts(page, 0x1000, 0x3000, false));
}

pub proof fn witness_a11_one_byte_page_nonempty() {
    let page: usize = 1;
    lemma_is_power_of_two_1();
    assert(page_iter_new_accepts(page, 0x1000, 0x1002, true));
    assert(page_iter_step(0x1000, 0x1002, 0x1001, 0x1002, page, true, 0x1000));
}

pub proof fn witness_exhausted_reads_twice() {
    let page: usize = 0x1000;
    assert(page_iter_step(0x1000, 0x1000, 0x1000, 0x1000, page, false, 0));
    assert(page_iter_step(0x1000, 0x1000, 0x1000, 0x1000, page, false, 0));
    let one_byte: usize = 1;
    assert(page_iter_step(0x1000, 0x1000, 0x1000, 0x1000, one_byte, false, 0));
    assert(page_iter_step(0x1000, 0x1000, 0x1000, 0x1000, one_byte, false, 0));
}


// ---------------------------------------------------------------------------
// Concrete wrapper address views and std-spec bridges
// ---------------------------------------------------------------------------

pub open spec fn virt_addr_value(a: crate::VirtAddr) -> int {
    a.0 as int
}

pub open spec fn phys_addr_value(a: crate::PhysAddr) -> int {
    a.0 as int
}

pub open spec fn make_virt_addr(v: usize) -> crate::VirtAddr {
    crate::VirtAddr(v)
}

pub open spec fn make_phys_addr(v: usize) -> crate::PhysAddr {
    crate::PhysAddr(v)
}

#[cfg(verus_only)]
impl vstd::std_specs::convert::FromSpecImpl<usize> for crate::VirtAddr {
    open spec fn obeys_from_spec() -> bool {
        true
    }

    open spec fn from_spec(v: usize) -> Self {
        make_virt_addr(v)
    }
}

#[cfg(verus_only)]
impl vstd::std_specs::convert::FromSpecImpl<crate::VirtAddr> for usize {
    open spec fn obeys_from_spec() -> bool {
        true
    }

    open spec fn from_spec(a: crate::VirtAddr) -> Self {
        virt_addr_value(a) as usize
    }
}

#[cfg(verus_only)]
impl vstd::std_specs::convert::FromSpecImpl<usize> for crate::PhysAddr {
    open spec fn obeys_from_spec() -> bool {
        true
    }

    open spec fn from_spec(v: usize) -> Self {
        make_phys_addr(v)
    }
}

#[cfg(verus_only)]
impl vstd::std_specs::convert::FromSpecImpl<crate::PhysAddr> for usize {
    open spec fn obeys_from_spec() -> bool {
        true
    }

    open spec fn from_spec(a: crate::PhysAddr) -> Self {
        phys_addr_value(a) as usize
    }
}

#[cfg(verus_only)]
impl vstd::std_specs::cmp::PartialEqSpecImpl for crate::VirtAddr {
    open spec fn obeys_eq_spec() -> bool {
        true
    }

    open spec fn eq_spec(&self, other: &Self) -> bool {
        virt_addr_value(*self) == virt_addr_value(*other)
    }
}

#[cfg(verus_only)]
impl vstd::std_specs::cmp::PartialOrdSpecImpl for crate::VirtAddr {
    open spec fn obeys_partial_cmp_spec() -> bool {
        true
    }

    open spec fn partial_cmp_spec(&self, other: &Self) -> Option<core::cmp::Ordering> {
        if virt_addr_value(*self) < virt_addr_value(*other) {
            Some(core::cmp::Ordering::Less)
        } else if virt_addr_value(*self) > virt_addr_value(*other) {
            Some(core::cmp::Ordering::Greater)
        } else {
            Some(core::cmp::Ordering::Equal)
        }
    }
}

#[cfg(verus_only)]
impl vstd::std_specs::cmp::OrdSpecImpl for crate::VirtAddr {
    open spec fn obeys_cmp_spec() -> bool {
        true
    }

    open spec fn cmp_spec(&self, other: &Self) -> core::cmp::Ordering {
        if virt_addr_value(*self) < virt_addr_value(*other) {
            core::cmp::Ordering::Less
        } else if virt_addr_value(*self) > virt_addr_value(*other) {
            core::cmp::Ordering::Greater
        } else {
            core::cmp::Ordering::Equal
        }
    }
}

#[cfg(verus_only)]
impl vstd::std_specs::cmp::PartialEqSpecImpl for crate::PhysAddr {
    open spec fn obeys_eq_spec() -> bool {
        true
    }

    open spec fn eq_spec(&self, other: &Self) -> bool {
        phys_addr_value(*self) == phys_addr_value(*other)
    }
}

#[cfg(verus_only)]
impl vstd::std_specs::cmp::PartialOrdSpecImpl for crate::PhysAddr {
    open spec fn obeys_partial_cmp_spec() -> bool {
        true
    }

    open spec fn partial_cmp_spec(&self, other: &Self) -> Option<core::cmp::Ordering> {
        if phys_addr_value(*self) < phys_addr_value(*other) {
            Some(core::cmp::Ordering::Less)
        } else if phys_addr_value(*self) > phys_addr_value(*other) {
            Some(core::cmp::Ordering::Greater)
        } else {
            Some(core::cmp::Ordering::Equal)
        }
    }
}

#[cfg(verus_only)]
impl vstd::std_specs::cmp::OrdSpecImpl for crate::PhysAddr {
    open spec fn obeys_cmp_spec() -> bool {
        true
    }

    open spec fn cmp_spec(&self, other: &Self) -> core::cmp::Ordering {
        if phys_addr_value(*self) < phys_addr_value(*other) {
            core::cmp::Ordering::Less
        } else if phys_addr_value(*self) > phys_addr_value(*other) {
            core::cmp::Ordering::Greater
        } else {
            core::cmp::Ordering::Equal
        }
    }
}

pub proof fn lemma_virt_addr_laws()
    ensures
        addr_conversion_consistent::<crate::VirtAddr>(),
        addr_ordering_consistent::<crate::VirtAddr>(),
        addr_laws::<crate::VirtAddr>(),
{
    assert(addr_conversion_consistent::<crate::VirtAddr>()) by {
        assert forall|v: usize|
            #[trigger] addr_to_usize(usize_to_addr::<crate::VirtAddr>(v)) == v as int by {
            assert(usize_to_addr::<crate::VirtAddr>(v) == make_virt_addr(v));
            assert(addr_to_usize(make_virt_addr(v)) == v as int);
        }
        assert forall|a: crate::VirtAddr|
            #[trigger] usize_to_addr::<crate::VirtAddr>(addr_usize(a)) == a by {
            assert(addr_usize(a) == a.0);
            assert(usize_to_addr::<crate::VirtAddr>(a.0) == make_virt_addr(a.0));
            assert(make_virt_addr(a.0) == a);
        }
    }
    assert(addr_ordering_consistent::<crate::VirtAddr>()) by {
        assert forall|a: crate::VirtAddr, b: crate::VirtAddr|
            #![trigger a.cmp_spec(&b)]
            match a.cmp_spec(&b) {
                core::cmp::Ordering::Less => addr_to_usize(a) < addr_to_usize(b),
                core::cmp::Ordering::Equal => addr_to_usize(a) == addr_to_usize(b),
                core::cmp::Ordering::Greater => addr_to_usize(a) > addr_to_usize(b),
            } by {
            assert(addr_to_usize(a) == virt_addr_value(a));
            assert(addr_to_usize(b) == virt_addr_value(b));
        }
        assert forall|a: crate::VirtAddr, b: crate::VirtAddr|
            #![trigger a.partial_cmp_spec(&b)]
            a.partial_cmp_spec(&b) == Some(a.cmp_spec(&b)) by {
            assert(addr_to_usize(a) == virt_addr_value(a));
            assert(addr_to_usize(b) == virt_addr_value(b));
        }
    }
    assert(addr_laws::<crate::VirtAddr>());
}

pub proof fn lemma_virt_addr_numeric(v: usize)
    ensures
        virt_addr_value(make_virt_addr(v)) == v as int,
        addr_to_usize(make_virt_addr(v)) == v as int,
{
    lemma_virt_addr_laws();
    assert(usize_to_addr::<crate::VirtAddr>(v) == make_virt_addr(v));
    assert(addr_to_usize(make_virt_addr(v)) == v as int);
}

pub proof fn lemma_phys_addr_laws()
    ensures
        addr_conversion_consistent::<crate::PhysAddr>(),
        addr_ordering_consistent::<crate::PhysAddr>(),
        addr_laws::<crate::PhysAddr>(),
{
    assert(addr_conversion_consistent::<crate::PhysAddr>()) by {
        assert forall|v: usize|
            #[trigger] addr_to_usize(usize_to_addr::<crate::PhysAddr>(v)) == v as int by {
            assert(usize_to_addr::<crate::PhysAddr>(v) == make_phys_addr(v));
            assert(addr_to_usize(make_phys_addr(v)) == v as int);
        }
        assert forall|a: crate::PhysAddr|
            #[trigger] usize_to_addr::<crate::PhysAddr>(addr_usize(a)) == a by {
            assert(addr_usize(a) == a.0);
            assert(usize_to_addr::<crate::PhysAddr>(a.0) == make_phys_addr(a.0));
            assert(make_phys_addr(a.0) == a);
        }
    }
    assert(addr_ordering_consistent::<crate::PhysAddr>()) by {
        assert forall|a: crate::PhysAddr, b: crate::PhysAddr|
            #![trigger a.cmp_spec(&b)]
            match a.cmp_spec(&b) {
                core::cmp::Ordering::Less => addr_to_usize(a) < addr_to_usize(b),
                core::cmp::Ordering::Equal => addr_to_usize(a) == addr_to_usize(b),
                core::cmp::Ordering::Greater => addr_to_usize(a) > addr_to_usize(b),
            } by {
            assert(addr_to_usize(a) == phys_addr_value(a));
            assert(addr_to_usize(b) == phys_addr_value(b));
        }
        assert forall|a: crate::PhysAddr, b: crate::PhysAddr|
            #![trigger a.partial_cmp_spec(&b)]
            a.partial_cmp_spec(&b) == Some(a.cmp_spec(&b)) by {
            assert(addr_to_usize(a) == phys_addr_value(a));
            assert(addr_to_usize(b) == phys_addr_value(b));
        }
    }
    assert(addr_laws::<crate::PhysAddr>());
}

pub proof fn witness_virt_addr_view_and_order()
    ensures
        addr_laws::<crate::VirtAddr>(),
{
    lemma_virt_addr_laws();
    make_virt_addr(0x1000);
    make_virt_addr(usize::MAX);
}

pub proof fn witness_phys_addr_view_and_order()
    ensures
        addr_laws::<crate::PhysAddr>(),
{
    lemma_phys_addr_laws();
    make_phys_addr(0x1000);
    make_phys_addr(usize::MAX);
}

pub proof fn witness_virt_addr_checked_arithmetic() {
    let zero = make_virt_addr(0);
    let one = make_virt_addr(1);
    let max = make_virt_addr(usize::MAX);
    assert(checked_add_matches(zero, 0, Some(zero)));
    assert(checked_add_matches(max, 1, None));
    assert(checked_sub_matches(zero, 1, None));
    assert(checked_sub_matches(max, usize::MAX, Some(zero)));
    assert(checked_sub_addr_matches(zero, one, None));
    assert(checked_sub_addr_matches(max, zero, Some(usize::MAX)));
    assert(sub_addr_matches(max, zero, usize::MAX));
    assert(wrapping_sub_addr_matches(zero, one, usize::MAX));
    assert(wrapping_sub_addr_matches(make_virt_addr(5), one, 4));
    assert(checked_sub_addr_matches(make_virt_addr(5), one, Some(4)));
    assert(sub_addr_matches(make_virt_addr(5), one, 4));
    assert(addr_range_size_matches(
        make_virt_addr(1),
        make_virt_addr(5),
        4,
    ));
}

pub proof fn witness_virt_addr_alignment() {
    let page: usize = crate::PAGE_SIZE_4K;
    let aligned = make_virt_addr(0x1000);
    let unaligned = make_virt_addr(0x1234);
    lemma_is_power_of_two_4k();
    assert(addr_align_offset_matches(unaligned, page, 0x234));
    assert(addr_align_down_matches(unaligned, page, make_virt_addr(0x1000)));
    assert(addr_align_up_matches(unaligned, page, make_virt_addr(0x2000)));
    assert(addr_is_aligned_matches(aligned, page, true));
    assert(addr_is_aligned_matches(unaligned, page, false));
}

pub proof fn witness_phys_addr_alignment() {
    let page: usize = crate::PAGE_SIZE_4K;
    let aligned = make_phys_addr(0x1000);
    let unaligned = make_phys_addr(0x1234);
    lemma_is_power_of_two_4k();
    assert(addr_align_offset_matches(unaligned, page, 0x234));
    assert(addr_align_down_matches(unaligned, page, make_phys_addr(0x1000)));
    assert(addr_align_up_matches(unaligned, page, make_phys_addr(0x2000)));
    assert(addr_is_aligned_matches(aligned, page, true));
    assert(addr_is_aligned_matches(unaligned, page, false));
}

pub proof fn witness_phys_addr_checked_arithmetic() {
    let zero = make_phys_addr(0);
    let one = make_phys_addr(1);
    let max = make_phys_addr(usize::MAX);
    assert(checked_add_matches(zero, 0, Some(zero)));
    assert(checked_add_matches(max, 1, None));
    assert(checked_sub_matches(zero, 1, None));
    assert(checked_sub_matches(max, usize::MAX, Some(zero)));
    assert(checked_sub_addr_matches(zero, one, None));
    assert(checked_sub_addr_matches(max, zero, Some(usize::MAX)));
    assert(sub_addr_matches(max, zero, usize::MAX));
    assert(wrapping_sub_addr_matches(zero, one, usize::MAX));
}

} // verus!
