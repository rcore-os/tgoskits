"""Reviewed Kani obligations for 64-bit usize addresses, ranges and page iterators."""

from _verification_manifest import HarnessRequirement, PackageRequirements


_FIXED_PAGE_COVERS = ("nonempty_aligned_range", "empty_aligned_range", "unaligned_bounds")
_FIXED_PAGE_ASSUMPTIONS = "No order or alignment restriction on endpoints; two further reads only if exhausted."

PACKAGE = PackageRequirements(
    package="ax-memory-addr",
    crate_name="ax_memory_addr",
    source_root="memory/memory_addr",
    harnesses=(
        HarnessRequirement(
            "verification::alignment_helpers_match_u128_quotient_and_remainder",
            domain="Every usize address and alignment; offset, round-down and alignment predicate against u128 arithmetic.",
            assumptions="Alignment is a nonzero power of two.",
            covers=("aligned_remainder_zero", "unaligned_remainder_nonzero"),
        ),
        HarnessRequirement(
            "verification::align_up_matches_ceiling_when_representable",
            domain="Every usize address and alignment with a representable mathematical ceiling.",
            assumptions="Alignment is a nonzero power of two and the u128 ceiling is at most usize::MAX.",
            covers=("round_up_when_unaligned", "highest_aligned_address_unchanged"),
        ),
        HarnessRequirement(
            "verification::align_up_highest_aligned_address_is_unchanged",
            domain="Highest aligned address usize::MAX & !(align - 1) for every usize alignment.",
            assumptions="Alignment is a nonzero power of two.",
        ),
        HarnessRequirement(
            "verification::addr_range_try_new_matches_endpoint_order",
            domain="All usize start and end pairs for half-open range construction.",
            assumptions="None; equal and reversed endpoints included.",
            covers=("start_before_end", "empty_range", "start_after_end"),
        ),
        HarnessRequirement(
            "verification::addr_range_try_from_start_size_checks_overflow",
            domain="All usize start and size pairs; compare the endpoint with the u128 sum.",
            assumptions="None; zero size and unrepresentable endpoints included.",
            covers=("max_start_zero_size", "max_start_one_size_overflow", "small_start_size_overflow"),
        ),
        HarnessRequirement(
            "verification::addr_range_membership_and_overlap_match_set_semantics",
            domain="Two half-open usize ranges and any usize address; membership, nonempty intersection and symmetry.",
            assumptions="Each start is at most its end; either range may be empty.",
            covers=("empty_range_inside_nonempty_range", "endpoints_touch", "overlapping_ranges"),
        ),
        HarnessRequirement(
            "verification::page_iter_4k_construction_and_one_step",
            domain="All usize endpoint pairs; 4 KiB PageIter construction and one step.",
            assumptions=_FIXED_PAGE_ASSUMPTIONS,
            covers=_FIXED_PAGE_COVERS,
        ),
        HarnessRequirement(
            "verification::page_iter_2m_construction_and_one_step",
            domain="All usize endpoint pairs; 2 MiB PageIter construction and one step.",
            assumptions=_FIXED_PAGE_ASSUMPTIONS,
            covers=_FIXED_PAGE_COVERS,
        ),
        HarnessRequirement(
            "verification::page_iter_1g_construction_and_one_step",
            domain="All usize endpoint pairs; 1 GiB PageIter construction and one step.",
            assumptions=_FIXED_PAGE_ASSUMPTIONS,
            covers=_FIXED_PAGE_COVERS,
        ),
        HarnessRequirement(
            "verification::page_iter_rejects_invalid_page_sizes",
            domain="All usize endpoint pairs; PageIter construction with fixed page sizes 0, 3 and 4097 bytes.",
            assumptions="None on endpoints; only those three invalid sizes are instantiated.",
        ),
        HarnessRequirement(
            "verification::dyn_page_iter_construction_and_one_step",
            domain="All usize start, end and page size triples; DynPageIter construction and one step.",
            assumptions="None; invalid page sizes included, with two further reads only if exhausted.",
            covers=("valid_nonempty_aligned_range", "invalid_page_size", "one_byte_page_nonempty"),
        ),
    ),
)
