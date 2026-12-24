"""Reviewed Kani and Verus obligations for generic page-table map planning."""

from _verification_manifest import HarnessRequirement, PackageRequirements, PropertyRequirement


_APPROVED_GEOMETRIES = (
    "4 KiB with LEVEL_BITS [9, 9, 9] and 16 KiB with LEVEL_BITS [11, 11, 11, 11], "
    "both with STRICT_ADDRESS_WIDTH = false and 64-bit usize (`usize::BITS == 64`)."
)

PACKAGE = PackageRequirements(
    package="page-table-generic",
    crate_name="page_table_generic",
    source_root="memory/page-table-generic",
    harnesses=(
        HarnessRequirement(
            "kani_verification::mapping_config_4k_l3",
            domain="All 64-bit virtual starts, physical starts and lengths for the 4 KiB three-level geometry; compare mapping_config acceptance, error kind and raw exclusive end.",
            assumptions="None; zero length, unaligned starts, rounded-size overflow and rounded-end overflow are included.",
            covers=("accepts_partial_page", "rounded_size_overflow", "rounded_end_overflow"),
        ),
        HarnessRequirement(
            "kani_verification::mapping_config_16k_l4",
            domain="All 64-bit virtual starts, physical starts and lengths for the 16 KiB four-level geometry; compare mapping_config acceptance, error kind and raw exclusive end.",
            assumptions="None; zero length, unaligned starts, rounded-size overflow and rounded-end overflow are included.",
            covers=("accepts_partial_page", "rounded_size_overflow", "rounded_end_overflow"),
        ),
        HarnessRequirement(
            "kani_verification::single_level_traversal_4k_l3",
            domain="Arbitrary page-aligned starts and 1..=2 MiB request length at level 2 of the 4 KiB geometry; observe at most two chunks, selection, child bounds and returned callback error.",
            assumptions="Starts are page aligned and bounded so advances fit; length is at most the current 2 MiB span; observer callback never allocates or dereferences and returns NoMemory on one selected call.",
            unwind=4,
            covers=(
                "crosses_entry",
                "physical_misaligned_block_not_promoted",
                "raw_length_below_block",
                "callback_failure_stops",
            ),
        ),
        HarnessRequirement(
            "kani_verification::single_level_traversal_16k_l4",
            domain="Arbitrary page-aligned starts and 1..=64 GiB request length at level 3 of the 16 KiB geometry; observe at most two chunks, selection, child bounds and returned callback error.",
            assumptions="Starts are page aligned and bounded so advances fit; length is at most the current 64 GiB span; observer callback never allocates or dereferences and returns NoMemory on one selected call.",
            unwind=4,
            covers=(
                "crosses_entry",
                "physical_misaligned_block_not_promoted",
                "raw_length_below_block",
                "callback_failure_stops",
            ),
        ),
    ),
    properties=(
        PropertyRequirement(
            name="geometry_level_span",
            proof_note="geometry_level_span",
            production_functions=("page_table_generic::plan::level_size",),
            proof_entries=(
                "page_table_generic::verification::geometry_level_span_contract",
                "page_table_generic::verification::bits_sum",
                "page_table_generic::verification::level_span",
                "page_table_generic::verification::lemma_approved_level_span",
                "page_table_generic::verification::lemma_level_span_levels",
                "page_table_generic::verification::lemma_level_span_multiple",
                "page_table_generic::verification::lemma_approved_shift_bounds",
            ),
            domain="All valid levels of the two approved 64-bit non-strict geometries; return the exact byte span of page_size shifted by the suffix sum of LEVEL_BITS.",
            assumptions=_APPROVED_GEOMETRIES + " level is in 1..=LEVEL_BITS.len().",
        ),
        PropertyRequirement(
            name="mapping_request_validation",
            proof_note="mapping_request_validation",
            production_functions=("page_table_generic::plan::validate_mapping_request",),
            proof_entries=(
                "page_table_generic::verification::mapping_request_acceptance_contract",
                "page_table_generic::verification::mapping_request_valid",
                "page_table_generic::verification::rounded_page_size",
                "page_table_generic::verification::lemma_next_multiple_at_least",
                "page_table_generic::verification::lemma_remainder_props",
            ),
            domain="All 64-bit positive page sizes, starts and lengths; acceptance matches nonzero length, both starts page aligned, representable ceil(length/page_size)*page_size and representable rounded starts, and returns the raw end and rounded size.",
            assumptions="page_size > 0; no alignment or range restriction on starts or length; partial final pages are accepted.",
        ),
        PropertyRequirement(
            name="chunk_selection_matches_plan",
            proof_note="chunk_selection_matches_plan",
            production_functions=("page_table_generic::plan::decide_chunk",),
            proof_entries=(
                "page_table_generic::verification::chunk_decision_contract",
                "page_table_generic::verification::chunk_covered",
                "page_table_generic::verification::chunk_huge",
                "page_table_generic::verification::lemma_remainder_props",
            ),
            domain="All levels, positive spans, block limits, huge flags, virtual/physical starts and nonempty raw ends.",
            assumptions="level_size > 0 and vaddr < end_vaddr; huge requires level > 1, allow_huge, level <= max_block_level, raw coverage equal to the span and span-aligned physical start; virtual alignment follows from full raw coverage.",
        ),
        PropertyRequirement(
            name="chunk_walk_ordered_coverage",
            proof_note="chunk_walk_ordered_coverage",
            production_functions=("page_table_generic::plan::for_each_planned_chunk",),
            proof_entries=(
                "page_table_generic::verification::walk_ordered_coverage_contract",
                "page_table_generic::verification::planned_chunk_valid",
                "page_table_generic::verification::trace_ordered",
                "page_table_generic::verification::trace_end_vaddr",
                "page_table_generic::verification::trace_end_paddr",
                "page_table_generic::verification::chunk_advance",
                "page_table_generic::verification::chunk_next_vaddr",
                "page_table_generic::verification::chunk_next_paddr",
                "page_table_generic::verification::align_up_page",
                "page_table_generic::verification::chunk_rounded_vaddr_end",
                "page_table_generic::verification::traced_child_ranges_compose",
                "page_table_generic::verification::lemma_traced_child_ranges_compose",
                "page_table_generic::verification::lemma_divisible_by_product",
                "page_table_generic::verification::lemma_align_up_page_divisible",
            ),
            domain="All request lengths, addresses and valid levels on the approved geometries; successful chunks advance in ordered address order with preserved virtual/physical offset, exact huge eligibility and only final-segment padding, and the traced Table/leaf chunks satisfy the child-range composition relation: each interior chunk's rounded child end equals the next chunk start and the final chunk ends at the rounded request end while preserving both virtual and physical offsets.",
            assumptions=_APPROVED_GEOMETRIES + " start is page aligned, start <= end, and the observer callback has no preconditions; no request-length unwinding bound is used.",
        ),
        PropertyRequirement(
            name="chunk_walk_stops_on_error",
            proof_note="chunk_walk_stops_on_error",
            production_functions=("page_table_generic::plan::for_each_planned_chunk",),
            proof_entries=(
                "page_table_generic::verification::walk_error_trace_contract",
                "page_table_generic::verification::walk_outcome_is_callback",
                "page_table_generic::verification::trace_ordered",
                "page_table_generic::verification::planned_chunk_valid",
            ),
            domain="Callback failure and checked virtual/physical advance overflow during any approved geometry walk.",
            assumptions="The callback may return an error on any invocation; `callback_error` starts `None`, the callback error is stored there unchanged on the failing visit without a subsequent callback, and the completed visits form an ordered prefix followed by the attempted valid chunk.",
        ),
        PropertyRequirement(
            name="table_frames_counts_child_edges",
            proof_note="table_frames_counts_child_edges",
            production_functions=("page_table_generic::plan::table_frames",),
            proof_entries=(
                "page_table_generic::verification::table_frames_counts_contract",
                "page_table_generic::verification::table_frames_error_contract",
                "page_table_generic::verification::table_count",
                "page_table_generic::verification::lemma_approved_level_span",
                "page_table_generic::verification::lemma_table_count_step",
                "page_table_generic::verification::lemma_table_count_zero",
            ),
            domain="All valid levels and request lengths on the approved geometries; count one new frame per descended child table plus descendants, excluding the existing root.",
            assumptions=_APPROVED_GEOMETRIES + " virtual start is page aligned and start <= end; reuse is not modeled so the count is an upper bound; successful results equal the structural count and error results carry operands whose sum exceeds `usize::MAX`, so checked arithmetic rejects overflow instead of wrapping.",
        ),
    ),
)
