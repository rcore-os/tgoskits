//! Architecture-independent memory address types, page iterators, and
//! alignment helpers.
#![cfg_attr(not(test), no_std)]
#![doc = include_str!("../README.md")]

#[cfg(test)]
extern crate alloc;

#[cfg(feature = "verus")]
use vstd::prelude::*;

mod addr;
mod boundary;
mod iter;
mod range;
#[cfg(feature = "verus")]
pub mod verification;

pub use self::{
    addr::{MemoryAddr, PhysAddr, VirtAddr},
    boundary::PhysicalBoundary,
    iter::{DynPageIter, PageIter},
    range::{AddrRange, PhysAddrRange, VirtAddrRange},
};

/// The size of a 4K page (4096 bytes).
#[cfg_attr(feature = "verus", verus_verify)]
pub const PAGE_SIZE_4K: usize = 0x1000;

/// The size of a 2M page (2097152 bytes).
#[cfg_attr(feature = "verus", verus_verify)]
pub const PAGE_SIZE_2M: usize = 0x20_0000;

/// The size of a 1G page (1073741824 bytes).
#[cfg_attr(feature = "verus", verus_verify)]
pub const PAGE_SIZE_1G: usize = 0x4000_0000;

/// A [`PageIter`] for 4K pages.
pub type PageIter4K<A> = PageIter<PAGE_SIZE_4K, A>;

/// A [`PageIter`] for 2M pages.
pub type PageIter2M<A> = PageIter<PAGE_SIZE_2M, A>;

/// A [`PageIter`] for 1G pages.
pub type PageIter1G<A> = PageIter<PAGE_SIZE_1G, A>;

/// Checks whether a value is a nonzero power of two.
#[inline]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => ensures
            ret == crate::verification::is_power_of_two(value)
    )
)]
pub(crate) fn is_power_of_two(value: usize) -> bool {
    value != 0 && (value & (value - 1)) == 0
}

/// Align address downwards.
///
/// Returns the greatest `x` with alignment `align` so that `x <= addr`.
///
/// The alignment must be a power of two.
#[inline]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            crate::verification::is_power_of_two(align),
        ensures
            #[verifier::proof_note("alignment_helpers_match_u128_quotient_and_remainder")]
            crate::verification::align_down_matches_remainder(addr, align, ret),
    )
)]
pub const fn align_down(addr: usize, align: usize) -> usize {
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_align_down_mask(addr, align);
    }
    addr & !(align - 1)
}

/// Align address upwards.
///
/// Returns the smallest `x` with alignment `align` so that `x >= addr`.
///
/// The alignment must be a power of two.
#[inline]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            crate::verification::is_power_of_two(align),
            crate::verification::align_up_value(addr, align) <= usize::MAX as int,
        ensures
            #[verifier::proof_note("align_up_matches_ceiling_when_representable")]
            crate::verification::align_up_matches_ceiling_when_representable(addr, align, ret),
            #[verifier::proof_note("align_up_highest_aligned_address_is_unchanged")]
            crate::verification::align_up_highest_aligned_address_is_unchanged(addr, align, ret),
    )
)]
pub const fn align_up(addr: usize, align: usize) -> usize {
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_align_up_safe_from_ceiling(addr, align);
    }
    let shifted = addr + (align - 1);
    let result = shifted & !(align - 1);
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_align_up_mask(addr, align, shifted);
        crate::verification::lemma_next_multiple_props(addr as int, align as int);
        assert(result as int == crate::verification::align_up_value(addr, align));
        assert((result as int) % (align as int) == 0);
        assert(crate::verification::alignment_offset(result, align) == 0);
        if addr == crate::verification::highest_aligned_address(align) {
            crate::verification::lemma_align_up_highest_unchanged(align);
            assert(crate::verification::align_up_value(addr, align) == addr as int);
        }
    }
    result
}

/// Returns the offset of the address within the alignment.
///
/// Equivalent to `addr % align`, but the alignment must be a power of two.
#[inline]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            crate::verification::is_power_of_two(align),
        ensures
            #[verifier::proof_note("alignment_helpers_match_u128_quotient_and_remainder")]
            crate::verification::align_offset_matches_remainder(addr, align, ret),
    )
)]
pub const fn align_offset(addr: usize, align: usize) -> usize {
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_align_mask_mod(addr, align);
    }
    addr & (align - 1)
}

/// Checks whether the address has the demanded alignment.
///
/// Equivalent to `addr % align == 0`, but the alignment must be a power of two.
#[inline]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            crate::verification::is_power_of_two(align),
        ensures
            #[verifier::proof_note("alignment_helpers_match_u128_quotient_and_remainder")]
            crate::verification::is_aligned_matches_remainder_zero(addr, align, ret),
    )
)]
pub const fn is_aligned(addr: usize, align: usize) -> bool {
    align_offset(addr, align) == 0
}

/// Align address downwards to 4096 (bytes).
#[inline]
pub const fn align_down_4k(addr: usize) -> usize {
    align_down(addr, PAGE_SIZE_4K)
}

/// Align address upwards to 4096 (bytes).
#[inline]
pub const fn align_up_4k(addr: usize) -> usize {
    align_up(addr, PAGE_SIZE_4K)
}

/// Returns the offset of the address within a 4K-sized page.
#[inline]
pub const fn align_offset_4k(addr: usize) -> usize {
    align_offset(addr, PAGE_SIZE_4K)
}

/// Checks whether the address is 4K-aligned.
#[inline]
pub const fn is_aligned_4k(addr: usize) -> bool {
    is_aligned(addr, PAGE_SIZE_4K)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_keeps_zero_and_exact_page_boundaries() {
        assert_eq!(align_down(0, 4096), 0);
        assert_eq!(align_up(0, 4096), 0);
        assert_eq!(align_down(4096, 4096), 4096);
        assert_eq!(align_up(4096, 4096), 4096);
        assert_eq!(align_down(4097, 4096), 4096);
        assert_eq!(align_up(4097, 4096), 8192);
    }
}
