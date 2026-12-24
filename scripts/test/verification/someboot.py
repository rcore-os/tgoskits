"""Reviewed Kani obligations for the bounded boot-resource arena."""

from _verification_manifest import HarnessRequirement, PackageRequirements


PACKAGE = PackageRequirements(
    package="someboot",
    crate_name="someboot",
    source_root="platforms/someboot",
    harnesses=(
        HarnessRequirement(
            name="boot_resources::intervals::verification::allocate_first_fit_from_restored_state",
            domain=(
                "A constructed state after one successful bounded restore with 0..=2 valid resources and 0..=2 "
                "inherited live segments, each 1..=8 pages at representable nonzero page-aligned starts with arbitrary "
                "legal initialized prefix; one request with arbitrary u64 identity, bytes and alignment."
            ),
            assumptions=(
                "The starting state is exactly what a successful restore of a bounded valid snapshot produces; valid "
                "ranges are page-aligned, non-overflowing and at most eight pages; the independent live set has at most "
                "three entries; only integer metadata is modeled, with no real memory, mapping or byte borrow."
            ),
            unwind=130,
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::three_step_sequence_reuses_released_slot",
            domain=(
                "A constructed state after one successful bounded restore with 0..=2 valid resources and 0..=2 "
                "inherited live segments, each 1..=8 pages at representable nonzero page-aligned starts with arbitrary "
                "legal initialized prefix, then allocate one byte with alignment 1 for the first resource identity, "
                "release the returned handle (or an out-of-range slot after failure) and repeat that allocation."
            ),
            assumptions=(
                "The starting state is exactly what a successful restore of a bounded valid snapshot produces; the "
                "request uses the first resource identity (zero when there is no resource), one byte and alignment 1; "
                "only integer metadata is modeled; the three operations are unrolled."
            ),
            unwind=130,
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::bounded_restore_and_retire_sequence",
            domain=(
                "A constructed state after one bounded successful restore followed by restore of a valid bounded "
                "snapshot and retirement: 0..=2 resources and inherited live segments, each 1..=8 pages at "
                "representable nonzero page-aligned starts with arbitrary legal initialized prefix; retire targets "
                "the first inherited range or the empty range."
            ),
            assumptions=(
                "The starting state is exactly what a successful bounded restore produces; the subsequent restore "
                "input has 0..=2 valid unique disjoint page-aligned resources and 0..=2 valid non-overlapping "
                "prefix-free live segments at most eight pages each and succeeds; retire targets only an inherited "
                "live range or the unmatched empty range in an integer-only arena with no real memory, mapping or "
                "byte borrow."
            ),
            unwind=130,
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::restore_rejects_invalid_or_overlapping_resources",
            domain=(
                "One non-empty restored table; a restore of 0..=2 resources and 0..=2 live allocations with arbitrary "
                "u64 fields whose resource slice is not a valid unique disjoint sequence (invalid layout, duplicate "
                "identity or overlapping resources)."
            ),
            assumptions=(
                "Only integer metadata is modeled; arbitrary resource and live fields are allowed; this partition "
                "covers all snapshots whose resource validation fails before live processing and requires rejection "
                "with complete existing state preservation."
            ),
            unwind=130,
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::restore_rejects_invalid_or_prefix_conflicting_live",
            domain=(
                "One non-empty restored table; a restore whose resources are valid unique and disjoint and whose "
                "0..=2 live allocations with arbitrary u64 fields contain an invalid layout or a same-identity "
                "overlap with a resource's initialized prefix."
            ),
            assumptions=(
                "Only integer metadata is modeled; arbitrary live fields are allowed; resource validity is checked "
                "by the independent model; this partition covers live layout and prefix rejections with complete "
                "existing state preservation."
            ),
            unwind=130,
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::restore_rejects_overlapping_live_allocations",
            domain=(
                "One non-empty restored table; a restore with valid unique disjoint resources and 0..=2 valid "
                "prefix-free live allocations at arbitrary u64 fields where at least two live ranges overlap."
            ),
            assumptions=(
                "Only integer metadata is modeled; arbitrary live fields are allowed; resources and live layouts are "
                "valid and prefix-free, so this partition requires the overlap rejection with complete existing state "
                "preservation."
            ),
            unwind=130,
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::restore_accepts_valid_arbitrary_snapshot",
            domain=(
                "One non-empty restored table; a restore of 0..=2 valid unique disjoint resources and 0..=2 valid "
                "prefix-free non-overlapping live allocations with arbitrary u64 fields that satisfy all snapshot "
                "validation constraints."
            ),
            assumptions=(
                "Only integer metadata is modeled; arbitrary valid fields are allowed; the valid partition completes "
                "the exhaustive cover of the arbitrary restore input domain and must replace the complete table and "
                "issue new generations."
            ),
            unwind=130,
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::release_rejects_mismatched_slot_and_generation",
            domain=(
                "One valid resource and one live allocation in slot 0 with generation 1; one release with arbitrary "
                "slot index and generation."
            ),
            assumptions=(
                "Only integer metadata is modeled; no real memory, mapping or byte borrow exists; arbitrary indices "
                "include in-bounds empty/wrong-generation slots and out-of-range values."
            ),
            unwind=130,
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::named_cross_resource_blocking",
            domain=(
                "Concrete named scenario: resource [4096,24576) initialized 3 with a different-id inherited segment "
                "[8192,12288), then a one-byte request with alignment 1."
            ),
            assumptions=(
                "Only integer metadata is modeled; no physical address, mapping or borrowed bytes exist."
            ),
            unwind=130,
            covers=("cross_resource_blocking",),
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::named_failed_restore_preserves_owner",
            domain=(
                "Concrete named scenario: resource [4096,24576) initialized 3 with an inherited segment in slot 0 "
                "and a live owner in slot 1 at generation 2; a restore whose second live segment overlaps the first "
                "is rejected and the owner released."
            ),
            assumptions=(
                "Only integer metadata is modeled; no physical address, mapping or borrowed bytes exist; the initial "
                "slots are a valid restored arena with a live owner that remains releasable."
            ),
            unwind=130,
            covers=("failed_restore_preserves_owner",),
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::named_missing_resource_retirement",
            domain=(
                "Concrete named scenario: a restored live segment with no matching resource is retired by its "
                "complete range while the arena holds no resources."
            ),
            assumptions=(
                "Only integer metadata is modeled; no physical address, mapping or borrowed bytes exist; the retire "
                "call follows ended ownership and borrowing and targets the inherited range."
            ),
            unwind=130,
            covers=("missing_resource_retirement",),
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::four_step_release_rejects_reused_handle",
            domain=(
                "One resident resource [4096,12288), allocate/release/reallocate the same one-page request, then "
                "release the first slot/generation handle while the second allocation remains live."
            ),
            assumptions=(
                "Only integer metadata is modeled; generation starts at zero and does not overflow; the four operations "
                "are unrolled explicitly, followed by duplicate and out-of-range release rejection checks."
            ),
            unwind=130,
            covers=("old_handle_replay_rejected",),
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::full_slot_table_reports_capacity_without_mutation",
            domain=(
                "One constructed 128-slot table with a free one-page resource hole: every slot holds a disjoint "
                "one-page live allocation with generation 1 and the resource has no occupants."
            ),
            assumptions=(
                "The 128 occupied ranges are concrete and disjoint outside the resource; only integer metadata is "
                "modeled, with no real memory, mapping or byte borrow."
            ),
            unwind=130,
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::generation_overflow_reports_capacity_without_mutation",
            domain=(
                "One resource of eight pages with generation u64::MAX-1: first allocation succeeds at u64::MAX, "
                "second allocation has a free hole and reports capacity; separately an empty arena with generation "
                "u64::MAX rejects restoring one live allocation."
            ),
            assumptions=(
                "The arena starts empty with only integer metadata; no real memory, mapping or byte borrow exists; "
                "the restore generation overflow check uses one valid page-aligned live segment."
            ),
            unwind=130,
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::request_validation_precedes_resource_lookup",
            domain=(
                "One empty arena; requests with zero identity or length, non-power-of-two alignment, u64::MAX bytes "
                "on a missing resource, and a page-rounded missing-resource request."
            ),
            assumptions=(
                "The arena contains no resources; invalid parameters are rejected before page rounding, which is "
                "checked before resource lookup; no physical address is touched."
            ),
            unwind=130,
            covers=("rounding_overflow_precedes_missing_resource",),
        ),
        HarnessRequirement(
            name="boot_resources::intervals::verification::snapshot_capacity_boundaries_preserve_state",
            domain=(
                "A restored one-resource/one-live table; 9-resource and 129-live snapshots are rejected, while an "
                "exact 8-resource snapshot is accepted."
            ),
            assumptions=(
                "The existing table has one valid resource and one inherited live segment; over-limit arrays are "
                "defaults rejected by length before validation; only integer metadata is modeled."
            ),
            unwind=130,
        ),
    ),
)
