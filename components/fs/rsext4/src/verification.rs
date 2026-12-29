//! Mathematical views and proof lemmas for ext4 extent mapping and local rewrites.
//!
//! The specifications model every logical block as a mapping from a half-open logical range to
//! physically contiguous blocks, with an initialized or unwritten state. Proof notes identify the
//! reviewed obligations; changing these definitions or the production contracts still requires
//! review.
//!
//! The I/O boundary is explicit: traversals assume that a successful child read has already been
//! parsed, validated for depth, parent key, inherited upper bound and physical range, and remembered its
//! child-block identity, while a failed read is propagated as an error. The local contracts below
//! prove the leaf, index-selection, clipping and rewrite steps over that returned relation; they
//! do not assume that arbitrary bytes or unvalidated children are accepted.

#[cfg(feature = "verus")]
use vstd::prelude::*;

#[cfg(verus_only)]
use crate::{
    bmalloc::AbsoluteBN,
    disknode::{Ext4Extent, Ext4ExtentIdx},
    error::Ext4Result,
    extents_tree::{ExtentBlockMapping, ExtentRun, SplitMode},
};

verus! {

// ---------------------------------------------------------------------------
// Absolute block numbers
// ---------------------------------------------------------------------------

pub open spec fn absolute_bn_raw(value: AbsoluteBN) -> nat {
    value.raw_spec() as nat
}

pub open spec fn absolute_bn_constructed(result: AbsoluteBN, raw: u64) -> bool {
    absolute_bn_raw(result) == raw as nat
}

pub open spec fn absolute_bn_checked_add(
    value: AbsoluteBN,
    delta: u32,
    result: Ext4Result<AbsoluteBN>,
) -> bool {
    match result {
        Ok(added) => {
            absolute_bn_raw(added) == absolute_bn_raw(value) + delta as nat
                && absolute_bn_raw(added) <= u64::MAX as nat
        }
        Err(_) => absolute_bn_raw(value) + delta as nat > u64::MAX as nat,
    }
}

// ---------------------------------------------------------------------------
// Extent wire representation
// ---------------------------------------------------------------------------

pub open spec fn decode_extent_len(raw_len: u16) -> u32 {
    if raw_len == 0x8000u16 {
        32768u32
    } else if raw_len > 0x8000u16 {
        (raw_len - 0x8000u16) as u32
    } else {
        raw_len as u32
    }
}

pub open spec fn extent_raw_is_unwritten(raw_len: u16) -> bool {
    raw_len > 0x8000u16
}

pub open spec fn encode_len_result(len: u32, unwritten: bool, result: Option<u16>) -> bool {
    if len == 0 {
        result is None
    } else if unwritten {
        if len > 32767 {
            result is None
        } else {
            result == Some((((len as u16) + 0x8000u16) as u16))
        }
    } else if len > 32768 {
        result is None
    } else if len == 32768 {
        result == Some(0x8000u16)
    } else {
        result == Some(len as u16)
    }
}

pub open spec fn extent_physical_start(ext: Ext4Extent) -> nat {
    (ext.ee_start_hi as nat) * 0x1_0000_0000 + (ext.ee_start_lo as nat)
}

pub open spec fn extent_physical_raw(ext: Ext4Extent) -> u64 {
    extent_physical_start(ext) as u64
}

pub open spec fn extent_constructed(
    result: Ext4Extent,
    logic_start: u32,
    start_phy_block: u64,
    len: u16,
) -> bool {
    result.ee_block == logic_start
        && result.ee_len == len
        && result.ee_start_hi
            == (((start_phy_block / 0x1_0000_0000) % 0x1_0000) as u16)
        && result.ee_start_lo == ((start_phy_block % 0x1_0000_0000) as u32)
        && (start_phy_block <= Ext4Extent::MAX_PHYSICAL_START ==>
            extent_physical_start(result) == start_phy_block as nat)
}

pub open spec fn encode_start_result(
    logical: u32,
    physical: u64,
    raw_len: u16,
    result: Option<Ext4Extent>,
) -> bool {
    match result {
        Some(ext) => physical <= Ext4Extent::MAX_PHYSICAL_START
            && ext.ee_block == logical
            && ext.ee_len == raw_len
            && extent_physical_start(ext) == physical as nat,
        None => physical > Ext4Extent::MAX_PHYSICAL_START,
    }
}

pub open spec fn checked_extent_result(
    logical: u32,
    physical: u64,
    len: u32,
    unwritten: bool,
    result: Option<Ext4Extent>,
) -> bool {
    match result {
        Some(ext) => encode_start_result(logical, physical, ext.ee_len, result)
            && extent_length_codec_accepts(len, unwritten)
            && encode_len_result(len, unwritten, Some(ext.ee_len))
            && extent_len(ext) == len
            && extent_is_unwritten(ext) == unwritten,
        None => physical > Ext4Extent::MAX_PHYSICAL_START
            || !extent_length_codec_accepts(len, unwritten),
    }
}

/// A retained suffix needs an encodable start and, if the prefix also
/// survives, one spare slot. Neither failure may partially rewrite the leaf.
pub(crate) open spec fn removal_encoding_result(
    before: Seq<Ext4Extent>,
    pos: usize,
    start: u32,
    end: u32,
    capacity: usize,
    after: Seq<Ext4Extent>,
    result: Ext4Result<()>,
) -> bool {
    let old = before[pos as int];
    let prefix = old.ee_block < start;
    let suffix = end < extent_logical_end(old);
    let overflow = suffix && extent_physical_start(old) + (end as int - old.ee_block as int)
        > Ext4Extent::MAX_PHYSICAL_START;
    let full = prefix && suffix && before.len() >= capacity;
    match result {
        Err(_) => (overflow || full) && after == before,
        Ok(()) => !overflow && !full && after.len() <= capacity
            && after.len() == before.len() - 1 + (if prefix { 1int } else { 0int })
                + (if suffix { 1int } else { 0int }),
    }
}

pub(crate) open spec fn retained_suffix_result(
    original: Ext4Extent,
    start: u32,
    result: Ext4Result<Ext4Extent>,
) -> bool {
    let physical = extent_physical_start(original) + (start as int - original.ee_block as int);
    match result {
        Ok(ext) => ext.ee_block == start && extent_logical_end(ext) == extent_logical_end(original)
            && extent_is_unwritten(ext) == extent_is_unwritten(original)
            && physical <= Ext4Extent::MAX_PHYSICAL_START && extent_physical_start(ext) == physical,
        Err(_) => physical > Ext4Extent::MAX_PHYSICAL_START,
    }
}

pub open spec fn extent_new_unwritten_result(
    logic_start: u32,
    start_phy_block: u64,
    len: u32,
    result: Option<Ext4Extent>,
) -> bool {
    if start_phy_block <= Ext4Extent::MAX_PHYSICAL_START && 1 <= len <= 32767 {
        result is Some
            && encode_start_result(logic_start, start_phy_block, (len + 0x8000) as u16, result)
    } else {
        result is None
    }
}

pub open spec fn extent_len(ext: Ext4Extent) -> u32 {
    decode_extent_len(ext.ee_len)
}

pub open spec fn extent_is_unwritten(ext: Ext4Extent) -> bool {
    extent_raw_is_unwritten(ext.ee_len)
}

pub open spec fn extent_logical_end(ext: Ext4Extent) -> int {
    ext.ee_block as int + extent_len(ext) as int
}

pub open spec fn extent_end_representable(ext: Ext4Extent) -> bool {
    extent_logical_end(ext) <= u32::MAX as int
}

pub(crate) open spec fn extent_maps_block(ext: Ext4Extent, lblock: u32) -> bool {
    (ext.ee_block as int) <= (lblock as int)
        && (lblock as int) < extent_logical_end(ext)
}

pub(crate) open spec fn extent_physical_block(ext: Ext4Extent, lblock: u32) -> nat {
    extent_physical_start(ext) + (lblock as int - ext.ee_block as int) as nat
}

pub(crate) open spec fn extent_mapping_is(
    ext: Ext4Extent,
    lblock: u32,
    mapping: ExtentBlockMapping,
) -> bool {
    if extent_is_unwritten(ext) {
        match mapping {
            ExtentBlockMapping::Unwritten(physical) => {
                absolute_bn_raw(physical) == extent_physical_block(ext, lblock)
            }
            _ => false,
        }
    } else {
        match mapping {
            ExtentBlockMapping::Initialized(physical) => {
                absolute_bn_raw(physical) == extent_physical_block(ext, lblock)
            }
            _ => false,
        }
    }
}

pub(crate) open spec fn map_extent_result(
    ext: Ext4Extent,
    lblock: u32,
    result: Ext4Result<ExtentBlockMapping>,
) -> bool {
    match result {
        Ok(mapping) => extent_mapping_is(ext, lblock, mapping),
        Err(_) => false,
    }
}

pub open spec fn leaf_entry_valid(ext: Ext4Extent) -> bool {
    extent_len(ext) > 0 && extent_end_representable(ext)
}

pub open spec fn leaf_entries_ordered_nonoverlapping(entries: Seq<Ext4Extent>) -> bool {
    forall|i: int|
        0 <= i < entries.len() ==> leaf_entry_valid(entries[i])
        && (forall|j: int|
            0 <= j < i ==> entries[j].ee_block as int + extent_len(entries[j]) as int
                <= entries[i].ee_block as int)
}

pub open spec fn index_entries_strictly_increasing(entries: Seq<Ext4ExtentIdx>) -> bool {
    forall|i: int, j: int|
        0 <= i < j < entries.len() ==> entries[i].ei_block < entries[j].ei_block
}

pub(crate) open spec fn leaf_prefix_ordered(entries: Seq<Ext4Extent>, count: int) -> bool {
    0 <= count <= entries.len()
        && forall|j: int| 0 <= j < count ==> leaf_entry_valid(entries[j])
        && forall|j: int, k: int|
            0 <= j < k < count
                ==> entries[j].ee_block as int + extent_len(entries[j]) as int
                    <= entries[k].ee_block as int
}

pub(crate) open spec fn leaf_previous_end_matches(
    entries: Seq<Ext4Extent>,
    count: int,
    previous_end: Option<u32>,
) -> bool {
    match previous_end {
        None => count == 0,
        Some(end) => {
            0 < count <= entries.len()
                && end as int
                    == entries[count - 1].ee_block as int
                        + extent_len(entries[count - 1]) as int
        }
    }
}

pub(crate) open spec fn index_prefix_ordered(
    entries: Seq<Ext4ExtentIdx>,
    count: int,
) -> bool {
    0 <= count <= entries.len()
        && forall|j: int, k: int|
            0 <= j < k < count ==> entries[j].ei_block < entries[k].ei_block
}

pub(crate) open spec fn index_previous_key_matches(
    entries: Seq<Ext4ExtentIdx>,
    count: int,
    previous_key: Option<u32>,
) -> bool {
    match previous_key {
        None => count == 0,
        Some(key) => 0 < count <= entries.len() && key == entries[count - 1].ei_block,
    }
}

pub(crate) proof fn lemma_leaf_entry_invalid_breaks_order(
    entries: Seq<Ext4Extent>,
    index: int,
)
    requires
        0 <= index < entries.len(),
        !leaf_entry_valid(entries[index]),
    ensures
        !leaf_entries_ordered_nonoverlapping(entries),
{
}

pub(crate) proof fn lemma_leaf_pair_overlap_breaks_order(
    entries: Seq<Ext4Extent>,
    left: int,
    right: int,
)
    requires
        0 <= left < right < entries.len(),
        entries[left].ee_block as int + extent_len(entries[left]) as int
            > entries[right].ee_block as int,
    ensures
        !leaf_entries_ordered_nonoverlapping(entries),
{
}

pub(crate) proof fn lemma_leaf_prefix_extend(
    entries: Seq<Ext4Extent>,
    count: int,
)
    requires
        0 <= count < entries.len(),
        leaf_prefix_ordered(entries, count),
        leaf_entry_valid(entries[count]),
        count == 0
            || entries[count - 1].ee_block as int
                + extent_len(entries[count - 1]) as int
                <= entries[count].ee_block as int,
    ensures
        leaf_prefix_ordered(entries, count + 1),
{
    assert forall|j: int|
        0 <= j < count + 1 implies leaf_entry_valid(entries[j])
    by {
        if j == count {
            assert(leaf_entry_valid(entries[count]));
        }
    }
    assert forall|j: int, k: int|
        0 <= j < k < count + 1 implies
            entries[j].ee_block as int + extent_len(entries[j]) as int
                <= entries[k].ee_block as int
    by {
        if k < count {
            assert(entries[j].ee_block as int + extent_len(entries[j]) as int
                <= entries[k].ee_block as int);
        } else {
            assert(k == count);
            if j == count - 1 {
                assert(entries[j].ee_block as int + extent_len(entries[j]) as int
                    <= entries[count].ee_block as int);
            } else {
                assert(j < count - 1);
                assert(entries[j].ee_block as int + extent_len(entries[j]) as int
                    <= entries[count - 1].ee_block as int);
                assert(entries[count - 1].ee_block as int
                    <= entries[count - 1].ee_block as int
                        + extent_len(entries[count - 1]) as int);
                assert(entries[count - 1].ee_block as int
                    + extent_len(entries[count - 1]) as int
                    <= entries[count].ee_block as int);
            }
        }
    }
}

pub(crate) proof fn lemma_index_prefix_extend(
    entries: Seq<Ext4ExtentIdx>,
    count: int,
)
    requires
        0 <= count < entries.len(),
        index_prefix_ordered(entries, count),
        count == 0 || entries[count - 1].ei_block < entries[count].ei_block,
    ensures
        index_prefix_ordered(entries, count + 1),
{
    assert forall|j: int, k: int|
        0 <= j < k < count + 1 implies entries[j].ei_block < entries[k].ei_block
    by {
        if k < count {
            assert(entries[j].ei_block < entries[k].ei_block);
        } else {
            assert(k == count);
            if j == count - 1 {
                assert(entries[j].ei_block < entries[count].ei_block);
            } else {
                assert(entries[j].ei_block < entries[count - 1].ei_block);
                assert(entries[count - 1].ei_block < entries[count].ei_block);
            }
        }
    }
}

pub(crate) proof fn lemma_index_order_breaks(
    entries: Seq<Ext4ExtentIdx>,
    left: int,
    right: int,
)
    requires
        0 <= left < right < entries.len(),
        entries[left].ei_block >= entries[right].ei_block,
    ensures
        !index_entries_strictly_increasing(entries),
{
}

pub(crate) open spec fn find_in_leaf_result(
    entries: Seq<Ext4Extent>,
    lblock: u32,
    result: Ext4Result<Option<Ext4Extent>>,
) -> bool {
    match result {
        Ok(Some(ext)) => {
            exists|i: int|
                0 <= i < entries.len()
                    && entries[i] == ext
                    && extent_maps_block(ext, lblock)
                    && extent_end_representable(ext)
                    && (forall|j: int|
                        0 <= j < i ==> extent_end_representable(entries[j])
                            && !extent_maps_block(entries[j], lblock))
        }
        Ok(None) => {
            forall|j: int|
                0 <= j < entries.len() ==> extent_end_representable(entries[j])
                    && !extent_maps_block(entries[j], lblock)
        }
        Err(_) => {
            exists|i: int|
                0 <= i < entries.len() && !extent_end_representable(entries[i])
                    && (forall|j: int|
                        0 <= j < i ==> extent_end_representable(entries[j])
                            && !extent_maps_block(entries[j], lblock))
        }
    }
}

pub(crate) open spec fn selected_child_index(
    entries: Seq<Ext4ExtentIdx>,
    lblock: u32,
    chosen: int,
) -> bool {
    entries.len() > 0
        && 0 <= chosen < entries.len()
        && (
            (chosen == 0 && (lblock as int) < (entries[0].ei_block as int))
            || ((entries[chosen].ei_block as int) <= (lblock as int)
                && forall|j: int|
                    chosen < j < entries.len() ==> (lblock as int) < (entries[j].ei_block as int))
        )
}

pub(crate) open spec fn select_child_index_result(
    entries: Seq<Ext4ExtentIdx>,
    lblock: u32,
    result: usize,
) -> bool {
    selected_child_index(entries, lblock, result as int)
}

pub(crate) open spec fn initialized_run_matches(
    ext: Ext4Extent,
    start_lbn: u32,
    end_lbn: u32,
    run: ExtentRun,
) -> bool {
    let logical_start = if ext.ee_block > start_lbn {
        ext.ee_block
    } else {
        start_lbn
    };
    let exclusive_end = extent_logical_end(ext);
    let inclusive_end = exclusive_end - 1;
    let logical_end = if inclusive_end < end_lbn as int {
        inclusive_end as u32
    } else {
        end_lbn
    };
    !extent_raw_is_unwritten(ext.ee_len)
        && extent_len(ext) > 0
        && extent_end_representable(ext)
        && start_lbn <= end_lbn
        && (logical_start as int) <= (logical_end as int)
        && run.logical_start == logical_start
        && run.len == (logical_end as int - logical_start as int + 1) as u32
        && absolute_bn_raw(run.physical_start)
            == extent_physical_start(ext) + (logical_start as int - ext.ee_block as int) as nat
}

pub(crate) open spec fn initialized_run_result(
    ext: Ext4Extent,
    start_lbn: u32,
    end_lbn: u32,
    result: Ext4Result<Option<ExtentRun>>,
) -> bool {
    start_lbn <= end_lbn
        && match result {
            Ok(Some(run)) => {
                extent_len(ext) > 0
                    && !extent_raw_is_unwritten(ext.ee_len)
                    && extent_end_representable(ext)
                    && extent_logical_end(ext) - 1 >= start_lbn as int
                    && ext.ee_block <= end_lbn
                    && initialized_run_matches(ext, start_lbn, end_lbn, run)
            }
            Ok(None) => {
                extent_len(ext) == 0
                    || extent_raw_is_unwritten(ext.ee_len)
                    || (extent_end_representable(ext)
                        && (
                            extent_logical_end(ext) - 1 < start_lbn as int
                                || ext.ee_block > end_lbn
                        ))
            }
            Err(_) => {
                extent_len(ext) > 0
                    && !extent_raw_is_unwritten(ext.ee_len)
                    && !extent_end_representable(ext)
            }
        }
}

pub(crate) open spec fn normalize_run_range_result(
    start_lbn: u32,
    end_lbn: u32,
    result: Option<(u32, u32)>,
) -> bool {
    match result {
        Some(range) => {
            start_lbn <= end_lbn
                && range.0 == start_lbn
                && range.1 == end_lbn
        }
        None => start_lbn > end_lbn,
    }
}

pub(crate) open spec fn child_index_range_result(
    entries: Seq<Ext4ExtentIdx>,
    index: usize,
    start: u32,
    end: u32,
) -> bool {
    0 <= index < entries.len()
        && index_entries_strictly_increasing(entries)
        && start == entries[index as int].ei_block
        && (
            if index as int + 1 < entries.len() {
                (end as int) == (entries[index as int + 1].ei_block as int) - 1
            } else {
                end == u32::MAX
            }
        )
}

pub(crate) open spec fn split_mode_expected_unwritten(mode: SplitMode) -> bool {
    match mode {
        SplitMode::PrepareUnwrittenWrite => true,
        SplitMode::PrepareInitializedZero => false,
    }
}

pub(crate) open spec fn split_mode_middle_unwritten(mode: SplitMode) -> bool {
    true
}

pub open spec fn extent_length_codec_accepts(len: u32, unwritten: bool) -> bool {
    len > 0u32 && len <= (if unwritten { 32767u32 } else { 32768u32 })
}

pub(crate) open spec fn build_extent_result(
    logical: u32,
    physical: u64,
    len: u32,
    unwritten: bool,
    result: Ext4Result<Ext4Extent>,
) -> bool {
    match result {
        Ok(extent) => checked_extent_result(logical, physical, len, unwritten, Some(extent)),
        Err(_) => checked_extent_result(logical, physical, len, unwritten, None),
    }
}

pub(crate) open spec fn rewrite_prefix_selected(
    original: Ext4Extent,
    start: u32,
    len: u32,
) -> bool {
    extent_len(original) > 0
        && extent_end_representable(original)
        && extent_physical_start(original) <= Ext4Extent::MAX_PHYSICAL_START
        && original.ee_block <= start
        && (start as int) < extent_logical_end(original)
        && len > 0
        && len <= 32767
}

pub(crate) open spec fn rewrite_conditions(
    original: Ext4Extent,
    start: u32,
    len: u32,
    mode: SplitMode,
) -> bool {
    let write_end = start as int + len as int;
    let middle = extent_physical_block(original, start);
    rewrite_prefix_selected(original, start, len)
        && extent_is_unwritten(original) == split_mode_expected_unwritten(mode)
        && write_end <= extent_logical_end(original)
        && middle <= Ext4Extent::MAX_PHYSICAL_START
        && (write_end < extent_logical_end(original) ==>
            middle + len as nat <= Ext4Extent::MAX_PHYSICAL_START)
}

pub(crate) open spec fn rewrite_segment_at(
    segments: Seq<Ext4Extent>,
    original: Ext4Extent,
    start: u32,
    len: u32,
    mode: SplitMode,
    index: int,
) -> bool {
    let original_start = original.ee_block as int;
    let original_end = extent_logical_end(original);
    let original_physical = extent_physical_start(original);
    let left_len = start as int - original_start;
    let write_end = start as int + len as int;
    let right_len = original_end - write_end;
    let left_present = left_len > 0;
    let right_present = right_len > 0;
    let middle_index = if left_present { 1int } else { 0int };
    let right_index = middle_index + 1;
    0 <= index < segments.len() && if left_present && index == 0 {
        segments[0].ee_block == original.ee_block
            && extent_len(segments[0]) == left_len as u32
            && extent_physical_start(segments[0]) == original_physical
            && extent_is_unwritten(segments[0]) == extent_is_unwritten(original)
            && extent_end_representable(segments[0])
    } else if index == middle_index {
        segments[middle_index].ee_block == start
            && extent_len(segments[middle_index]) == len
            && extent_physical_start(segments[middle_index])
                == original_physical + left_len as nat
            && extent_is_unwritten(segments[middle_index])
                == split_mode_middle_unwritten(mode)
            && extent_end_representable(segments[middle_index])
    } else if right_present && index == right_index {
        segments[right_index].ee_block == write_end as u32
            && extent_len(segments[right_index]) == right_len as u32
            && extent_physical_start(segments[right_index])
                == original_physical + left_len as nat + len as nat
            && extent_is_unwritten(segments[right_index]) == extent_is_unwritten(original)
            && extent_end_representable(segments[right_index])
    } else {
        false
    }
}

pub(crate) open spec fn rewrite_segments_count(
    original: Ext4Extent,
    start: u32,
    len: u32,
    segments_len: int,
) -> bool {
    let left_len = start as int - original.ee_block as int;
    let right_len = extent_logical_end(original) - (start as int + len as int);
    segments_len
        == 1 + (if left_len > 0 { 1int } else { 0int })
            + (if right_len > 0 { 1int } else { 0int })
}

pub(crate) open spec fn rewrite_mapping_preserved(
    original: Ext4Extent,
    segments: Seq<Ext4Extent>,
) -> bool {
    forall|lblock: u32|
        extent_maps_block(original, lblock) <==> (
            exists|i: int|
                0 <= i < segments.len()
                    && extent_maps_block(segments[i], lblock)
                    && extent_physical_block(segments[i], lblock)
                        == extent_physical_block(original, lblock)
        )
}

pub(crate) open spec fn rewrite_leaf_result(
    original: Ext4Extent,
    start: u32,
    len: u32,
    mode: SplitMode,
    result: Ext4Result<alloc::vec::Vec<Ext4Extent>>,
) -> bool {
    rewrite_prefix_selected(original, start, len)
        && if rewrite_conditions(original, start, len, mode) {
            match result {
                Ok(replacement) => {
                    let segments = replacement@;
                    rewrite_segments_count(original, start, len, segments.len() as int)
                        && (forall|i: int|
                            0 <= i < segments.len() ==> rewrite_segment_at(
                                segments,
                                original,
                                start,
                                len,
                                mode,
                                i,
                            ))
                        && rewrite_mapping_preserved(original, segments)
                }
                Err(_) => false,
            }
        } else {
            result is Err
        }
}

pub(crate) open spec fn initialize_prepared_extent_ok(
    original: Ext4Extent,
    start: u32,
    len: u32,
) -> bool {
    original.ee_block == start
        && extent_len(original) == len
        && extent_is_unwritten(original)
}

pub(crate) open spec fn initialize_prepared_result(
    original: Ext4Extent,
    start: u32,
    len: u32,
    result: Ext4Result<Ext4Extent>,
) -> bool {
    if initialize_prepared_extent_ok(original, start, len) {
        match result {
            Ok(initialized) => {
                initialized.ee_block == start
                    && extent_len(initialized) == len
                    && extent_physical_start(initialized)
                        == extent_physical_start(original)
                    && !extent_is_unwritten(initialized)
                    && extent_end_representable(initialized)
            }
            Err(_) => false,
        }
    } else {
        result is Err
    }
}

pub(crate) open spec fn merge_conditions(
    left: Ext4Extent,
    right: Ext4Extent,
) -> bool {
    extent_len(left) > 0
        && extent_len(right) > 0
        && extent_is_unwritten(left) == extent_is_unwritten(right)
        && (left.ee_block as int) + (extent_len(left) as int) <= (u32::MAX as int)
        && (left.ee_block as int) + (extent_len(left) as int) == (right.ee_block as int)
        && extent_physical_start(left) + extent_len(left) as nat
            == extent_physical_start(right)
        && extent_len(left) as int + extent_len(right) as int
            <= if extent_is_unwritten(left) { 32767int } else { 32768int }
}

pub(crate) open spec fn merged_extent_from(left: Ext4Extent, raw_len: u16) -> Ext4Extent {
    Ext4Extent {
        ee_block: left.ee_block,
        ee_len: raw_len,
        ee_start_hi: left.ee_start_hi,
        ee_start_lo: left.ee_start_lo,
    }
}

pub(crate) open spec fn merge_mapping_preserved(
    left: Ext4Extent,
    right: Ext4Extent,
    raw_len: u16,
) -> bool {
    let merged = merged_extent_from(left, raw_len);
    extent_is_unwritten(merged) == extent_is_unwritten(left)
        && extent_len(merged) as int == extent_len(left) as int + extent_len(right) as int
        && extent_end_representable(merged)
        && forall|lblock: u32|
            (extent_maps_block(merged, lblock) <==> (
                extent_maps_block(left, lblock) || extent_maps_block(right, lblock)
            ))
            && (extent_maps_block(left, lblock) ==> (
                extent_physical_block(merged, lblock) == extent_physical_block(left, lblock)
                    && extent_is_unwritten(merged) == extent_is_unwritten(left)
            ))
            && (extent_maps_block(right, lblock) ==> (
                extent_physical_block(merged, lblock) == extent_physical_block(right, lblock)
                    && extent_is_unwritten(merged) == extent_is_unwritten(right)
            ))
}

pub(crate) open spec fn merged_leaf_result(
    left: Ext4Extent,
    right: Ext4Extent,
    result: Ext4Result<Option<u16>>,
) -> bool {
    match result {
        Ok(Some(raw_len)) => {
            merge_conditions(left, right)
                && raw_len == (if extent_is_unwritten(left) {
                    (((extent_len(left) + extent_len(right)) as u16) + 0x8000u16) as u16
                } else {
                    (extent_len(left) + extent_len(right)) as u16
                })
                && merge_mapping_preserved(left, right, raw_len)
        }
        Ok(None) => !merge_conditions(left, right),
        Err(_) => false,
    }
}
pub(crate) proof fn lemma_extent_len_bound(ext: Ext4Extent)
    ensures
        extent_len(ext) <= 32768u32,
{
    if ext.ee_len == 0x8000u16 {
        assert(extent_len(ext) == 32768u32);
    } else if ext.ee_len > 0x8000u16 {
        assert(extent_len(ext) == (ext.ee_len - 0x8000u16) as u32);
        assert(ext.ee_len - 0x8000u16 <= 0x7fffu16);
    } else {
        assert(extent_len(ext) == ext.ee_len as u32);
        assert(ext.ee_len as u32 <= 32768u32);
    }
}

pub(crate) proof fn lemma_extent_physical_start_bound(ext: Ext4Extent)
    ensures
        extent_physical_start(ext) <= Ext4Extent::MAX_PHYSICAL_START,
{
    assert(ext.ee_start_hi as nat <= 0xffff);
    assert(ext.ee_start_lo as nat <= 0xffff_ffff);
}

/// Decoding and re-encoding preserves every nonzero on-disk length, including
/// the initialized length 0x8000. Zero decodes to an unencodable empty run.
pub(crate) proof fn lemma_decode_encode_len(raw: u16)
    ensures
        encode_len_result(
            decode_extent_len(raw),
            extent_raw_is_unwritten(raw),
            if raw == 0 { None } else { Some(raw) },
        ),
{
    if raw > 0x8000u16 {
        assert(1 <= decode_extent_len(raw) <= 32767);
        assert(decode_extent_len(raw) + 0x8000 == raw as int);
    } else {
        assert(decode_extent_len(raw) == raw as u32);
    }
}

pub(crate) proof fn lemma_encode_len_properties(
    len: u32,
    unwritten: bool,
    result: Option<u16>,
)
    requires
        encode_len_result(len, unwritten, result),
    ensures
        match result {
            Some(raw) => {
                extent_length_codec_accepts(len, unwritten)
                    && decode_extent_len(raw) == len
                    && extent_raw_is_unwritten(raw) == unwritten
            }
            None => !extent_length_codec_accepts(len, unwritten),
        },
{
    if len == 0 {
        assert(result is None);
        assert(!extent_length_codec_accepts(len, unwritten));
    } else if unwritten {
        if len > 32767 {
            assert(result is None);
            assert(!extent_length_codec_accepts(len, unwritten));
        } else {
            let raw: u16 = (((len as u16) + 0x8000u16) as u16);
            assert(result == Some(raw));
            assert(raw > 0x8000u16);
            assert((raw - 0x8000u16) as u32 == len);
            assert(decode_extent_len(raw) == len);
            assert(extent_raw_is_unwritten(raw) == unwritten);
            assert(extent_length_codec_accepts(len, unwritten));
        }
    } else if len > 32768 {
        assert(result is None);
        assert(!extent_length_codec_accepts(len, unwritten));
    } else if len == 32768 {
        assert(result == Some(0x8000u16));
        assert(decode_extent_len(0x8000u16) == 32768u32);
        assert(extent_raw_is_unwritten(0x8000u16) == false);
        assert(extent_length_codec_accepts(len, unwritten));
    } else {
        let raw: u16 = len as u16;
        assert(result == Some(raw));
        assert(raw <= 0x7fffu16);
        assert(raw as u32 == len);
        assert(decode_extent_len(raw) == len);
        assert(extent_raw_is_unwritten(raw) == false);
        assert(extent_length_codec_accepts(len, unwritten));
    }
}

pub(crate) proof fn lemma_constructed_physical_start(
    ext: Ext4Extent,
    physical: u64,
)
    requires
        physical <= Ext4Extent::MAX_PHYSICAL_START,
        ext.ee_start_hi == (((physical / 0x1_0000_0000) % 0x1_0000) as u16),
        ext.ee_start_lo == ((physical % 0x1_0000_0000) as u32),
    ensures
        extent_physical_start(ext) == physical as nat,
{
    let x: int = physical as int;
    let c: int = 0x1_0000_0000;
    let q: int = x / c;
    let r: int = x % c;
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(x, c);
    vstd::arithmetic::div_mod::lemma_remainder(x, c);
    assert(x == c * q + r);
    assert(0 <= x - c * q < c);
    assert(0 <= r < c);
    vstd::arithmetic::div_mod::lemma_div_basics_4(x, c);
    vstd::arithmetic::div_mod::lemma_div_is_ordered(x, 0xffff_ffff_ffff, c);
    assert((0xffff_ffff_ffffint / 0x1_0000_0000int) == 0xffffint) by (compute_only);
    assert(0 <= q <= 0xffff);
    assert(q < 0x1_0000);
    assert(q % 0x1_0000 == q);
    assert((physical / 0x1_0000_0000) as int == q);
    assert((physical % 0x1_0000_0000) as int == r);
    assert(ext.ee_start_hi as int == q);
    assert(ext.ee_start_lo as int == r);
    assert(extent_physical_start(ext) == physical as nat);
}

pub(crate) proof fn lemma_merge_raw_len(
    left_len: u32,
    right_len: u32,
    unwritten: bool,
    raw_len: u16,
)
    requires
        left_len > 0,
        right_len > 0,
        left_len as int + right_len as int
            <= if unwritten { 32767int } else { 32768int },
        encode_len_result((left_len + right_len) as u32, unwritten, Some(raw_len)),
    ensures
        raw_len == (if unwritten {
            (((left_len + right_len) as u16) + 0x8000u16) as u16
        } else {
            (left_len + right_len) as u16
        }),
{
    let total: u32 = (left_len + right_len) as u32;
    if unwritten {
        assert(total > 0 && total <= 32767);
        assert(raw_len == ((total as u16) + 0x8000u16) as u16);
    } else if total == 32768 {
        assert(raw_len == 0x8000u16);
        assert(total as u16 == 0x8000u16);
    } else {
        assert(total < 32768);
        assert(raw_len == total as u16);
    }
}

pub(crate) proof fn lemma_rewrite_lengths(
    original: Ext4Extent,
    start: u32,
    len: u32,
    mode: SplitMode,
    left: u32,
    right: u32,
)
    requires
        rewrite_conditions(original, start, len, mode),
        left as int == start as int - original.ee_block as int,
        right as int == extent_logical_end(original) - (start as int + len as int),
    ensures
        left != 0 ==> extent_length_codec_accepts(left, extent_is_unwritten(original)),
        extent_length_codec_accepts(len, split_mode_middle_unwritten(mode)),
        right != 0 ==> extent_length_codec_accepts(right, extent_is_unwritten(original)),
{
    lemma_extent_len_bound(original);
    assert(left as int + len as int + right as int == extent_len(original));
    assert(left < extent_len(original) && right < extent_len(original));
}

/// The middle is always emitted. Its optional neighbors are the only other
/// possible indices, so the three local facts cover the entire replacement.
pub(crate) proof fn lemma_rewrite_segments(
    original: Ext4Extent,
    start: u32,
    len: u32,
    mode: SplitMode,
    segments: Seq<Ext4Extent>,
)
    requires
        rewrite_conditions(original, start, len, mode),
        rewrite_segments_count(original, start, len, segments.len() as int),
        rewrite_segment_at(segments, original, start, len, mode, 0),
        segments.len() > 1 ==> rewrite_segment_at(segments, original, start, len, mode, 1),
        segments.len() > 2 ==> rewrite_segment_at(segments, original, start, len, mode, 2),
    ensures
        forall|i: int| 0 <= i < segments.len() ==>
            rewrite_segment_at(segments, original, start, len, mode, i),
        rewrite_mapping_preserved(original, segments),
{
    assert(1 <= segments.len() <= 3);
    assert forall|i: int| 0 <= i < segments.len() implies
        rewrite_segment_at(segments, original, start, len, mode, i) by {
        assert(i == 0 || i == 1 || i == 2);
    }
    lemma_rewrite_mapping_preserved(original, start, len, mode, segments);
}

pub(crate) proof fn lemma_rewrite_mapping_preserved(
    original: Ext4Extent,
    start: u32,
    len: u32,
    mode: SplitMode,
    segments: Seq<Ext4Extent>,
)
    requires
        rewrite_conditions(original, start, len, mode),
        rewrite_segments_count(original, start, len, segments.len() as int),
        forall|i: int|
            0 <= i < segments.len() ==> rewrite_segment_at(
                segments,
                original,
                start,
                len,
                mode,
                i,
            ),
    ensures
        rewrite_mapping_preserved(original, segments),
{
    let original_start: int = original.ee_block as int;
    let original_end: int = extent_logical_end(original);
    let original_physical: nat = extent_physical_start(original);
    let left_len: int = start as int - original_start;
    let write_end: int = start as int + len as int;
    let right_len: int = original_end - write_end;
    let left_present: bool = left_len > 0;
    let right_present: bool = right_len > 0;
    let middle_index: int = if left_present { 1int } else { 0int };
    let right_index: int = middle_index + 1;
    assert(segments.len() as int
        == 1 + (if left_present { 1int } else { 0int })
            + (if right_present { 1int } else { 0int }));
    assert(left_len <= extent_len(original) as int - 1);
    assert(write_end <= original_end);
    assert(right_len >= 0);
    assert forall|lblock: u32|
        extent_maps_block(original, lblock) <==> (
            exists|i: int|
                0 <= i < segments.len()
                    && extent_maps_block(segments[i], lblock)
                    && extent_physical_block(segments[i], lblock)
                        == extent_physical_block(original, lblock)
        ) by {
        let lb: int = lblock as int;
        if extent_maps_block(original, lblock) {
            if left_present && lb < start as int {
                assert(0 <= 0 && 0 < segments.len());
                assert(rewrite_segment_at(segments, original, start, len, mode, 0));
                assert(segments[0].ee_block == original.ee_block);
                assert(extent_len(segments[0]) == left_len as u32);
                assert(extent_physical_start(segments[0]) == original_physical);
                assert(extent_maps_block(segments[0], lblock));
                assert(extent_physical_block(segments[0], lblock)
                    == extent_physical_block(original, lblock));
                assert(exists|i: int|
                    0 <= i < segments.len()
                        && extent_maps_block(segments[i], lblock)
                        && extent_physical_block(segments[i], lblock)
                            == extent_physical_block(original, lblock));
            } else if lb < write_end {
                assert(0 <= middle_index && middle_index < segments.len());
                assert(rewrite_segment_at(
                    segments,
                    original,
                    start,
                    len,
                    mode,
                    middle_index,
                ));
                assert(segments[middle_index].ee_block == start);
                assert(extent_len(segments[middle_index]) == len);
                assert(extent_physical_start(segments[middle_index])
                    == original_physical + left_len as nat);
                assert(extent_maps_block(segments[middle_index], lblock));
                assert(extent_physical_block(segments[middle_index], lblock)
                    == extent_physical_block(original, lblock));
                assert(exists|i: int|
                    0 <= i < segments.len()
                        && extent_maps_block(segments[i], lblock)
                        && extent_physical_block(segments[i], lblock)
                            == extent_physical_block(original, lblock));
            } else {
                assert(right_present);
                assert(0 <= right_index && right_index < segments.len());
                assert(rewrite_segment_at(
                    segments,
                    original,
                    start,
                    len,
                    mode,
                    right_index,
                ));
                assert(segments[right_index].ee_block == write_end as u32);
                assert(extent_len(segments[right_index]) == right_len as u32);
                assert(extent_physical_start(segments[right_index])
                    == original_physical + left_len as nat + len as nat);
                assert(extent_maps_block(segments[right_index], lblock));
                assert(extent_physical_block(segments[right_index], lblock)
                    == extent_physical_block(original, lblock));
                assert(exists|i: int|
                    0 <= i < segments.len()
                        && extent_maps_block(segments[i], lblock)
                        && extent_physical_block(segments[i], lblock)
                            == extent_physical_block(original, lblock));
            }
        } else {
            assert forall|i: int|
                0 <= i < segments.len()
                    && extent_maps_block(segments[i], lblock)
                    && extent_physical_block(segments[i], lblock)
                        == extent_physical_block(original, lblock)
                implies false by {
                assert(rewrite_segment_at(segments, original, start, len, mode, i));
                if left_present && i == 0 {
                    assert(segments[0].ee_block == original.ee_block);
                    assert(extent_len(segments[0]) == left_len as u32);
                    assert(extent_maps_block(original, lblock));
                } else if i == middle_index {
                    assert(segments[middle_index].ee_block == start);
                    assert(extent_len(segments[middle_index]) == len);
                    assert(extent_maps_block(original, lblock));
                } else if right_present && i == right_index {
                    assert(segments[right_index].ee_block == write_end as u32);
                    assert(extent_len(segments[right_index]) == right_len as u32);
                    assert(extent_maps_block(original, lblock));
                } else {
                    assert(false);
                }
            };
            assert(!exists|i: int|
                0 <= i < segments.len()
                    && extent_maps_block(segments[i], lblock)
                    && extent_physical_block(segments[i], lblock)
                        == extent_physical_block(original, lblock));
        }
    };
}

pub(crate) proof fn lemma_merge_mapping_preserved(
    left: Ext4Extent,
    right: Ext4Extent,
    raw_len: u16,
)
    requires
        merge_conditions(left, right),
        extent_end_representable(right),
        extent_raw_is_unwritten(raw_len) == extent_raw_is_unwritten(left.ee_len),
        decode_extent_len(raw_len) == extent_len(left) + extent_len(right),
    ensures
        merge_mapping_preserved(left, right, raw_len),
{
    let merged = merged_extent_from(left, raw_len);
    assert(extent_is_unwritten(merged) == extent_is_unwritten(left));
    assert(extent_len(merged) as int
        == extent_len(left) as int + extent_len(right) as int);
    assert(extent_logical_end(merged) == extent_logical_end(right));
    assert(extent_end_representable(merged));
    assert forall|lblock: u32|
        (
            (extent_maps_block(merged, lblock) <==> (
                extent_maps_block(left, lblock) || extent_maps_block(right, lblock)
            ))
                && (extent_maps_block(left, lblock) ==> (
                    extent_physical_block(merged, lblock)
                        == extent_physical_block(left, lblock)
                        && extent_is_unwritten(merged) == extent_is_unwritten(left)
                ))
                && (extent_maps_block(right, lblock) ==> (
                    extent_physical_block(merged, lblock)
                        == extent_physical_block(right, lblock)
                        && extent_is_unwritten(merged) == extent_is_unwritten(right)
                ))
        ) by {
        if extent_maps_block(left, lblock) {
            assert(extent_maps_block(merged, lblock));
            assert(extent_physical_block(merged, lblock)
                == extent_physical_block(left, lblock));
        }
        if extent_maps_block(right, lblock) {
            assert(extent_maps_block(merged, lblock));
            assert(extent_physical_block(merged, lblock)
                == extent_physical_block(right, lblock));
        }
        if extent_maps_block(merged, lblock) {
            if (lblock as int) < (left.ee_block as int) + (extent_len(left) as int) {
                assert(extent_maps_block(left, lblock));
            } else {
                assert(extent_maps_block(right, lblock));
            }
        }
    }
}

} // verus!
