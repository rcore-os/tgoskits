//! Kani harnesses for the address arithmetic, half-open range, and page iterator
//! contracts. They prove the `usize` (64-bit) instances behind `#[cfg(kani)]`.

use crate::{AddrRange, DynPageIter, PageIter, align_down, align_offset, align_up, is_aligned};

#[kani::proof]
fn alignment_helpers_match_u128_quotient_and_remainder() {
    let addr: usize = kani::any();
    let align: usize = kani::any();
    kani::assume(align.is_power_of_two());

    let addr = addr as u128;
    let align = align as u128;
    let remainder = addr % align;
    let addr_usize = addr as usize;
    let align_usize = align as usize;

    assert_eq!(align_offset(addr_usize, align_usize) as u128, remainder);
    assert_eq!(
        align_down(addr_usize, align_usize) as u128,
        addr - remainder
    );
    assert_eq!(is_aligned(addr_usize, align_usize), remainder == 0);

    kani::cover!(remainder == 0, "aligned_remainder_zero");
    kani::cover!(remainder != 0, "unaligned_remainder_nonzero");
}

#[kani::proof]
fn align_up_matches_ceiling_when_representable() {
    let addr: usize = kani::any();
    let align: usize = kani::any();
    kani::assume(align.is_power_of_two());

    let addr = addr as u128;
    let align = align as u128;
    let remainder = addr % align;
    let ceiling = if remainder == 0 {
        addr
    } else {
        addr + (align - remainder)
    };
    kani::assume(ceiling <= usize::MAX as u128);

    let result = align_up(addr as usize, align as usize);
    assert_eq!(result as u128, ceiling);
    assert!(result as u128 >= addr);
    assert!(is_aligned(result, align as usize));

    kani::cover!(remainder != 0, "round_up_when_unaligned");
    kani::cover!(
        addr == usize::MAX as u128 & !(align - 1),
        "highest_aligned_address_unchanged"
    );
}

#[kani::proof]
fn align_up_highest_aligned_address_is_unchanged() {
    let align: usize = kani::any();
    kani::assume(align.is_power_of_two());
    let address = usize::MAX & !(align - 1);

    assert_eq!(align_up(address, align), address);
}

#[kani::proof]
fn addr_range_try_new_matches_endpoint_order() {
    let start: usize = kani::any();
    let end: usize = kani::any();

    match AddrRange::<usize>::try_new(start, end) {
        Some(range) => {
            assert!(start <= end);
            assert_eq!(range.start, start);
            assert_eq!(range.end, end);
        }
        None => assert!(start > end),
    }
    assert_eq!(
        AddrRange::<usize>::try_new(start, end).is_some(),
        start <= end
    );

    kani::cover!(start < end, "start_before_end");
    kani::cover!(start == end, "empty_range");
    kani::cover!(start > end, "start_after_end");
}

#[kani::proof]
fn addr_range_try_from_start_size_checks_overflow() {
    let start: usize = kani::any();
    let size: usize = kani::any();
    let mathematical_end = start as u128 + size as u128;

    match AddrRange::<usize>::try_from_start_size(start, size) {
        Some(range) => {
            assert_eq!(range.start, start);
            assert_eq!(range.end as u128, mathematical_end);
            assert!(mathematical_end <= usize::MAX as u128);
        }
        None => assert!(mathematical_end > usize::MAX as u128),
    }

    kani::cover!(start == usize::MAX && size == 0, "max_start_zero_size");
    kani::cover!(
        start == usize::MAX && size == 1,
        "max_start_one_size_overflow"
    );
    kani::cover!(
        start < usize::MAX && mathematical_end > usize::MAX as u128,
        "small_start_size_overflow"
    );
}

