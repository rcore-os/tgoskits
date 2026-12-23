"""Reviewed single-gap properties; tree search and updates are outside their scope."""

from _verification_manifest import PackageRequirements, PropertyRequirement


_VALID_REQUEST = (
    "Positive size divisible by a nonzero power-of-two alignment and mathematical lower + size <= upper."
)

PACKAGE = PackageRequirements(
    package="ax-memory-set",
    crate_name="ax_memory_set",
    source_root="memory/memory_set",
    properties=(
        PropertyRequirement(
            name="gap_search_request_validation",
            proof_note="gap_search_request_validation",
            production_functions=(
                "ax_memory_set::gaps::search::GapSearch::new",
            ),
            proof_entries=(
                "ax_memory_set::gaps::verification::gap_search_new_accepts_exactly_valid_requests",
                "ax_memory_set::gaps::verification::request_is_valid",
                "ax_memory_set::gaps::search::is_power_of_two",
            ),
            domain="All 64-bit usize lower, upper, size and alignment values, including invalid requests.",
            assumptions="None; acceptance must be equivalent to: " + _VALID_REQUEST,
        ),
        PropertyRequirement(
            name="gap_search_returns_lowest_candidate",
            proof_note="gap_search_returns_lowest_candidate",
            production_functions=(
                "ax_memory_set::gaps::search::GapSearch::in_gap",
            ),
            proof_entries=(
                "ax_memory_set::gaps::verification::gap_search_returns_lowest_candidate",
                "ax_memory_set::gaps::verification::in_gap_candidate",
                "ax_memory_set::gaps::verification::lemma_next_multiple_props",
            ),
            domain="All 64-bit usize gap endpoints; Some must be the lowest aligned fit in the intersection.",
            assumptions=_VALID_REQUEST,
        ),
        PropertyRequirement(
            name="gap_search_none_implies_no_candidate",
            proof_note="gap_search_none_implies_no_candidate",
            production_functions=(
                "ax_memory_set::gaps::search::GapSearch::in_gap",
            ),
            proof_entries=(
                "ax_memory_set::gaps::verification::gap_search_none_implies_no_candidate",
                "ax_memory_set::gaps::verification::in_gap_candidate",
            ),
            domain="All 64-bit usize gap endpoints; None rules out any aligned fit, including on overflow.",
            assumptions=_VALID_REQUEST,
        ),
    ),
    exclusions=(
        "ax_memory_set::gaps::search::GapSearch::in_tree",
    ),
)
