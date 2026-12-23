"""Reviewed Kani obligations for the rsext4 on-disk formats, block bitmaps and software CRC32C."""

from _verification_manifest import HarnessRequirement, PackageRequirements


PACKAGE = PackageRequirements(
    package="rsext4",
    crate_name="rsext4",
    source_root="fs/rsext4",
    harnesses=(
        HarnessRequirement(
            "entries::verification::directory_entry_parse_is_total",
            domain="Arbitrary 0..=24 byte slices; a returned name follows the 8-byte header and fits in the slice.",
            assumptions="Length at most 24; no validity assumption on the entry.",
            unwind=2,
            covers=("entry_parse_succeeds",),
        ),
        HarnessRequirement(
            "entries::verification::directory_block_walk_ends_inside_its_block",
            domain="Arbitrary 0..=24 byte blocks; at most one step per 8 bytes, with each name in its record and each record in the block.",
            assumptions="Length at most 24; no validity assumption on the block.",
            unwind=5,
            covers=("walk_yields_multiple_entries", "two_twelve_byte_records"),
        ),
        HarnessRequirement(
            "entries::verification::directory_block_yields_two_twelve_byte_records",
            domain="One 24-byte block; records at offsets 0 and 12, then two exhausted iterator reads.",
            assumptions="Both inodes nonzero; each record length fixed at 12 and name length at 1, other bytes arbitrary.",
            unwind=3,
        ),
        HarnessRequirement(
            "blockgroup_description::verification::group_descriptor_decode_is_total_and_stays_in_its_record",
            domain="Arbitrary 0..=128 byte slices; accepts only 32, 64 and 128 bytes, with zero high fields for the short record.",
            assumptions="Length at most 128; no validity assumption on descriptor fields.",
            unwind=2,
        ),
        HarnessRequirement(
            "disknode::verification::extent_records_decode_reads_only_twelve_bytes",
            domain="Extent header, leaf and index fields decoded from 12 versus 16 bytes.",
            assumptions="Same arbitrary 12-byte prefix and four arbitrary trailing bytes in the longer slice.",
        ),
        HarnessRequirement(
            "extents_tree::verification::extent_node_parse_is_total",
            domain="Arbitrary 0..=24 byte slices; accepted leaf or index counts match the header and fit after it.",
            assumptions="Length at most 24 (12-byte header plus at most one 12-byte entry).",
            unwind=3,
        ),
        HarnessRequirement(
            "superblock::verification::superblock_decode_reads_only_its_record",
            domain="One arbitrary 1024-byte superblock; decode, disk size and little-endian magic at bytes 56 and 57.",
            assumptions="Exactly one complete record; no validity assumption on fields.",
        ),
        HarnessRequirement(
            "crc32c::crc32c::verification::software_crc32c_tail_step_equals_bitwise_definition",
            domain="Every u32 seed and single u8 input; software tail step, initial value and final complement.",
            assumptions="Reflected CRC32C polynomial 0x82F63B78; no hardware path.",
        ),
        HarnessRequirement(
            "crc32c::crc32c::verification::software_crc32c_tables_equal_bitwise_definition",
            domain="Eight software slicing tables: one arbitrary byte at position 0..7 in an 8-byte word.",
            assumptions="Zero seed and seven zero bytes; reflected polynomial 0x82F63B78. Not an arbitrary full round.",
            unwind=9,
        ),
        HarnessRequirement(
            "bitmap::verification::block_bitmap_queries_match_readable_view",
            domain="Arbitrary 0..=2 byte bitmaps and declared capacities 0..=17 blocks; every u32 block index and contiguous count for queries, counts and lowest free search.",
            assumptions="Slice length at most 2 bytes; blocks per group at most 17; no restriction on stored bits, index or count.",
            unwind=19,
            covers=("no_contiguous_solution",),
        ),
        HarnessRequirement(
            "bitmap::verification::block_bitmap_single_updates_commit_or_leave_bytes",
            domain="Arbitrary 0..=2 byte bitmaps, declared capacity 0..=17 blocks and every u32 block index; allocate and free plus their inverse.",
            assumptions="Slice length at most 2 bytes; blocks per group at most 17; no restriction on stored bits or index.",
            unwind=2,
        ),
        HarnessRequirement(
            "bitmap::verification::block_bitmap_batch_updates_commit_or_leave_bytes",
            domain="Arbitrary 0..=2 byte bitmaps, declared capacity 0..=17 blocks and every u32 start and count; allocate_range and free_range plus their inverse and failure bytes.",
            assumptions="Slice length at most 2 bytes; blocks per group at most 17; no restriction on stored bits, start or count.",
            unwind=19,
            covers=(
                "cross_byte_success",
                "out_of_range_after_prefix",
                "conflict_before_out_of_range",
            ),
        ),
        HarnessRequirement(
            "bitmap::verification::block_bitmap_u32_max_boundary_requests",
            domain="Arbitrary 0..=2 byte bitmaps and declared capacities 0..=17 blocks; count 0 and count 2 requests at start u32::MAX for allocate_range and free_range.",
            assumptions="Slice length at most 2 bytes; blocks per group at most 17; no restriction on stored bits.",
            unwind=2,
        ),
        HarnessRequirement(
            "bitmap::verification::block_allocator_scans_and_updates_bitmap",
            domain="Arbitrary 0..=2 byte bitmaps, declared capacity 0..=17 blocks, all u32 counts and start indices, and descriptor reported-free 0 or 1; alloc_block_in_group, alloc_contiguous_blocks, free_block and free_blocks on group 0 with first data block 0.",
            assumptions="Slice length at most 2 bytes; blocks per group at most 17; all stored bits arbitrary; descriptor reports 0 or 1 free blocks; group 0 starts at block 0.",
            unwind=19,
            covers=(
                "allocator_cross_byte_allocation",
                "allocator_no_solution",
                "allocator_zero_count_rejected",
            ),
        ),
    ),
)