#[kani::proof]
fn addr_range_membership_and_overlap_match_set_semantics() {
    let a_start: usize = kani::any();
    let a_end: usize = kani::any();
    let b_start: usize = kani::any();
    let b_end: usize = kani::any();
    let address: usize = kani::any();
    kani::assume(a_start <= a_end);
    kani::assume(b_start <= b_end);

    let a = AddrRange::<usize>::try_new(a_start, a_end).unwrap();
    let b = AddrRange::<usize>::try_new(b_start, b_end).unwrap();

    assert_eq!(a.contains(address), a_start <= address && address < a_end);
    let intersect = a_start.max(b_start) < a_end.min(b_end);
    assert_eq!(a.overlaps(b), intersect);
    assert_eq!(a.overlaps(b), b.overlaps(a));

    if a_start == a_end {
        assert!(!a.contains(address));
        assert!(!a.overlaps(b));
    }

    kani::cover!(
        a_start < b_start && b_start == b_end && b_end < a_end,
        "empty_range_inside_nonempty_range"
    );
    kani::cover!(a_end == b_start, "endpoints_touch");
    kani::cover!(intersect, "overlapping_ranges");
}

fn check_fixed_page_iter<const PAGE_SIZE: usize>() {
    assert!(PAGE_SIZE.is_power_of_two());
    let start: usize = kani::any();
    let end: usize = kani::any();
    let constructed = PageIter::<PAGE_SIZE, usize>::new(start, end);
    let aligned = start % PAGE_SIZE == 0 && end % PAGE_SIZE == 0;
    assert_eq!(constructed.is_some(), aligned);

    if let Some(mut iter) = constructed {
        assert_eq!(iter.start, start);
        assert_eq!(iter.end, end);
        let result = iter.next();
        if start < end {
            assert_eq!(result, Some(start));
            assert_eq!(iter.start, start + PAGE_SIZE);
            assert_eq!(iter.end, end);
        } else {
            assert_eq!(result, None);
            assert_eq!(iter.start, start);
            assert_eq!(iter.end, end);
        }
        if iter.start >= iter.end {
            assert_eq!(iter.next(), None);
            assert_eq!(iter.next(), None);
        }
    }

    kani::cover!(start < end && aligned, "nonempty_aligned_range");
    kani::cover!(start == end && aligned, "empty_aligned_range");
    kani::cover!(!aligned, "unaligned_bounds");
}

#[kani::proof]
fn page_iter_4k_construction_and_one_step() {
    check_fixed_page_iter::<{ crate::PAGE_SIZE_4K }>();
}

#[kani::proof]
fn page_iter_2m_construction_and_one_step() {
    check_fixed_page_iter::<{ crate::PAGE_SIZE_2M }>();
}

#[kani::proof]
fn page_iter_1g_construction_and_one_step() {
    check_fixed_page_iter::<{ crate::PAGE_SIZE_1G }>();
}

#[kani::proof]
fn page_iter_rejects_invalid_page_sizes() {
    let start: usize = kani::any();
    let end: usize = kani::any();
    assert!(PageIter::<0, usize>::new(start, end).is_none());
    assert!(PageIter::<3, usize>::new(start, end).is_none());
    assert!(PageIter::<4097, usize>::new(start, end).is_none());
}

#[kani::proof]
fn dyn_page_iter_construction_and_one_step() {
    let start: usize = kani::any();
    let end: usize = kani::any();
    let page_size: usize = kani::any();
    let constructed = DynPageIter::<usize>::new(start, end, page_size);
    let valid = page_size.is_power_of_two();
    let aligned = valid && start % page_size == 0 && end % page_size == 0;
    assert_eq!(constructed.is_some(), aligned);

    if let Some(mut iter) = constructed {
        assert_eq!(iter.start, start);
        assert_eq!(iter.end, end);
        assert_eq!(iter.page_size, page_size);
        let result = iter.next();
        if start < end {
            assert_eq!(result, Some(start));
            assert_eq!(iter.start, start + page_size);
            assert_eq!(iter.end, end);
        } else {
            assert_eq!(result, None);
            assert_eq!(iter.start, start);
            assert_eq!(iter.end, end);
        }
        if iter.start >= iter.end {
            assert_eq!(iter.next(), None);
            assert_eq!(iter.next(), None);
        }
    }

    kani::cover!(
        valid && start < end && aligned,
        "valid_nonempty_aligned_range"
    );
    kani::cover!(!valid, "invalid_page_size");
    kani::cover!(page_size == 1 && start < end, "one_byte_page_nonempty");
}
