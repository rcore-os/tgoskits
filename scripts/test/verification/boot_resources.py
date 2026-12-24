"""Reviewed Verus obligations for pure boot-resource metadata."""

from _verification_manifest import PackageRequirements, PropertyRequirement


PACKAGE = PackageRequirements(
    package="boot-resources",
    crate_name="boot_resources",
    source_root="components/boot-resources",
    properties=(
        PropertyRequirement(
            name="physical_range_new_contract",
            proof_note="physical_range_new",
            production_functions=(
                "boot_resources::PhysicalRange::new",
            ),
            proof_entries=(
                "boot_resources::verification::physical_range_new_contract",
            ),
            domain=(
                "All pairs of u64 range start and length values; the constructed range preserves both "
                "fields exactly without validation or arithmetic."
            ),
            assumptions="None; only pure integer range metadata is modeled.",
        ),
        PropertyRequirement(
            name="physical_range_end_contract",
            proof_note="physical_range_end",
            production_functions=(
                "boot_resources::PhysicalRange::end",
            ),
            proof_entries=(
                "boot_resources::verification::physical_range_end_contract",
            ),
            domain=(
                "All pairs of u64 range start and length values; end returns Some(start + len) exactly "
                "when the mathematical sum is representable in u64 and None on overflow."
            ),
            assumptions="None; only pure integer range metadata is modeled.",
        ),
        PropertyRequirement(
            name="physical_range_valid_contract",
            proof_note="physical_range_valid",
            production_functions=(
                "boot_resources::PhysicalRange::valid",
            ),
            proof_entries=(
                "boot_resources::verification::physical_range_valid_contract",
            ),
            domain=(
                "All pairs of u64 range start and length values; valid is true exactly when start and length "
                "are nonzero and their integer sum does not exceed u64::MAX."
            ),
            assumptions="None; only pure integer range metadata is modeled.",
        ),
        PropertyRequirement(
            name="physical_range_contains_contract",
            proof_note="physical_range_contains",
            production_functions=(
                "boot_resources::PhysicalRange::contains",
            ),
            proof_entries=(
                "boot_resources::verification::physical_range_contains_contract",
            ),
            domain=(
                "All pairs of u64 ranges; contains is true exactly when both ranges are valid and other "
                "lies entirely inside the half-open range, with overflow handled as invalid."
            ),
            assumptions="None; only pure integer range metadata is modeled.",
        ),
        PropertyRequirement(
            name="physical_range_overlaps_contract",
            proof_note="physical_range_overlaps",
            production_functions=(
                "boot_resources::PhysicalRange::overlaps",
            ),
            proof_entries=(
                "boot_resources::verification::physical_range_overlaps_contract",
            ),
            domain=(
                "All pairs of u64 ranges; overlaps is true exactly when both ranges are valid and "
                "their half-open extents intersect."
            ),
            assumptions="None; only pure integer range metadata is modeled.",
        ),
        PropertyRequirement(
            name="resource_request_validate_contract",
            proof_note="resource_request_validate",
            production_functions=(
                "boot_resources::ResourceRequest::validate",
            ),
            proof_entries=(
                "boot_resources::resource_request_validate_contract",
            ),
            domain=(
                "All u64 identity, capacity, alignment, address, placement, and contents field combinations; "
                "validate returns Ok exactly for nonzero identity, nonzero page-multiple capacity, power-of-two "
                "alignment at least PAGE_SIZE, valid placement/content tags, and checked fixed placement; all "
                "other inputs return InvalidRequest."
            ),
            assumptions="None; request metadata is pure integers, not firmware-mapped memory.",
        ),
        PropertyRequirement(
            name="resource_snapshot_validate_contract",
            proof_note="resource_snapshot_validate",
            production_functions=(
                "boot_resources::ResourceSnapshot::validate",
            ),
            proof_entries=(
                "boot_resources::verification::resource_snapshot_validate_contract",
            ),
            domain=(
                "All u64 identity, range start/length, and initialized-prefix values; validate returns Ok "
                "exactly for nonzero identity, valid page-aligned non-overflowing range, and initialized <= len, "
                "otherwise InvalidSnapshot."
            ),
            assumptions="None; snapshot metadata is pure integers.",
        ),
        PropertyRequirement(
            name="boot_resource_new_contract",
            proof_note="boot_resource_new",
            production_functions=(
                "boot_resources::intervals::BootResourceArena::new",
            ),
            proof_entries=(
                "boot_resources::intervals::new_contract",
            ),
            domain=(
                "The empty constructor for the complete 8-resource and 128-slot arena; generation is zero, "
                "every resource and slot is empty, and the full arena invariant holds."
            ),
            assumptions="None; constructor metadata only.",
        ),
        PropertyRequirement(
            name="boot_resource_resources_contract",
            proof_note="boot_resource_resources",
            production_functions=(
                "boot_resources::intervals::BootResourceArena::resources",
            ),
            proof_entries=(
                "boot_resources::intervals::resources_contract",
            ),
            domain=(
                "Every BootResourceArena state; the returned array reference observes the exact complete "
                "8-entry resource table without truncation or copying loss."
            ),
            assumptions="None; metadata view only.",
        ),
        PropertyRequirement(
            name="boot_resource_live_allocations_contract",
            proof_note="boot_resource_live_allocations",
            production_functions=(
                "boot_resources::intervals::BootResourceArena::live_allocations",
            ),
            proof_entries=(
                "boot_resources::intervals::live_allocations_contract",
            ),
            domain=(
                "Every BootResourceArena state; live_allocations returns all 128 slot allocations with "
                "exact field equality, including inherited allocations and empty slots."
            ),
            assumptions="None; metadata view only.",
        ),
        PropertyRequirement(
            name="boot_resource_insert_contract",
            proof_note="boot_resource_insert",
            production_functions=(
                "boot_resources::intervals::BootResourceArena::insert",
            ),
            proof_entries=(
                "boot_resources::intervals::insert_contract",
            ),
            domain=(
                "Every allocation whose range respects the initialized prefix of same-identity valid resources "
                "and every arena satisfying the full 8-resource/128-slot invariant; insert rejects overlaps, fills "
                "the first empty slot, increments generation without overflow, preserves unrelated state on failure, "
                "and preserves the invariant."
            ),
            assumptions=(
                "The internal caller supplies an allocation with nonzero identity, valid page-aligned range, "
                "respecting same-identity initialized prefixes, and an invariant-held arena; allocate establishes "
                "that precondition before calling insert; no physical memory is modeled."
            ),
        ),
        PropertyRequirement(
            name="boot_resource_allocate_contract",
            proof_note="boot_resource_allocate",
            production_functions=(
                "boot_resources::intervals::BootResourceArena::allocate",
            ),
            proof_entries=(
                "boot_resources::intervals::allocate_contract",
            ),
            domain=(
                "Every invariant-held arena and arbitrary u64 ResourceId, byte count, and alignment; invalid "
                "requests reject first, page-rounding overflow returns Capacity before resource lookup, missing "
                "resources return Unavailable, and the first-fit search selects the lowest page-aligned range "
                "after the initialized prefix avoiding every live slot. Full slots or generation exhaustion "
                "return Capacity; all failures preserve state and success only fills one free slot, increments "
                "generation, returns the exact handle, and preserves the invariant."
            ),
            assumptions=(
                "The input arena satisfies the documented 8-resource/128-slot invariant; arbitrary metadata is "
                "not assumed to contain unique valid resources outside that invariant."
            ),
        ),
        PropertyRequirement(
            name="boot_resource_release_contract",
            proof_note="boot_resource_release",
            production_functions=(
                "boot_resources::intervals::BootResourceArena::release",
            ),
            proof_entries=(
                "boot_resources::intervals::release_contract",
                "boot_resources::intervals::lemma_clear_slot_preserves_invariant",
            ),
            domain=(
                "Every invariant-held arena, arbitrary usize slot index, and arbitrary u64 generation; release "
                "rejects out-of-bounds, empty, or mismatched-generation slots preserving state, and otherwise "
                "clears exactly the matching allocation while preserving resources, other slots, slot generation, "
                "global generation, and the full arena invariant."
            ),
            assumptions=(
                "The input arena satisfies the documented 8-resource/128-slot invariant; no physical memory is modeled."
            ),
        ),
        PropertyRequirement(
            name="boot_resource_restore_contract",
            proof_note="boot_resource_restore",
            production_functions=(
                "boot_resources::intervals::BootResourceArena::restore",
            ),
            proof_entries=(
                "boot_resources::intervals::restore_contract",
            ),
            domain=(
                "Every invariant-held arena and arbitrary resource/live slices including over-capacity lengths; "
                "restore enforces capacity, validates unique disjoint page-aligned resources, valid live layouts, "
                "initialized-prefix compatibility, and pairwise disjoint live ranges in production error order. "
                "Failure preserves the complete arena; success atomically replaces the full 8-resource table "
                "with zero tail, fills all live slots with new generations, retains detached/truncated-resource "
                "live slots, and establishes the full arena invariant."
            ),
            assumptions=(
                "The input arena satisfies the documented invariant; slice contents are arbitrary metadata values, "
                "with no physical memory or bounded operation count assumed."
            ),
        ),
        PropertyRequirement(
            name="boot_resource_retire_contract",
            proof_note="boot_resource_retire",
            production_functions=(
                "boot_resources::intervals::BootResourceArena::retire_transferred",
            ),
            proof_entries=(
                "boot_resources::intervals::retire_contract",
                "boot_resources::intervals::lemma_clear_slot_preserves_invariant",
            ),
            domain=(
                "Every invariant-held arena and arbitrary PhysicalRange; retirement matches only a live slot "
                "with the exact full range, clears exactly that slot while preserving resources, generations, "
                "other slots, and the invariant, and returns the matching resource range when present or None "
                "when no resource record exists (while still clearing the slot). Non-matching retirement returns "
                "None without mutation."
            ),
            assumptions=(
                "The caller has established that all owners and byte borrows of the retired range have ended; "
                "this proof covers only the metadata transition, not physical memory safety."
            ),
        ),
    ),
)
