//! Mathematical views, specifications, and lemmas for page-table map planning.
//!
//! Proof notes identify reviewed obligations. Changes to these definitions or
//! the production contracts attached to them still require manual review.

use vstd::prelude::*;
#[cfg(verus_only)]
use vstd::{
    arithmetic::{
        div_mod::*,
        mul::*,
        power::pow,
        power2::{lemma_pow2_adds, lemma_pow2_strictly_increases, pow2},
    },
    layout::unsigned_int_max_values,
    std_specs::num::next_multiple_of,
};

#[cfg(verus_only)]
use crate::plan::{FrameCountError, LeafWalkOutcome, PlannedChunk, WalkOutcome};

verus! {

pub open spec fn approved_geometry(page_size: int, level_bits: Seq<usize>) -> bool {
    (page_size == 4096 && level_bits == seq![9usize, 9usize, 9usize])
        || (page_size == 16384
            && level_bits == seq![11usize, 11usize, 11usize, 11usize])
}

pub open spec fn level_span(page_size: int, level: int) -> int {
    if page_size == 4096 {
        if level == 1 {
            4096
        } else if level == 2 {
            2097152
        } else if level == 3 {
            1073741824
        } else {
            0
        }
    } else if page_size == 16384 {
        if level == 1 {
            16384
        } else if level == 2 {
            33554432
        } else if level == 3 {
            68719476736
        } else if level == 4 {
            140737488355328
        } else {
            0
        }
    } else {
        0
    }
}

pub open spec fn bits_sum(bits: Seq<usize>, start: int, end: int) -> int
    decreases if start < end { end - start } else { 0 },
{
    if 0 <= start && start < end && end <= bits.len() {
        bits[start] as int + bits_sum(bits, start + 1, end)
    } else {
        0
    }
}

pub open spec fn rounded_page_size(size: int, page_size: int) -> int {
    if page_size > 0 {
        next_multiple_of(size, page_size)
    } else {
        size
    }
}

pub open spec fn geometry_level_span_contract(
    page_size: int,
    level: int,
    result: int,
) -> bool {
    result == level_span(page_size, level)
}

pub open spec fn mapping_request_acceptance_contract(
    page_size: int,
    vaddr: int,
    paddr: int,
    size: int,
    result_is_ok: bool,
) -> bool {
    result_is_ok <==> mapping_request_valid(page_size, vaddr, paddr, size)
}

pub open spec fn chunk_decision_contract(
    level: int,
    level_size: int,
    max_block_level: int,
    allow_huge: bool,
    vaddr: int,
    paddr: int,
    end_vaddr: int,
    covered: int,
    huge: bool,
    leaf: bool,
) -> bool {
    &&& covered == chunk_covered(level_size, vaddr, end_vaddr)
    &&& covered > 0
    &&& covered <= level_size
    &&& huge == chunk_huge(
        level,
        level_size,
        max_block_level,
        allow_huge,
        vaddr,
        paddr,
        end_vaddr,
    )
    &&& leaf == (level == 1 || huge)
    &&& (huge ==> vaddr % level_size == 0)
}

pub open spec fn walk_ordered_coverage_contract(
    page_size: int,
    level: int,
    level_size: int,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    result: WalkOutcome,
) -> bool {
    match result {
        WalkOutcome::Complete => exists|log: Seq<PlannedChunk>| (
            trace_ordered(
                page_size,
                level,
                level_size,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                end_vaddr,
                log,
            )
            && trace_end_vaddr(log, start_vaddr) == if level == 1 {
                align_up_page(end_vaddr, page_size)
            } else {
                end_vaddr
            }
            && trace_end_paddr(log, start_paddr) - start_paddr
                == trace_end_vaddr(log, start_vaddr) - start_vaddr
            && traced_child_ranges_compose(
                page_size,
                start_vaddr,
                start_paddr,
                end_vaddr,
                log,
            )
        ),
        _ => true,
    }
}

pub open spec fn walk_complete_log_contract(
    page_size: int,
    level: int,
    level_size: int,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
) -> bool {
    &&& trace_ordered(
        page_size,
        level,
        level_size,
        max_block_level,
        allow_huge,
        start_vaddr,
        start_paddr,
        end_vaddr,
        log,
    )
    &&& trace_end_vaddr(log, start_vaddr) == if level == 1 {
        align_up_page(end_vaddr, page_size)
    } else {
        end_vaddr
    }
    &&& trace_end_paddr(log, start_paddr) - start_paddr
        == trace_end_vaddr(log, start_vaddr) - start_vaddr
    &&& traced_child_ranges_compose(
        page_size,
        start_vaddr,
        start_paddr,
        end_vaddr,
        log,
    )
}

pub open spec fn walk_outcome_is_callback(result: WalkOutcome) -> bool {
    match result {
        WalkOutcome::Callback { .. } => true,
        _ => false,
    }
}

pub open spec fn callback_results_all_ok(results: Seq<bool>) -> bool {
    forall|i: int| 0 <= i && i < results.len() ==> #[trigger] results[i]
}

pub proof fn lemma_callback_results_all_ok_append(a: Seq<bool>, b: Seq<bool>)
    requires
        callback_results_all_ok(a),
        callback_results_all_ok(b),
    ensures
        callback_results_all_ok(a.add(b)),
{
    assert forall|i: int| 0 <= i && i < a.add(b).len() implies #[trigger] a.add(b)[i] by {
        if i < a.len() {
            assert(a.add(b)[i] == a[i]);
        } else {
            assert(a.add(b)[i] == b[i - a.len()]);
        }
    }
}

pub open spec fn walk_visit_results_contract(
    log_len: int,
    results: Seq<bool>,
    result: WalkOutcome,
) -> bool {
    match result {
        WalkOutcome::Complete => {
            callback_results_all_ok(results) && results.len() == log_len
        }
        WalkOutcome::Callback { completed, .. } => {
            completed as int >= 0 && results.len() == completed as int + 1
            && (forall|i: int|
                0 <= i && i < completed as int ==> #[trigger] results[i])
            && !results[completed as int]
            && log_len == completed as int
        }
        WalkOutcome::VirtualAddressOverflow { completed, .. }
        | WalkOutcome::PhysicalAddressOverflow { completed, .. } => {
            completed as int >= 0 && results.len() == completed as int
            && callback_results_all_ok(results)
            && log_len == completed as int
        }
    }
}

pub open spec fn walk_error_trace_contract(
    page_size: int,
    level: int,
    level_size: int,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
    result: WalkOutcome,
) -> bool {
    match result {
        WalkOutcome::Complete => true,
        WalkOutcome::Callback { completed, attempted } => {
            trace_ordered(
                page_size,
                level,
                level_size,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                end_vaddr,
                log,
            )
            && log.len() == completed as int
            && planned_chunk_valid(
                page_size,
                level,
                level_size,
                max_block_level,
                allow_huge,
                end_vaddr,
                attempted,
            )
            && attempted.start_vaddr as int == trace_end_vaddr(log, start_vaddr)
            && attempted.start_paddr as int == trace_end_paddr(log, start_paddr)
            && attempted.start_paddr as int - start_paddr
                == attempted.start_vaddr as int - start_vaddr
        }
        WalkOutcome::VirtualAddressOverflow { completed, base, advance }
        | WalkOutcome::PhysicalAddressOverflow { completed, base, advance } => {
            trace_ordered(
                page_size,
                level,
                level_size,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                end_vaddr,
                log,
            )
            && log.len() == completed as int
            && base as int + advance as int > usize::MAX as int
        }
    }
}

pub open spec fn table_frames_counts_contract(
    level: int,
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    result_is_ok: bool,
    frames: int,
) -> bool {
    result_is_ok ==> frames == table_count(
        level,
        page_size,
        level_bits,
        max_block_level,
        allow_huge,
        start_vaddr,
        start_paddr,
        end_vaddr,
    )
}

pub open spec fn table_frames_error_contract(
    result: Result<usize, FrameCountError>,
) -> bool {
    match result {
        Ok(_) => true,
        Err(FrameCountError::VirtualAddress { base, advance }) => {
            base as int + advance as int > usize::MAX as int
        }
        Err(FrameCountError::PhysicalAddress { base, advance }) => {
            base as int + advance as int > usize::MAX as int
        }
        Err(FrameCountError::TooManyFrames { frames, additional }) => {
            frames as int + additional as int > usize::MAX as int
        }
    }
}

pub open spec fn mapping_request_valid(
    page_size: int,
    vaddr: int,
    paddr: int,
    size: int,
) -> bool {
    page_size > 0 && size > 0 && vaddr % page_size == 0 && paddr % page_size == 0
        && rounded_page_size(size, page_size) <= usize::MAX as int
        && vaddr + rounded_page_size(size, page_size) <= usize::MAX as int
        && paddr + rounded_page_size(size, page_size) <= usize::MAX as int
}

pub open spec fn align_up_page(value: int, page_size: int) -> int {
    if page_size <= 0 || value % page_size == 0 {
        value
    } else {
        value + (page_size - value % page_size)
    }
}

pub open spec fn entry_boundary(vaddr: int, level_size: int) -> int {
    vaddr + (level_size - vaddr % level_size)
}

pub open spec fn chunk_covered(level_size: int, vaddr: int, end_vaddr: int) -> int {
    let remaining = end_vaddr - vaddr;
    let entry_remaining = level_size - vaddr % level_size;
    if remaining < entry_remaining {
        remaining
    } else {
        entry_remaining
    }
}

pub proof fn lemma_chunk_covered_props(level_size: int, vaddr: int, end_vaddr: int)
    requires
        0 <= vaddr,
        vaddr < end_vaddr,
        level_size > 0,
    ensures
        chunk_covered(level_size, vaddr, end_vaddr) > 0,
        chunk_covered(level_size, vaddr, end_vaddr) <= end_vaddr - vaddr,
        chunk_covered(level_size, vaddr, end_vaddr) <= level_size - vaddr % level_size,
        chunk_covered(level_size, vaddr, end_vaddr) < end_vaddr - vaddr
            ==> chunk_covered(level_size, vaddr, end_vaddr) == level_size - vaddr % level_size,
{
    lemma_remainder_props(vaddr, level_size);
    let remaining = end_vaddr - vaddr;
    let entry_remaining = level_size - vaddr % level_size;
    assert(remaining > 0);
    assert(entry_remaining > 0);
    if remaining < entry_remaining {
        assert(chunk_covered(level_size, vaddr, end_vaddr) == remaining);
    } else {
        assert(chunk_covered(level_size, vaddr, end_vaddr) == entry_remaining);
    }
}

pub open spec fn chunk_huge(
    level: int,
    level_size: int,
    max_block_level: int,
    allow_huge: bool,
    vaddr: int,
    paddr: int,
    end_vaddr: int,
) -> bool {
    level > 1 && allow_huge && level <= max_block_level
        && chunk_covered(level_size, vaddr, end_vaddr) == level_size
        && paddr % level_size == 0
}

pub open spec fn chunk_advance(chunk: PlannedChunk) -> int {
    if chunk.leaf {
        chunk.level_size as int
    } else {
        chunk.covered as int
    }
}

pub open spec fn chunk_next_vaddr(chunk: PlannedChunk) -> int {
    chunk.start_vaddr as int + chunk_advance(chunk)
}

pub open spec fn chunk_next_paddr(chunk: PlannedChunk) -> int {
    chunk.start_paddr as int + chunk_advance(chunk)
}

pub open spec fn planned_chunk_valid(
    page_size: int,
    level: int,
    level_size: int,
    max_block_level: int,
    allow_huge: bool,
    end_vaddr: int,
    chunk: PlannedChunk,
) -> bool {
    let v = chunk.start_vaddr as int;
    let p = chunk.start_paddr as int;
    let covered = chunk.covered as int;
    &&& v < end_vaddr
    &&& v % page_size == 0
    &&& chunk.level_size as int == level_size
    &&& covered == chunk_covered(level_size, v, end_vaddr)
    &&& chunk.huge == chunk_huge(level, level_size, max_block_level, allow_huge, v, p, end_vaddr)
    &&& chunk.leaf == (level == 1 || chunk.huge)
    &&& chunk.table_end_vaddr as int == (if chunk.leaf { v } else { v + covered })
    &&& chunk_advance(chunk) > 0
    &&& chunk_advance(chunk) <= level_size
    &&& (chunk.huge ==> v % level_size == 0)
}

pub open spec fn trace_ordered(
    page_size: int,
    level: int,
    level_size: int,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
) -> bool {
    &&& forall|i: int|
        0 <= i && i < log.len() ==> #[trigger] planned_chunk_valid(
            page_size,
            level,
            level_size,
            max_block_level,
            allow_huge,
            end_vaddr,
            log[i],
        )
    &&& (log.len() > 0 ==> log[0].start_vaddr as int == start_vaddr)
    &&& (log.len() > 0 ==> log[0].start_paddr as int == start_paddr)
    &&& (forall|i: int|
        0 <= i && i + 1 < log.len() ==> log[i + 1].start_vaddr as int == #[trigger] chunk_next_vaddr(
            log[i],
        ) && log[i + 1].start_paddr as int == chunk_next_paddr(log[i]))
    &&& (forall|i: int|
        0 <= i && i < log.len() ==> chunk_next_paddr(log[i]) - start_paddr == #[trigger] chunk_next_vaddr(
            log[i],
        ) - start_vaddr)
    &&& (forall|i: int|
        0 <= i && i < log.len() - 1 ==> {
            &&& (log[i].leaf ==> log[i].covered as int == level_size)
            &&& (!log[i].leaf ==> log[i].table_end_vaddr as int % level_size == 0)
            &&& chunk_next_vaddr(log[i]) < end_vaddr
        })
}

pub open spec fn trace_end_vaddr(log: Seq<PlannedChunk>, start_vaddr: int) -> int {
    if log.len() == 0 {
        start_vaddr
    } else {
        chunk_next_vaddr(log[log.len() - 1])
    }
}

pub open spec fn trace_end_paddr(log: Seq<PlannedChunk>, start_paddr: int) -> int {
    if log.len() == 0 {
        start_paddr
    } else {
        chunk_next_paddr(log[log.len() - 1])
    }
}

/// Rounded virtual end covered by a traced chunk together with its child range.
pub open spec fn chunk_rounded_vaddr_end(chunk: PlannedChunk, page_size: int) -> int {
    if chunk.leaf {
        chunk_next_vaddr(chunk)
    } else {
        align_up_page(chunk_next_vaddr(chunk), page_size)
    }
}

/// Parent/child composition relation on the chunks actually emitted by a walk.
///
/// For every emitted chunk, the next chunk starts at the rounded child end of
/// the previous chunk; the final chunk ends at the rounded request end. The
/// physical offset is preserved through the rounded child end.
pub open spec fn traced_child_ranges_compose(
    page_size: int,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
) -> bool {
    forall|i: int| 0 <= i && i < log.len() ==> {
        let chunk = log[i];
        let rounded_end = chunk_rounded_vaddr_end(chunk, page_size);
        let rounded_paddr_end = chunk.start_paddr as int + (rounded_end - chunk.start_vaddr as int);
        &&& #[trigger] chunk_rounded_vaddr_end(log[i], page_size) == rounded_end
        &&& rounded_end == if i + 1 < log.len() {
            log[i + 1].start_vaddr as int
        } else {
            align_up_page(end_vaddr, page_size)
        }
        &&& rounded_paddr_end == if i + 1 < log.len() {
            log[i + 1].start_paddr as int
        } else {
            start_paddr + (align_up_page(end_vaddr, page_size) - start_vaddr)
        }
        &&& chunk.start_paddr as int - start_paddr == chunk.start_vaddr as int - start_vaddr
    }
}

/// Views a leaf chunk at its table level for the recursive leaf-plan proof.
pub open spec fn leaf_view(
    level: int,
    chunk: PlannedChunk,
) -> (int, int, int, int, int, bool) {
    (
        level,
        chunk.start_vaddr as int,
        chunk.start_paddr as int,
        chunk.level_size as int,
        chunk.covered as int,
        chunk.huge,
    )
}

/// Views a single-level chunk log at the supplied level.
pub open spec fn leaf_views(
    level: int,
    log: Seq<PlannedChunk>,
) -> Seq<(int, int, int, int, int, bool)>
    decreases log.len(),
{
    if log.len() == 0 {
        Seq::empty()
    } else {
        seq![leaf_view(level, log[0])].add(
            leaf_views(level, log.subrange(1, log.len() as int)),
        )
    }
}

/// Complete leaf sequence of the recursive mapping plan, in visit order.
pub open spec fn recursive_leaf_plan(
    level: int,
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
) -> Seq<(int, int, int, int, int, bool)>
    decreases
        level,
        if start_vaddr < end_vaddr { end_vaddr - start_vaddr } else { 0 },
{
    if level < 1 || level > level_bits.len()
        || !approved_geometry(page_size, level_bits)
        || start_vaddr < 0
        || start_paddr < 0
    {
        Seq::empty()
    } else if start_vaddr >= end_vaddr {
        Seq::empty()
    } else {
        let level_size = level_span(page_size, level);
        let covered = chunk_covered(level_size, start_vaddr, end_vaddr);
        let huge = chunk_huge(
            level,
            level_size,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        );
        if level_size <= 0 || covered <= 0 {
            Seq::empty()
        } else if level == 1 || huge {
            seq![(level, start_vaddr, start_paddr, level_size, covered, huge)].add(
                recursive_leaf_plan(
                    level,
                    page_size,
                    level_bits,
                    max_block_level,
                    allow_huge,
                    start_vaddr + level_size,
                    start_paddr + level_size,
                    end_vaddr,
                ),
            )
        } else {
            let child_end = start_vaddr + covered;
            recursive_leaf_plan(
                level - 1,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                child_end,
            )
                .add(
                    recursive_leaf_plan(
                        level,
                        page_size,
                        level_bits,
                        max_block_level,
                        allow_huge,
                        child_end,
                        start_paddr + covered,
                        end_vaddr,
                    ),
                )
        }
    }
}

pub open spec fn callback_event(
    level: int,
    chunk: PlannedChunk,
    end_vaddr: int,
) -> (int, int, int, int, int, bool, bool, int, int) {
    (
        level,
        chunk.start_vaddr as int,
        chunk.start_paddr as int,
        chunk.level_size as int,
        chunk.covered as int,
        chunk.huge,
        chunk.leaf,
        chunk.table_end_vaddr as int,
        end_vaddr,
    )
}

pub open spec fn callback_event_leaf_view(
    event: (int, int, int, int, int, bool, bool, int, int),
) -> (int, int, int, int, int, bool) {
    (event.0, event.1, event.2, event.3, event.4, event.5)
}

pub open spec fn recursive_callback_plan(
    level: int,
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
) -> Seq<(int, int, int, int, int, bool, bool, int, int)>
    decreases
        level,
        if start_vaddr < end_vaddr { end_vaddr - start_vaddr } else { 0 },
{
    if level < 1 || level > level_bits.len()
        || !approved_geometry(page_size, level_bits)
        || start_vaddr < 0
        || start_paddr < 0
    {
        Seq::empty()
    } else if start_vaddr >= end_vaddr {
        Seq::empty()
    } else {
        let level_size = level_span(page_size, level);
        let covered = chunk_covered(level_size, start_vaddr, end_vaddr);
        let huge = chunk_huge(
            level,
            level_size,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        );
        if level_size <= 0 || covered <= 0 {
            Seq::empty()
        } else if level == 1 || huge {
            seq![(
                level,
                start_vaddr,
                start_paddr,
                level_size,
                covered,
                huge,
                true,
                start_vaddr,
                end_vaddr,
            )].add(recursive_callback_plan(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr + level_size,
                start_paddr + level_size,
                end_vaddr,
            ))
        } else {
            let child_end = start_vaddr + covered;
            seq![(
                level,
                start_vaddr,
                start_paddr,
                level_size,
                covered,
                huge,
                false,
                child_end,
                end_vaddr,
            )].add(recursive_callback_plan(
                level - 1,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                child_end,
            )).add(recursive_callback_plan(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                child_end,
                start_paddr + covered,
                end_vaddr,
            ))
        }
    }
}

pub open spec fn callback_events_of_log(
    level: int,
    log: Seq<PlannedChunk>,
    end_vaddr: int,
) -> Seq<(int, int, int, int, int, bool, bool, int, int)>
    decreases log.len(),
{
    if log.len() == 0 {
        Seq::empty()
    } else {
        seq![callback_event(level, log[0], end_vaddr)].add(
            callback_events_of_log(
                level,
                log.subrange(1, log.len() as int),
                end_vaddr,
            ),
        )
    }
}

pub open spec fn callback_events_leaves(
    events: Seq<(int, int, int, int, int, bool, bool, int, int)>,
    results: Seq<bool>,
) -> Seq<(int, int, int, int, int, bool)>
    decreases events.len(),
{
    if events.len() == 0 || results.len() == 0 {
        Seq::empty()
    } else {
        let rest = callback_events_leaves(
            events.subrange(1, events.len() as int),
            results.subrange(1, results.len() as int),
        );
        if events[0].6 && results[0] {
            seq![callback_event_leaf_view(events[0])].add(rest)
        } else {
            rest
        }
    }
}

pub open spec fn next_leaf_vaddr_after(
    leaves: Seq<(int, int, int, int, int, bool)>,
    start_vaddr: int,
) -> int {
    if leaves.len() == 0 {
        start_vaddr
    } else {
        let last = leaves[leaves.len() - 1];
        last.1 + last.3
    }
}

pub proof fn lemma_seq_concat4<A>(
    first: Seq<A>,
    second: Seq<A>,
    third: Seq<A>,
    fourth: Seq<A>,
)
    ensures
        first.add(second.add(third.add(fourth)))
            == ((first.add(second)).add(third)).add(fourth),
{
    vstd::seq_lib::lemma_concat_associative(second, third, fourth);
    vstd::seq_lib::lemma_concat_associative(first, second, third.add(fourth));
    vstd::seq_lib::lemma_concat_associative(first.add(second), third, fourth);
    vstd::seq_lib::lemma_concat_associative(first, second.add(third), fourth);
    vstd::seq_lib::lemma_concat_associative(first, second, third);
    assert(first.add(second.add(third.add(fourth)))
        == first.add((second.add(third)).add(fourth)));
    assert(first.add(second.add(third.add(fourth)))
        == (first.add(second.add(third))).add(fourth));
    assert(first.add(second.add(third))
        == (first.add(second)).add(third));
    assert(first.add(second.add(third.add(fourth)))
        == ((first.add(second)).add(third)).add(fourth));
}

pub proof fn lemma_next_leaf_vaddr_after_append(
    prefix: Seq<(int, int, int, int, int, bool)>,
    suffix: Seq<(int, int, int, int, int, bool)>,
    start_vaddr: int,
)
    ensures
        next_leaf_vaddr_after(prefix.add(suffix), start_vaddr)
            == if suffix.len() > 0 {
                next_leaf_vaddr_after(suffix, start_vaddr)
            } else {
                next_leaf_vaddr_after(prefix, start_vaddr)
            },
{
    if suffix.len() == 0 {
        assert(prefix.add(suffix) == prefix);
    } else {
        let combined = prefix.add(suffix);
        assert(combined.len() == prefix.len() + suffix.len());
        assert(combined[combined.len() - 1]
            == suffix[suffix.len() - 1]);
        assert(next_leaf_vaddr_after(combined, start_vaddr)
            == next_leaf_vaddr_after(suffix, start_vaddr));
    }
}

pub proof fn lemma_next_leaf_vaddr_after_nonempty_ignores_start(
    leaves: Seq<(int, int, int, int, int, bool)>,
    first_start: int,
    second_start: int,
)
    requires
        leaves.len() > 0,
    ensures
        next_leaf_vaddr_after(leaves, first_start)
            == next_leaf_vaddr_after(leaves, second_start),
{
    let last = leaves[leaves.len() - 1];
    assert(next_leaf_vaddr_after(leaves, first_start) == last.1 + last.3);
    assert(next_leaf_vaddr_after(leaves, second_start) == last.1 + last.3);
}

pub proof fn lemma_recursive_leaf_plan_nonempty(
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    level: int,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
)
    requires
        approved_geometry(page_size, level_bits),
        1 <= level && level <= level_bits.len(),
        page_size > 0,
        start_vaddr >= 0,
        start_paddr >= 0,
        end_vaddr >= 0,
        start_vaddr < end_vaddr,
    ensures
        recursive_leaf_plan(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ).len() > 0,
    decreases level,
{
    lemma_level_span_multiple(page_size, level_bits, level);
    let level_size = level_span(page_size, level);
    assert(level_size > 0);
    lemma_chunk_covered_props(level_size, start_vaddr, end_vaddr);
    let covered = chunk_covered(level_size, start_vaddr, end_vaddr);
    let huge = chunk_huge(
        level,
        level_size,
        max_block_level,
        allow_huge,
        start_vaddr,
        start_paddr,
        end_vaddr,
    );
    assert(level_span(page_size, level) == level_size);
    assert(covered > 0);
    if level == 1 || huge {
        assert(recursive_leaf_plan(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ) == seq![(
            level,
            start_vaddr,
            start_paddr,
            level_size,
            covered,
            huge,
        )].add(recursive_leaf_plan(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr + level_size,
            start_paddr + level_size,
            end_vaddr,
        )));
    } else {
        assert(level > 1);
        assert(1 <= level - 1 && level - 1 <= level_bits.len());
        let child_end = start_vaddr + covered;
        assert(start_vaddr < child_end);
        assert(child_end <= end_vaddr);
        lemma_recursive_leaf_plan_nonempty(
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            level - 1,
            start_vaddr,
            start_paddr,
            child_end,
        );
        let child_plan = recursive_leaf_plan(
            level - 1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            child_end,
        );
        assert(child_plan.len() > 0);
        assert(recursive_leaf_plan(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ) == child_plan.add(recursive_leaf_plan(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            child_end,
            start_paddr + covered,
            end_vaddr,
        )));
    }
}

#[cfg_attr(all(feature = "verus", verus_only), verifier::rlimit(200))]
pub proof fn lemma_recursive_leaf_plan_next_aligned(
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    level: int,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
)
    requires
        approved_geometry(page_size, level_bits),
        1 <= level && level <= level_bits.len(),
        page_size > 0,
        start_vaddr >= 0,
        start_paddr >= 0,
        end_vaddr >= 0,
        start_vaddr % page_size == 0,
        start_vaddr <= end_vaddr,
    ensures
        next_leaf_vaddr_after(
            recursive_leaf_plan(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                end_vaddr,
            ),
            start_vaddr,
        ) == align_up_page(end_vaddr, page_size),
    decreases level, if start_vaddr < end_vaddr { end_vaddr - start_vaddr } else { 0 },
{
    if start_vaddr == end_vaddr {
        assert(recursive_leaf_plan(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ) == Seq::empty());
        lemma_align_up_page_divisible(start_vaddr, page_size);
        assert(next_leaf_vaddr_after(Seq::empty(), start_vaddr)
            == align_up_page(end_vaddr, page_size));
        return;
    }
    assert(start_vaddr < end_vaddr);
    lemma_level_span_multiple(page_size, level_bits, level);
    let level_size = level_span(page_size, level);
    assert(level_size > 0);
    assert(level_size % page_size == 0);
    lemma_chunk_covered_props(level_size, start_vaddr, end_vaddr);
    let covered = chunk_covered(level_size, start_vaddr, end_vaddr);
    let huge = chunk_huge(
        level,
        level_size,
        max_block_level,
        allow_huge,
        start_vaddr,
        start_paddr,
        end_vaddr,
    );
    assert(covered > 0);
    assert(level_span(page_size, level) == level_size);
    if level == 1 || huge {
        let leaf = (
            level,
            start_vaddr,
            start_paddr,
            level_size,
            covered,
            huge,
        );
        let next_vaddr = start_vaddr + level_size;
        let next_paddr = start_paddr + level_size;
        let rest = recursive_leaf_plan(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            next_vaddr,
            next_paddr,
            end_vaddr,
        );
        assert(recursive_leaf_plan(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ) == seq![leaf].add(rest));
        if next_vaddr < end_vaddr {
            assert(next_vaddr % page_size == 0);
            lemma_recursive_leaf_plan_next_aligned(
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                level,
                next_vaddr,
                next_paddr,
                end_vaddr,
            );
            assert(rest.len() > 0);
            lemma_next_leaf_vaddr_after_append(seq![leaf], rest, start_vaddr);
            lemma_next_leaf_vaddr_after_nonempty_ignores_start(
                rest,
                start_vaddr,
                next_vaddr,
            );
            assert(next_leaf_vaddr_after(seq![leaf].add(rest), start_vaddr)
                == align_up_page(end_vaddr, page_size));
        } else {
            assert(rest == Seq::empty());
            assert(seq![leaf].add(rest) == seq![leaf]);
            if level == 1 {
                assert(level_size == page_size);
                assert(start_vaddr < end_vaddr);
                assert(end_vaddr <= start_vaddr + page_size);
                lemma_aligned_ceiling(start_vaddr, end_vaddr, page_size);
                assert(next_leaf_vaddr_after(seq![leaf], start_vaddr)
                    == start_vaddr + page_size);
            } else {
                assert(huge);
                assert(chunk_huge(
                    level,
                    level_size,
                    max_block_level,
                    allow_huge,
                    start_vaddr,
                    start_paddr,
                    end_vaddr,
                ));
                assert(covered == level_size);
                assert(start_vaddr + level_size <= end_vaddr);
                assert(next_vaddr == end_vaddr);
                lemma_align_up_page_divisible(end_vaddr, page_size);
                assert(next_leaf_vaddr_after(seq![leaf], start_vaddr)
                    == end_vaddr);
            }
        }
    } else {
        assert(level > 1);
        let child_end = start_vaddr + covered;
        assert(start_vaddr < child_end);
        assert(child_end <= end_vaddr);
        assert(1 <= level - 1 && level - 1 <= level_bits.len());
        let child_plan = recursive_leaf_plan(
            level - 1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            child_end,
        );
        let rest = recursive_leaf_plan(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            child_end,
            start_paddr + covered,
            end_vaddr,
        );
        assert(recursive_leaf_plan(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ) == child_plan.add(rest));
        lemma_recursive_leaf_plan_next_aligned(
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            level - 1,
            start_vaddr,
            start_paddr,
            child_end,
        );
        assert(next_leaf_vaddr_after(child_plan, start_vaddr)
            == align_up_page(child_end, page_size));
        if child_end < end_vaddr {
            assert(covered < end_vaddr - start_vaddr);
            assert(covered == level_size - start_vaddr % level_size);
            assert(child_end
                == entry_boundary(start_vaddr, level_size));
            lemma_boundary_page_aligned(start_vaddr, level_size, page_size);
            assert(child_end % page_size == 0);
            assert(child_end < end_vaddr);
            lemma_recursive_leaf_plan_next_aligned(
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                level,
                child_end,
                start_paddr + covered,
                end_vaddr,
            );
            lemma_recursive_leaf_plan_nonempty(
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                level,
                child_end,
                start_paddr + covered,
                end_vaddr,
            );
            assert(rest.len() > 0);
            lemma_next_leaf_vaddr_after_append(child_plan, rest, start_vaddr);
            lemma_next_leaf_vaddr_after_nonempty_ignores_start(
                rest,
                start_vaddr,
                child_end,
            );
            assert(next_leaf_vaddr_after(child_plan.add(rest), start_vaddr)
                == align_up_page(end_vaddr, page_size));
        } else {
            assert(child_end == end_vaddr);
            assert(rest == Seq::empty());
            assert(child_plan.add(rest) == child_plan);
            assert(align_up_page(child_end, page_size)
                == align_up_page(end_vaddr, page_size));
            assert(next_leaf_vaddr_after(child_plan.add(rest), start_vaddr)
                == align_up_page(end_vaddr, page_size));
        }
    }
}

pub open spec fn is_callback_plan_prefix(
    prefix: Seq<(int, int, int, int, int, bool, bool, int, int)>,
    whole: Seq<(int, int, int, int, int, bool, bool, int, int)>,
) -> bool {
    exists|tail: Seq<(int, int, int, int, int, bool, bool, int, int)>| whole == prefix.add(tail)
}

pub proof fn lemma_callback_plan_prefix_from_append(
    prefix: Seq<(int, int, int, int, int, bool, bool, int, int)>,
    tail: Seq<(int, int, int, int, int, bool, bool, int, int)>,
)
    ensures
        is_callback_plan_prefix(prefix, prefix.add(tail)),
{
    assert(prefix.add(tail) == prefix.add(tail));
}

pub open spec fn recursive_leaf_coverage_contract(
    page_size: int,
    level: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    outcome: LeafWalkOutcome,
    callback_error_present: bool,
    leaves: Seq<(int, int, int, int, int, bool)>,
) -> bool {
    match outcome {
        LeafWalkOutcome::Complete => {
            &&& !callback_error_present
            &&& leaves == recursive_leaf_plan(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                end_vaddr,
            )
        }
        LeafWalkOutcome::Callback => callback_error_present,
        LeafWalkOutcome::VirtualAddressOverflow { base, advance } => {
            !callback_error_present && base as int + advance as int > usize::MAX as int
        }
        LeafWalkOutcome::PhysicalAddressOverflow { base, advance } => {
            !callback_error_present && base as int + advance as int > usize::MAX as int
        }
    }
}

pub open spec fn is_leaf_plan_prefix(
    prefix: Seq<(int, int, int, int, int, bool)>,
    whole: Seq<(int, int, int, int, int, bool)>,
) -> bool {
    exists|tail: Seq<(int, int, int, int, int, bool)>| whole == prefix.add(tail)
}

pub proof fn lemma_leaf_plan_prefix_from_append(
    prefix: Seq<(int, int, int, int, int, bool)>,
    tail: Seq<(int, int, int, int, int, bool)>,
)
    ensures
        is_leaf_plan_prefix(prefix, prefix.add(tail)),
{
    assert(prefix.add(tail) == prefix.add(tail));
}

pub proof fn lemma_leaf_views_len(level: int, log: Seq<PlannedChunk>)
    ensures
        leaf_views(level, log).len() == log.len(),
    decreases log.len(),
{
    if log.len() == 0 {
    } else {
        let tail = log.subrange(1, log.len() as int);
        lemma_leaf_views_len(level, tail);
        assert(leaf_views(level, log)
            == seq![leaf_view(level, log[0])].add(leaf_views(level, tail)));
    }
}

pub open spec fn callback_results_ends_with_failure(results: Seq<bool>) -> bool {
    results.len() > 0
    && (forall|i: int|
        0 <= i && i < results.len() - 1 ==> #[trigger] results[i])
    && !results[results.len() - 1]
}

pub proof fn lemma_callback_results_ends_with_failure_append(
    prefix: Seq<bool>,
    failing: Seq<bool>,
)
    requires
        callback_results_all_ok(prefix),
        callback_results_ends_with_failure(failing),
    ensures
        callback_results_ends_with_failure(prefix.add(failing)),
{
    let added = prefix.add(failing);
    assert(added.len() == prefix.len() + failing.len());
    assert(added[added.len() - 1] == failing[failing.len() - 1]);
    assert forall|i: int|
        0 <= i && i < added.len() - 1 implies #[trigger] added[i] by
    {
        if i < prefix.len() {
            assert(added[i] == prefix[i]);
        } else {
            assert(added[i] == failing[i - prefix.len()]);
        }
    }
}

pub open spec fn recursive_leaf_trace_contract(
    page_size: int,
    level: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    outcome: LeafWalkOutcome,
    callback_error_present: bool,
    leaves: Seq<(int, int, int, int, int, bool)>,
    events: Seq<(int, int, int, int, int, bool, bool, int, int)>,
    visit_results: Seq<bool>,
    attempted: Option<(int, PlannedChunk, int)>,
) -> bool {
    let plan = recursive_leaf_plan(
        level,
        page_size,
        level_bits,
        max_block_level,
        allow_huge,
        start_vaddr,
        start_paddr,
        end_vaddr,
    );
    let callback_plan = recursive_callback_plan(
        level,
        page_size,
        level_bits,
        max_block_level,
        allow_huge,
        start_vaddr,
        start_paddr,
        end_vaddr,
    );
    match outcome {
        LeafWalkOutcome::Complete => {
            &&& !callback_error_present
            &&& leaves == plan
            &&& events == callback_plan
            &&& events.len() == visit_results.len()
            &&& callback_results_all_ok(visit_results)
            &&& leaves == callback_events_leaves(events, visit_results)
            &&& attempted is None
        }
        LeafWalkOutcome::Callback => {
            &&& callback_error_present
            &&& is_leaf_plan_prefix(leaves, plan)
            &&& is_callback_plan_prefix(events, callback_plan)
            &&& events.len() == visit_results.len()
            &&& callback_results_ends_with_failure(visit_results)
            &&& leaves == callback_events_leaves(events, visit_results)
            &&& match attempted {
                None => false,
                Some((attempted_level, chunk, attempted_end)) => {
                    &&& start_vaddr <= chunk.start_vaddr as int
                    &&& chunk.start_vaddr as int
                        == next_leaf_vaddr_after(leaves, start_vaddr)
                    &&& callback_event(attempted_level, chunk, attempted_end)
                        == events[events.len() - 1]
                }
            }
        }
        LeafWalkOutcome::VirtualAddressOverflow { base, advance }
        | LeafWalkOutcome::PhysicalAddressOverflow { base, advance } => {
            &&& !callback_error_present
            &&& base as int + advance as int > usize::MAX as int
            &&& is_leaf_plan_prefix(leaves, plan)
            &&& is_callback_plan_prefix(events, callback_plan)
            &&& events.len() == visit_results.len()
            &&& callback_results_all_ok(visit_results)
            &&& leaves == callback_events_leaves(events, visit_results)
            &&& attempted is None
        }
    }
}

#[verifier::opaque]
pub open spec fn table_count(
    level: int,
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    vaddr: int,
    paddr: int,
    end_vaddr: int,
) -> int
    decreases
        level,
        if vaddr < end_vaddr { end_vaddr - vaddr } else { 0 },
{
    if level < 1 || level > level_bits.len()
        || !approved_geometry(page_size, level_bits)
    {
        0
    } else if level == 1 || vaddr >= end_vaddr {
        0
    } else {
        let level_size = level_span(page_size, level);
        let covered = chunk_covered(level_size, vaddr, end_vaddr);
        let huge = chunk_huge(
            level,
            level_size,
            max_block_level,
            allow_huge,
            vaddr,
            paddr,
            end_vaddr,
        );
        if huge {
            table_count(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                vaddr + level_size,
                paddr + level_size,
                end_vaddr,
            )
        } else {
            let child_end = vaddr + covered;
            1 + table_count(
                level - 1,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                vaddr,
                paddr,
                child_end,
            ) + table_count(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                child_end,
                paddr + covered,
                end_vaddr,
            )
        }
    }
}

pub proof fn lemma_table_count_step(
    level: int,
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    vaddr: int,
    paddr: int,
    end_vaddr: int,
    huge: bool,
    covered: int,
)
    requires
        approved_geometry(page_size, level_bits),
        1 <= level && level <= level_bits.len(),
        level > 1,
        vaddr < end_vaddr,
        huge == chunk_huge(
            level,
            level_span(page_size, level),
            max_block_level,
            allow_huge,
            vaddr,
            paddr,
            end_vaddr,
        ),
        covered == chunk_covered(
            level_span(page_size, level),
            vaddr,
            end_vaddr,
        ),
    ensures
        table_count(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            vaddr,
            paddr,
            end_vaddr,
        ) == if huge {
            table_count(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                vaddr + level_span(page_size, level),
                paddr + level_span(page_size, level),
                end_vaddr,
            )
        } else {
            1 + table_count(
                level - 1,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                vaddr,
                paddr,
                vaddr + covered,
            ) + table_count(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                vaddr + covered,
                paddr + covered,
                end_vaddr,
            )
        },
{
    reveal(table_count);
}

pub proof fn lemma_table_count_zero(
    level: int,
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    vaddr: int,
    paddr: int,
    end_vaddr: int,
)
    requires
        (level < 1 || level > level_bits.len()
            || !approved_geometry(page_size, level_bits)
            || level == 1
            || vaddr >= end_vaddr),
    ensures
        table_count(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            vaddr,
            paddr,
            end_vaddr,
        ) == 0,
{
    reveal(table_count);
}

pub proof fn lemma_align_up_page_at_least(value: int, page_size: int)
    requires
        value >= 0,
        page_size > 0,
    ensures
        align_up_page(value, page_size) >= value,
{
    if value % page_size == 0 {
    } else {
        lemma_remainder_props(value, page_size);
        assert(align_up_page(value, page_size)
            == value + (page_size - value % page_size));
        assert(page_size - value % page_size > 0);
    }
}

#[cfg_attr(all(feature = "verus", verus_only), verifier::rlimit(100))]
pub proof fn lemma_level1_leaf_plan_matches_log(
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
)
    requires
        approved_geometry(page_size, level_bits),
        page_size > 0,
        start_vaddr >= 0,
        start_paddr >= 0,
        end_vaddr >= 0,
        start_vaddr % page_size == 0,
        trace_ordered(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
            log,
        ),
        trace_end_vaddr(log, start_vaddr) == align_up_page(end_vaddr, page_size),
        trace_end_paddr(log, start_paddr) - start_paddr
            == trace_end_vaddr(log, start_vaddr) - start_vaddr,
    ensures
        leaf_views(1, log) == recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ),
    decreases log.len(),
{
    if log.len() == 0 {
        assert(trace_end_vaddr(log, start_vaddr) == start_vaddr);
        lemma_align_up_page_at_least(end_vaddr, page_size);
        assert(start_vaddr >= end_vaddr);
        assert(recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ) == Seq::empty());
    } else {
        let chunk = log[0];
        assert(planned_chunk_valid(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            end_vaddr,
            chunk,
        ));
        assert(chunk.start_vaddr as int == start_vaddr);
        assert(chunk.start_paddr as int == start_paddr);
        assert((chunk.start_vaddr as int) < end_vaddr);
        assert(chunk.start_vaddr as int % page_size == 0);
        assert(chunk.level_size as int == page_size);
        assert(chunk.covered as int == chunk_covered(
            page_size,
            start_vaddr,
            end_vaddr,
        ));
        assert(!chunk.huge);
        assert(chunk.leaf);
        assert(chunk.table_end_vaddr as int == start_vaddr);
        assert(chunk_advance(chunk) == page_size);
        assert(recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ) == seq![(
            1,
            start_vaddr,
            start_paddr,
            page_size,
            chunk_covered(page_size, start_vaddr, end_vaddr),
            false,
        )].add(recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
        )));
        let tail = log.subrange(1, log.len() as int);
        assert(tail.len() == log.len() - 1);
        assert(trace_ordered(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
            tail,
        ));
        if log.len() == 1 {
            assert(tail.len() == 0);
            assert(trace_end_vaddr(tail, start_vaddr + page_size)
                == start_vaddr + page_size);
            assert(trace_end_vaddr(log, start_vaddr) == start_vaddr + page_size);
            assert(align_up_page(end_vaddr, page_size)
                == start_vaddr + page_size);
            assert(trace_end_paddr(tail, start_paddr + page_size)
                == start_paddr + page_size);
        } else {
            assert(trace_end_vaddr(tail, start_vaddr + page_size)
                == trace_end_vaddr(log, start_vaddr));
            assert(trace_end_paddr(tail, start_paddr + page_size)
                == trace_end_paddr(log, start_paddr));
        }
        lemma_mod_adds(start_vaddr, page_size, page_size);
        assert((start_vaddr + page_size) % page_size == 0);
        lemma_level1_leaf_plan_matches_log(
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
            tail,
        );
        assert(leaf_views(1, log)
            == seq![leaf_view(1, chunk)].add(leaf_views(1, tail)));
        assert(leaf_view(1, chunk) == (
            1,
            start_vaddr,
            start_paddr,
            page_size,
            chunk_covered(page_size, start_vaddr, end_vaddr),
            false,
        ));
    }
}

pub proof fn lemma_callback_events_leaves_singleton(
    event: (int, int, int, int, int, bool, bool, int, int),
    result: bool,
)
    ensures
        callback_events_leaves(seq![event], seq![result])
            == if event.6 && result {
                seq![callback_event_leaf_view(event)]
            } else {
                Seq::empty()
            },
{
    assert(seq![event].len() == 1);
    assert(seq![result].len() == 1);
    assert(seq![event][0] == event);
    assert(seq![result][0] == result);
    assert(seq![event].subrange(1, 1) == Seq::empty());
    assert(seq![result].subrange(1, 1) == Seq::empty());
    assert(callback_events_leaves(Seq::empty(), Seq::empty())
        == Seq::empty());
}

pub proof fn lemma_level1_trace_log_all_leaf(
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
)
    requires
        approved_geometry(page_size, level_bits),
        page_size > 0,
        trace_ordered(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
            log,
        ),
    ensures
        forall|i: int| 0 <= i && i < log.len() ==> log[i].leaf,
{
    assert forall|i: int| 0 <= i && i < log.len() implies log[i].leaf by {
        assert(planned_chunk_valid(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            end_vaddr,
            log[i],
        ));
        assert(log[i].leaf == (1 == 1 || log[i].huge));
    }
}

pub proof fn lemma_callback_events_leaves_append(
    events_a: Seq<(int, int, int, int, int, bool, bool, int, int)>,
    results_a: Seq<bool>,
    events_b: Seq<(int, int, int, int, int, bool, bool, int, int)>,
    results_b: Seq<bool>,
)
    requires
        events_a.len() == results_a.len(),
        events_b.len() == results_b.len(),
    ensures
        callback_events_leaves(events_a.add(events_b), results_a.add(results_b))
            == callback_events_leaves(events_a, results_a)
                .add(callback_events_leaves(events_b, results_b)),
    decreases events_a.len(),
{
    if events_a.len() == 0 {
        assert(events_a == Seq::empty());
        assert(results_a == Seq::empty());
        assert(callback_events_leaves(events_a, results_a) == Seq::empty());
    } else {
        let event = events_a[0];
        let result = results_a[0];
        let tail_events = events_a.subrange(1, events_a.len() as int);
        let tail_results = results_a.subrange(1, results_a.len() as int);
        assert(tail_events.len() == tail_results.len());
        lemma_callback_events_leaves_append(
            tail_events,
            tail_results,
            events_b,
            results_b,
        );
        assert(events_a.add(events_b)
            == seq![event].add(tail_events.add(events_b)));
        assert(results_a.add(results_b)
            == seq![result].add(tail_results.add(results_b)));
        assert(events_a.add(events_b).len() > 0);
        assert(results_a.add(results_b).len() > 0);
        assert(events_a.add(events_b)[0] == event);
        assert(results_a.add(results_b)[0] == result);
        assert(events_a.add(events_b).subrange(
            1,
            events_a.add(events_b).len() as int,
        ) == tail_events.add(events_b));
        assert(results_a.add(results_b).subrange(
            1,
            results_a.add(results_b).len() as int,
        ) == tail_results.add(results_b));
        assert(callback_events_leaves(events_a, results_a)
            == if event.6 && result {
                seq![callback_event_leaf_view(event)]
                    .add(callback_events_leaves(tail_events, tail_results))
            } else {
                callback_events_leaves(tail_events, tail_results)
            });
        assert(callback_events_leaves(events_a.add(events_b), results_a.add(results_b))
            == if event.6 && result {
                seq![callback_event_leaf_view(event)].add(
                    callback_events_leaves(
                        tail_events.add(events_b),
                        tail_results.add(results_b),
                    ),
                )
            } else {
                callback_events_leaves(
                    tail_events.add(events_b),
                    tail_results.add(results_b),
                )
            });
        if event.6 && result {
            vstd::seq_lib::lemma_concat_associative(
                seq![callback_event_leaf_view(event)],
                callback_events_leaves(tail_events, tail_results),
                callback_events_leaves(events_b, results_b),
            );
        }
    }
}

pub proof fn lemma_callback_events_of_log_len(
    level: int,
    log: Seq<PlannedChunk>,
    end_vaddr: int,
)
    ensures
        callback_events_of_log(level, log, end_vaddr).len() == log.len(),
    decreases log.len(),
{
    if log.len() == 0 {
    } else {
        let tail = log.subrange(1, log.len() as int);
        lemma_callback_events_of_log_len(level, tail, end_vaddr);
        assert(callback_events_of_log(level, log, end_vaddr)
            == seq![callback_event(level, log[0], end_vaddr)]
                .add(callback_events_of_log(level, tail, end_vaddr)));
    }
}

pub proof fn lemma_trace_end_vaddr_ge_start(
    page_size: int,
    level: int,
    level_size: int,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
)
    requires
        page_size > 0,
        start_vaddr >= 0,
        start_paddr >= 0,
        end_vaddr >= 0,
        trace_ordered(
            page_size,
            level,
            level_size,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
            log,
        ),
    ensures
        trace_end_vaddr(log, start_vaddr) >= start_vaddr,
    decreases log.len(),
{
    if log.len() == 0 {
        assert(trace_end_vaddr(log, start_vaddr) == start_vaddr);
    } else {
        let chunk = log[0];
        assert(planned_chunk_valid(
            page_size,
            level,
            level_size,
            max_block_level,
            allow_huge,
            end_vaddr,
            chunk,
        ));
        assert(chunk.start_vaddr as int == start_vaddr);
        assert(chunk_advance(chunk) >= 1);
        let tail = log.subrange(1, log.len() as int);
        if tail.len() == 0 {
            assert(trace_end_vaddr(log, start_vaddr)
                == chunk_next_vaddr(chunk));
            assert(chunk_next_vaddr(chunk) > start_vaddr);
        } else {
            assert(trace_ordered(
                page_size,
                level,
                level_size,
                max_block_level,
                allow_huge,
                chunk_next_vaddr(chunk),
                chunk_next_paddr(chunk),
                end_vaddr,
                tail,
            ));
            lemma_trace_end_vaddr_ge_start(
                page_size,
                level,
                level_size,
                max_block_level,
                allow_huge,
                chunk_next_vaddr(chunk),
                chunk_next_paddr(chunk),
                end_vaddr,
                tail,
            );
            assert(trace_end_vaddr(tail, chunk_next_vaddr(chunk))
                == trace_end_vaddr(log, start_vaddr));
            assert(chunk_next_vaddr(chunk) > start_vaddr);
        }
    }
}

pub proof fn lemma_trace_end_paddr_offset(
    page_size: int,
    level: int,
    level_size: int,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
)
    requires
        trace_ordered(
            page_size,
            level,
            level_size,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
            log,
        ),
    ensures
        trace_end_paddr(log, start_paddr) - start_paddr
            == trace_end_vaddr(log, start_vaddr) - start_vaddr,
{
    if log.len() == 0 {
        assert(trace_end_paddr(log, start_paddr) == start_paddr);
        assert(trace_end_vaddr(log, start_vaddr) == start_vaddr);
    } else {
        let last = log[log.len() - 1];
        assert(trace_end_vaddr(log, start_vaddr) == chunk_next_vaddr(last));
        assert(trace_end_paddr(log, start_paddr) == chunk_next_paddr(last));
    }
}

pub proof fn lemma_callback_events_of_log_leaves(
    log: Seq<PlannedChunk>,
    end_vaddr: int,
    results: Seq<bool>,
)
    requires
        results.len() == log.len(),
        callback_results_all_ok(results),
        forall|i: int| 0 <= i && i < log.len() ==> log[i].leaf,
    ensures
        callback_events_leaves(callback_events_of_log(1, log, end_vaddr), results)
            == leaf_views(1, log),
    decreases log.len(),
{
    if log.len() == 0 {
        assert(callback_events_of_log(1, log, end_vaddr) == Seq::empty());
        assert(leaf_views(1, log) == Seq::empty());
    } else {
        let tail = log.subrange(1, log.len() as int);
        let tail_results = results.subrange(1, results.len() as int);
        assert(tail_results.len() == tail.len());
        assert(callback_results_all_ok(tail_results));
        assert(results[0]);
        assert(log[0].leaf);
        assert(callback_event(1, log[0], end_vaddr).6);
        assert forall|i: int| 0 <= i && i < tail.len() implies tail[i].leaf by {
            assert(tail[i] == log[i + 1]);
        }
        lemma_callback_events_of_log_leaves(tail, end_vaddr, tail_results);
        assert(callback_events_of_log(1, log, end_vaddr)
            == seq![callback_event(1, log[0], end_vaddr)]
                .add(callback_events_of_log(1, tail, end_vaddr)));
        assert(results == seq![results[0]].add(tail_results));
        assert(callback_events_of_log(1, log, end_vaddr).len() > 0);
        assert(results.len() > 0);
        assert(callback_events_of_log(1, log, end_vaddr)[0]
            == callback_event(1, log[0], end_vaddr));
        assert(results[0] == results[0]);
        assert(callback_events_of_log(1, log, end_vaddr).subrange(
            1,
            callback_events_of_log(1, log, end_vaddr).len() as int,
        ) == callback_events_of_log(1, tail, end_vaddr));
        assert(results.subrange(1, results.len() as int) == tail_results);
        assert(callback_event_leaf_view(callback_event(1, log[0], end_vaddr))
            == leaf_view(1, log[0]));
        assert(callback_events_leaves(
            callback_events_of_log(1, log, end_vaddr),
            results,
        ) == seq![leaf_view(1, log[0])].add(leaf_views(1, tail)));
        assert(leaf_views(1, log)
            == seq![leaf_view(1, log[0])].add(leaf_views(1, tail)));
    }
}

pub proof fn lemma_level1_leaf_views_next_vaddr(
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
)
    requires
        approved_geometry(page_size, level_bits),
        page_size > 0,
        start_vaddr >= 0,
        start_paddr >= 0,
        end_vaddr >= 0,
        start_vaddr % page_size == 0,
        trace_ordered(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
            log,
        ),
    ensures
        next_leaf_vaddr_after(leaf_views(1, log), start_vaddr)
            == trace_end_vaddr(log, start_vaddr),
    decreases log.len(),
{
    if log.len() == 0 {
        assert(leaf_views(1, log) == Seq::empty());
        assert(trace_end_vaddr(log, start_vaddr) == start_vaddr);
    } else {
        let chunk = log[0];
        assert(planned_chunk_valid(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            end_vaddr,
            chunk,
        ));
        assert(chunk.start_vaddr as int == start_vaddr);
        assert(chunk.start_paddr as int == start_paddr);
        assert(chunk.level_size as int == page_size);
        assert(chunk.leaf);
        assert(chunk_advance(chunk) == page_size);
        let tail = log.subrange(1, log.len() as int);
        assert(leaf_views(1, log)
            == seq![leaf_view(1, chunk)].add(leaf_views(1, tail)));
        assert(trace_ordered(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
            tail,
        ));
        if tail.len() == 0 {
            assert(leaf_views(1, log) == seq![leaf_view(1, chunk)]);
            assert(trace_end_vaddr(log, start_vaddr)
                == chunk_next_vaddr(chunk));
            assert(chunk_next_vaddr(chunk) == start_vaddr + page_size);
            assert(next_leaf_vaddr_after(leaf_views(1, log), start_vaddr)
                == start_vaddr + page_size);
        } else {
            lemma_mod_adds(start_vaddr, page_size, page_size);
            assert((start_vaddr + page_size) % page_size == 0);
            lemma_level1_leaf_views_next_vaddr(
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr + page_size,
                start_paddr + page_size,
                end_vaddr,
                tail,
            );
            assert(trace_end_vaddr(tail, start_vaddr + page_size)
                == trace_end_vaddr(log, start_vaddr));
            assert(leaf_views(1, tail).len() > 0);
            assert(next_leaf_vaddr_after(leaf_views(1, log), start_vaddr)
                == next_leaf_vaddr_after(leaf_views(1, tail), start_vaddr + page_size));
        }
    }
}

#[cfg_attr(all(feature = "verus", verus_only), verifier::rlimit(100))]
pub proof fn lemma_level1_callback_events_prefix_after_trace(
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
)
    requires
        approved_geometry(page_size, level_bits),
        page_size > 0,
        start_vaddr >= 0,
        start_paddr >= 0,
        end_vaddr >= 0,
        start_vaddr % page_size == 0,
        trace_ordered(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
            log,
        ),
    ensures
        callback_events_of_log(1, log, end_vaddr).add(recursive_callback_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            trace_end_vaddr(log, start_vaddr),
            start_paddr + (trace_end_vaddr(log, start_vaddr) - start_vaddr),
            end_vaddr,
        )) == recursive_callback_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ),
    decreases log.len(),
{
    if log.len() == 0 {
        assert(trace_end_vaddr(log, start_vaddr) == start_vaddr);
        assert(start_paddr + (start_vaddr - start_vaddr) == start_paddr);
        assert(callback_events_of_log(1, log, end_vaddr) == Seq::empty());
        assert(Seq::empty().add(recursive_callback_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        )) == recursive_callback_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ));
    } else {
        let chunk = log[0];
        assert(planned_chunk_valid(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            end_vaddr,
            chunk,
        ));
        assert(chunk.start_vaddr as int == start_vaddr);
        assert(chunk.start_paddr as int == start_paddr);
        assert(chunk.level_size as int == page_size);
        assert(chunk.covered as int == chunk_covered(
            page_size,
            start_vaddr,
            end_vaddr,
        ));
        assert(!chunk.huge);
        assert(chunk.leaf);
        assert(chunk.table_end_vaddr as int == start_vaddr);
        assert(chunk_advance(chunk) == page_size);
        assert(callback_event(1, chunk, end_vaddr) == (
            1,
            start_vaddr,
            start_paddr,
            page_size,
            chunk_covered(page_size, start_vaddr, end_vaddr),
            false,
            true,
            start_vaddr,
            end_vaddr,
        ));
        assert(recursive_callback_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ) == seq![(
            1,
            start_vaddr,
            start_paddr,
            page_size,
            chunk_covered(page_size, start_vaddr, end_vaddr),
            false,
            true,
            start_vaddr,
            end_vaddr,
        )].add(recursive_callback_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
        )));
        let tail = log.subrange(1, log.len() as int);
        assert(trace_ordered(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
            tail,
        ));
        assert((start_vaddr + page_size) % page_size == 0);
        if log.len() == 1 {
            assert(tail.len() == 0);
            assert(trace_end_vaddr(tail, start_vaddr + page_size)
                == start_vaddr + page_size);
            assert(trace_end_vaddr(log, start_vaddr) == start_vaddr + page_size);
            assert(trace_end_paddr(tail, start_paddr + page_size)
                == start_paddr + page_size);
        } else {
            assert(trace_end_vaddr(tail, start_vaddr + page_size)
                == trace_end_vaddr(log, start_vaddr));
            assert(trace_end_paddr(tail, start_paddr + page_size)
                == trace_end_paddr(log, start_paddr));
        }
        lemma_level1_callback_events_prefix_after_trace(
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
            tail,
        );
        assert(callback_events_of_log(1, log, end_vaddr)
            == seq![callback_event(1, chunk, end_vaddr)]
                .add(callback_events_of_log(1, tail, end_vaddr)));
        assert(start_paddr + page_size + (trace_end_vaddr(tail, start_vaddr + page_size)
            - (start_vaddr + page_size)) == start_paddr
            + (trace_end_vaddr(log, start_vaddr) - start_vaddr));
        vstd::seq_lib::lemma_concat_associative(
            seq![callback_event(1, chunk, end_vaddr)],
            callback_events_of_log(1, tail, end_vaddr),
            recursive_callback_plan(
                1,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                trace_end_vaddr(log, start_vaddr),
                start_paddr + (trace_end_vaddr(log, start_vaddr) - start_vaddr),
                end_vaddr,
            ),
        );
    }
}

#[cfg_attr(all(feature = "verus", verus_only), verifier::rlimit(100))]
pub proof fn lemma_level1_leaf_plan_prefix_after_trace(
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
)
    requires
        approved_geometry(page_size, level_bits),
        page_size > 0,
        start_vaddr >= 0,
        start_paddr >= 0,
        end_vaddr >= 0,
        start_vaddr % page_size == 0,
        trace_ordered(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
            log,
        ),
    ensures
        leaf_views(1, log).add(recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            trace_end_vaddr(log, start_vaddr),
            start_paddr + (trace_end_vaddr(log, start_vaddr) - start_vaddr),
            end_vaddr,
        )) == recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ),
    decreases log.len(),
{
    if log.len() == 0 {
        assert(trace_end_vaddr(log, start_vaddr) == start_vaddr);
        assert(start_paddr + (start_vaddr - start_vaddr) == start_paddr);
        assert(Seq::empty().add(
            recursive_leaf_plan(
                1,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                end_vaddr,
            ),
        ) == recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ));
    } else {
        let chunk = log[0];
        assert(planned_chunk_valid(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            end_vaddr,
            chunk,
        ));
        assert(chunk.start_vaddr as int == start_vaddr);
        assert(chunk.start_paddr as int == start_paddr);
        assert((chunk.start_vaddr as int) < end_vaddr);
        assert(chunk.start_vaddr as int % page_size == 0);
        assert(chunk.level_size as int == page_size);
        assert(chunk.covered as int == chunk_covered(
            page_size,
            start_vaddr,
            end_vaddr,
        ));
        assert(!chunk.huge);
        assert(chunk.leaf);
        assert(chunk.table_end_vaddr as int == start_vaddr);
        assert(chunk_advance(chunk) == page_size);
        assert(recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ) == seq![(
            1,
            start_vaddr,
            start_paddr,
            page_size,
            chunk_covered(page_size, start_vaddr, end_vaddr),
            false,
        )].add(recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
        )));
        let tail = log.subrange(1, log.len() as int);
        assert(tail.len() == log.len() - 1);
        assert(trace_ordered(
            page_size,
            1,
            page_size,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
            tail,
        ));
        assert((start_vaddr + page_size) % page_size == 0);
        if log.len() == 1 {
            assert(tail.len() == 0);
            assert(trace_end_vaddr(tail, start_vaddr + page_size)
                == start_vaddr + page_size);
            assert(trace_end_vaddr(log, start_vaddr) == start_vaddr + page_size);
            assert(trace_end_paddr(tail, start_paddr + page_size)
                == start_paddr + page_size);
        } else {
            assert(trace_end_vaddr(tail, start_vaddr + page_size)
                == trace_end_vaddr(log, start_vaddr));
            assert(trace_end_paddr(tail, start_paddr + page_size)
                == trace_end_paddr(log, start_paddr));
        }
        lemma_level1_leaf_plan_prefix_after_trace(
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
            tail,
        );
        let rest = recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            trace_end_vaddr(log, start_vaddr),
            start_paddr + (trace_end_vaddr(log, start_vaddr) - start_vaddr),
            end_vaddr,
        );
        assert(start_paddr + page_size + (trace_end_vaddr(tail, start_vaddr + page_size)
            - (start_vaddr + page_size)) == start_paddr
            + (trace_end_vaddr(log, start_vaddr) - start_vaddr));
        assert(leaf_views(1, log)
            == seq![leaf_view(1, chunk)].add(leaf_views(1, tail)));
        assert(leaf_view(1, chunk) == (
            1,
            start_vaddr,
            start_paddr,
            page_size,
            chunk_covered(page_size, start_vaddr, end_vaddr),
            false,
        ));
        vstd::seq_lib::lemma_concat_associative(
            seq![leaf_view(1, chunk)],
            leaf_views(1, tail),
            rest,
        );
        assert(leaf_views(1, tail).add(rest) == recursive_leaf_plan(
            1,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr + page_size,
            start_paddr + page_size,
            end_vaddr,
        ));
    }
}

pub proof fn lemma_remainder_props(x: int, y: int)
    requires
        x >= 0,
        y > 0,
    ensures
        0 <= x % y && x % y < y,
{
    lemma_remainder_upper(x, y);
    lemma_remainder_lower(x, y);
}

pub proof fn lemma_next_multiple_at_least(x: int, y: int)
    requires
        x >= 0,
        y > 0,
    ensures
        next_multiple_of(x, y) >= x,
{
    if x % y == 0 {
        assert(next_multiple_of(x, y) == x);
    } else {
        assert(next_multiple_of(x, y) == x + (y - x % y));
        lemma_remainder_props(x, y);
        assert(y - x % y > 0);
    }
}

pub proof fn lemma_entry_boundary(vaddr: int, level_size: int)
    requires
        vaddr >= 0,
        level_size > 0,
    ensures
        vaddr < entry_boundary(vaddr, level_size)
            && entry_boundary(vaddr, level_size) <= vaddr + level_size,
        entry_boundary(vaddr, level_size) % level_size == 0,
{
    let r = vaddr % level_size;
    let boundary = vaddr + (level_size - r);
    lemma_remainder_props(vaddr, level_size);
    let q = vaddr / level_size;
    lemma_fundamental_div_mod(vaddr, level_size);
    assert(vaddr == level_size * q + r);
    assert(boundary == level_size * (q + 1)) by (nonlinear_arith)
        requires
            vaddr == level_size * q + r,
            r < level_size,
            boundary == vaddr + (level_size - r),
    ;
    lemma_mod_multiples_basic(q + 1, level_size);
    lemma_mul_is_commutative(q + 1, level_size);
    assert(boundary % level_size == 0);
    assert(vaddr < boundary);
    assert(boundary <= vaddr + level_size);
}

pub proof fn lemma_multiple_below_end(vaddr: int, end_vaddr: int, page_size: int)
    requires
        vaddr >= 0,
        vaddr < end_vaddr,
        page_size > 0,
        vaddr % page_size == 0,
    ensures
        vaddr <= (end_vaddr / page_size) * page_size,
{
    lemma_remainder_props(end_vaddr, page_size);
    lemma_fundamental_div_mod(end_vaddr, page_size);
    lemma_fundamental_div_mod(vaddr, page_size);
    let qv = vaddr / page_size;
    let qe = end_vaddr / page_size;
    let re = end_vaddr % page_size;
    assert(vaddr == page_size * qv);
    assert(end_vaddr == page_size * qe + re);
    if qv > qe {
        assert(qv >= qe + 1);
        lemma_mul_inequality(qe + 1, qv, page_size);
        lemma_mul_is_commutative(qe + 1, page_size);
        lemma_mul_is_commutative(qv, page_size);
        assert(page_size * (qe + 1) <= page_size * qv);
        assert(page_size * (qe + 1) == page_size * qe + page_size) by (nonlinear_arith);
        assert(page_size * qe + page_size > page_size * qe + re) by (nonlinear_arith)
            requires
                re < page_size,
        ;
        assert(vaddr > end_vaddr);
    }
    assert(qv <= qe);
    lemma_mul_inequality(qv, qe, page_size);
    lemma_mul_is_commutative(qv, page_size);
    lemma_mul_is_commutative(qe, page_size);
    assert(vaddr <= page_size * qe);
}

pub proof fn lemma_page_step_within_rounded_end(
    vaddr: int,
    end_vaddr: int,
    page_size: int,
)
    requires
        vaddr >= 0,
        vaddr < end_vaddr,
        page_size > 0,
        vaddr % page_size == 0,
    ensures
        vaddr + page_size <= align_up_page(end_vaddr, page_size),
{
    lemma_multiple_below_end(vaddr, end_vaddr, page_size);
    lemma_remainder_props(end_vaddr, page_size);
    let qe = end_vaddr / page_size;
    let re = end_vaddr % page_size;
    if re == 0 {
        lemma_fundamental_div_mod(vaddr, page_size);
        lemma_fundamental_div_mod(end_vaddr, page_size);
        let qv = vaddr / page_size;
        assert(vaddr == page_size * qv);
        assert(end_vaddr == page_size * qe);
        assert(qv < qe) by (nonlinear_arith)
            requires
                vaddr < end_vaddr,
                vaddr == page_size * qv,
                end_vaddr == page_size * qe,
                page_size > 0,
        ;
        lemma_mul_inequality(qv + 1, qe, page_size);
        lemma_mul_is_commutative(qv + 1, page_size);
        lemma_mul_is_commutative(qe, page_size);
        assert(page_size * (qv + 1) <= page_size * qe);
        assert(vaddr + page_size == page_size * (qv + 1)) by (nonlinear_arith)
            requires
                vaddr == page_size * qv,
        ;
        assert(align_up_page(end_vaddr, page_size) == end_vaddr);
        assert(vaddr + page_size <= end_vaddr);
    } else {
        assert(align_up_page(end_vaddr, page_size) == end_vaddr + (page_size - re));
        lemma_fundamental_div_mod(end_vaddr, page_size);
        assert(end_vaddr + (page_size - re) == page_size * (qe + 1)) by (nonlinear_arith)
            requires
                end_vaddr == page_size * qe + re,
        ;
        assert((end_vaddr / page_size) == qe);
        lemma_mul_is_commutative(end_vaddr / page_size, page_size);
        assert(vaddr <= page_size * qe);
        assert(page_size * qe + page_size == page_size * (qe + 1))
            by (nonlinear_arith);
        assert(vaddr + page_size <= page_size * (qe + 1));
        assert(vaddr + page_size <= align_up_page(end_vaddr, page_size));
    }
}

pub proof fn lemma_aligned_ceiling(
    last_start: int,
    end_vaddr: int,
    page_size: int,
)
    requires
        last_start >= 0,
        last_start < end_vaddr,
        end_vaddr <= last_start + page_size,
        page_size > 0,
        last_start % page_size == 0,
    ensures
        align_up_page(end_vaddr, page_size) == last_start + page_size,
{
    lemma_remainder_props(end_vaddr, page_size);
    let re = end_vaddr % page_size;
    lemma_fundamental_div_mod(last_start, page_size);
    lemma_fundamental_div_mod(end_vaddr, page_size);
    let qs = last_start / page_size;
    let qe = end_vaddr / page_size;
    assert(last_start == page_size * qs);
    assert(end_vaddr == page_size * qe + re);
    if re == 0 {
        assert(align_up_page(end_vaddr, page_size) == end_vaddr);
        assert(qs < qe) by (nonlinear_arith)
            requires
                last_start < end_vaddr,
                last_start == page_size * qs,
                end_vaddr == page_size * qe,
                page_size > 0,
        ;
        lemma_mul_inequality(qs + 1, qe, page_size);
        lemma_mul_is_commutative(qs + 1, page_size);
        lemma_mul_is_commutative(qe, page_size);
        assert(page_size * (qs + 1) <= page_size * qe);
        assert(page_size * (qs + 1) == page_size * qs + page_size)
            by (nonlinear_arith);
        assert(last_start + page_size == page_size * (qs + 1))
            by (nonlinear_arith)
            requires
                last_start == page_size * qs,
        ;
        assert(last_start + page_size <= end_vaddr);
        assert(qs + 1 == qe) by (nonlinear_arith)
            requires
                qs < qe,
                page_size * (qs + 1) <= page_size * qe,
                page_size * qe <= page_size * qs + page_size,
                page_size > 0,
        ;
        assert(last_start + page_size == end_vaddr);
    } else {
        assert(align_up_page(end_vaddr, page_size) == end_vaddr + (page_size - re));
        assert(last_start + page_size == page_size * (qs + 1))
            by (nonlinear_arith)
            requires
                last_start == page_size * qs,
        ;
        assert(end_vaddr <= last_start + page_size);
        assert(page_size * qe + re <= page_size * (qs + 1));
        assert(qe <= qs) by (nonlinear_arith)
            requires
                page_size * qe + re <= page_size * (qs + 1),
                re > 0,
                page_size > 0,
        ;
        assert(qs <= qe) by (nonlinear_arith)
            requires
                last_start < end_vaddr,
                last_start == page_size * qs,
                end_vaddr == page_size * qe + re,
                re < page_size,
                page_size > 0,
        ;
        assert(qs == qe);
        assert(align_up_page(end_vaddr, page_size) == page_size * (qs + 1)) by (nonlinear_arith)
            requires
                align_up_page(end_vaddr, page_size) == end_vaddr + (page_size - re),
                end_vaddr == page_size * qe + re,
                qe == qs,
        ;
        assert(last_start + page_size == page_size * (qs + 1)) by (nonlinear_arith)
            requires
                last_start == page_size * qs,
        ;
    }
}

pub proof fn lemma_approved_level_span(page_size: int, level_bits: Seq<usize>, level: int)
    requires
        approved_geometry(page_size, level_bits),
        1 <= level <= level_bits.len(),
    ensures
        level_span(page_size, level) > 0,
{
}

pub proof fn lemma_level_span_multiple(page_size: int, level_bits: Seq<usize>, level: int)
    requires
        approved_geometry(page_size, level_bits),
        1 <= level && level <= level_bits.len(),
    ensures
        level_span(page_size, level) > 0,
        level_span(page_size, level) % page_size == 0,
{
    if page_size == 4096 {
        assert(level_bits == seq![9usize, 9usize, 9usize]);
        assert(level == 1 || level == 2 || level == 3);
        if level == 1 {
            assert(level_span(page_size, level) == 4096);
        } else if level == 2 {
            assert(level_span(page_size, level) == 2097152);
        } else {
            assert(level_span(page_size, level) == 1073741824);
        }
    } else {
        assert(page_size == 16384);
        assert(level_bits == seq![11usize, 11usize, 11usize, 11usize]);
        assert(level == 1 || level == 2 || level == 3 || level == 4);
        if level == 1 {
            assert(level_span(page_size, level) == 16384);
        } else if level == 2 {
            assert(level_span(page_size, level) == 33554432);
        } else if level == 3 {
            assert(level_span(page_size, level) == 68719476736);
        } else {
            assert(level_span(page_size, level) == 140737488355328);
        }
    }
}

pub proof fn lemma_divisible_by_product(x: int, multiple: int, divisor: int)
    requires
        0 <= x,
        multiple > 0,
        divisor > 0,
        x % multiple == 0,
        multiple % divisor == 0,
    ensures
        x % divisor == 0,
{
    lemma_fundamental_div_mod(x, multiple);
    let q = x / multiple;
    assert(x == multiple * q);
    lemma_fundamental_div_mod(multiple, divisor);
    let k = multiple / divisor;
    assert(multiple == divisor * k);
    assert(x == divisor * (q * k)) by (nonlinear_arith)
        requires
            x == multiple * q,
            multiple == divisor * k,
    ;
    lemma_mod_multiples_basic(q * k, divisor);
    lemma_mul_is_commutative(q * k, divisor);
    assert(x % divisor == 0);
}

pub proof fn lemma_align_up_page_divisible(value: int, page_size: int)
    requires
        page_size > 0,
        value >= 0,
        value % page_size == 0,
    ensures
        align_up_page(value, page_size) == value,
{
    assert(align_up_page(value, page_size) == value);
}

pub proof fn lemma_traced_child_ranges_compose(
    page_size: int,
    level: int,
    level_size: int,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
    log: Seq<PlannedChunk>,
)
    requires
        page_size > 0,
        1 <= level,
        level_size > 0,
        level_size % page_size == 0,
        trace_ordered(
            page_size,
            level,
            level_size,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
            log,
        ),
        trace_end_vaddr(log, start_vaddr) == if level == 1 {
            align_up_page(end_vaddr, page_size)
        } else {
            end_vaddr
        },
        trace_end_paddr(log, start_paddr) - start_paddr
            == trace_end_vaddr(log, start_vaddr) - start_vaddr,
    ensures
        traced_child_ranges_compose(page_size, start_vaddr, start_paddr, end_vaddr, log),
{
    assert forall|i: int| 0 <= i && i < log.len() implies {
        let chunk = log[i];
        let rounded_end = chunk_rounded_vaddr_end(chunk, page_size);
        let rounded_paddr_end = chunk.start_paddr as int
            + (rounded_end - chunk.start_vaddr as int);
        &&& #[trigger] chunk_rounded_vaddr_end(log[i], page_size) == rounded_end
        &&& rounded_end == if i + 1 < log.len() {
            log[i + 1].start_vaddr as int
        } else {
            align_up_page(end_vaddr, page_size)
        }
        &&& rounded_paddr_end == if i + 1 < log.len() {
            log[i + 1].start_paddr as int
        } else {
            start_paddr + (align_up_page(end_vaddr, page_size) - start_vaddr)
        }
        &&& chunk.start_paddr as int - start_paddr
            == chunk.start_vaddr as int - start_vaddr
    } by {
        let chunk = log[i];
        assert(planned_chunk_valid(
            page_size,
            level,
            level_size,
            max_block_level,
            allow_huge,
            end_vaddr,
            chunk,
        ));
        if i == 0 {
            assert(chunk.start_vaddr as int == start_vaddr);
            assert(chunk.start_paddr as int == start_paddr);
        } else {
            assert(chunk.start_vaddr as int == chunk_next_vaddr(log[i - 1]));
            assert(chunk.start_paddr as int == chunk_next_paddr(log[i - 1]));
            assert(chunk_next_paddr(log[i - 1]) - start_paddr
                == chunk_next_vaddr(log[i - 1]) - start_vaddr);
        }
        let rounded_end = chunk_rounded_vaddr_end(chunk, page_size);
        let rounded_paddr_end = chunk.start_paddr as int
            + (rounded_end - chunk.start_vaddr as int);
        assert(rounded_paddr_end == start_paddr + (rounded_end - start_vaddr))
            by (nonlinear_arith)
            requires
                chunk.start_paddr as int - start_paddr
                    == chunk.start_vaddr as int - start_vaddr,
                rounded_paddr_end == chunk.start_paddr as int
                    + (rounded_end - chunk.start_vaddr as int),
        ;
        if i + 1 < log.len() {
            assert(chunk == log[i]);
            assert(chunk_next_vaddr(log[i]) < end_vaddr);
            assert(log[i + 1].start_vaddr as int == chunk_next_vaddr(log[i]));
            assert(log[i + 1].start_paddr as int == chunk_next_paddr(log[i]));
            assert(log[i + 1].start_vaddr as int == chunk_next_vaddr(chunk));
            assert(log[i + 1].start_paddr as int == chunk_next_paddr(chunk));
            if chunk.leaf {
                assert(chunk.covered as int == level_size);
                assert(chunk_advance(chunk) == level_size);
                assert(rounded_end == chunk_next_vaddr(chunk));
                assert(rounded_end == log[i + 1].start_vaddr as int);
                assert(rounded_paddr_end == chunk_next_paddr(chunk));
                assert(rounded_paddr_end == log[i + 1].start_paddr as int);
            } else {
                assert(chunk.table_end_vaddr as int % level_size == 0);
                lemma_divisible_by_product(
                    chunk.table_end_vaddr as int,
                    level_size,
                    page_size,
                );
                assert(chunk.table_end_vaddr as int % page_size == 0);
                assert(chunk_next_vaddr(chunk) == chunk.table_end_vaddr as int);
                lemma_align_up_page_divisible(chunk_next_vaddr(chunk), page_size);
                assert(rounded_end == chunk_next_vaddr(chunk));
                assert(rounded_end == log[i + 1].start_vaddr as int);
                assert(rounded_paddr_end == chunk_next_paddr(chunk));
                assert(rounded_paddr_end == log[i + 1].start_paddr as int);
            }
        } else {
            assert(i == log.len() - 1);
            assert(chunk_next_vaddr(chunk) == trace_end_vaddr(log, start_vaddr));
            assert(chunk_next_paddr(chunk) == trace_end_paddr(log, start_paddr));
            if chunk.leaf {
                assert(rounded_end == chunk_next_vaddr(chunk));
                if level == 1 {
                    assert(rounded_end == align_up_page(end_vaddr, page_size));
                } else {
                    assert(level != 1);
                    assert(chunk.leaf == (level == 1 || chunk.huge));
                    assert(chunk.huge);
                    assert(chunk.covered as int == level_size);
                    assert(chunk.start_vaddr as int % level_size == 0);
                    assert(chunk_next_vaddr(chunk) == end_vaddr);
                    lemma_divisible_by_product(
                        chunk.start_vaddr as int,
                        level_size,
                        page_size,
                    );
                    assert(chunk.start_vaddr as int % page_size == 0);
                    assert(end_vaddr == chunk.start_vaddr as int + level_size);
                    lemma_mod_adds(
                        chunk.start_vaddr as int,
                        level_size,
                        page_size,
                    );
                    assert(end_vaddr % page_size == 0);
                    lemma_align_up_page_divisible(end_vaddr, page_size);
                    assert(rounded_end == end_vaddr);
                    assert(rounded_end == align_up_page(end_vaddr, page_size));
                }
                assert(rounded_paddr_end
                    == start_paddr + (align_up_page(end_vaddr, page_size) - start_vaddr));
            } else {
                assert(level > 1);
                assert(trace_end_vaddr(log, start_vaddr) == end_vaddr);
                assert(chunk_next_vaddr(chunk) == end_vaddr);
                assert(rounded_end == align_up_page(end_vaddr, page_size));
                assert(rounded_paddr_end
                    == start_paddr + (align_up_page(end_vaddr, page_size) - start_vaddr));
            }
        }
    };
}

pub proof fn lemma_boundary_page_aligned(
    vaddr: int,
    level_size: int,
    page_size: int,
)
    requires
        vaddr >= 0,
        page_size > 0,
        level_size > 0,
        level_size % page_size == 0,
    ensures
        vaddr < entry_boundary(vaddr, level_size)
            && entry_boundary(vaddr, level_size) <= vaddr + level_size,
        entry_boundary(vaddr, level_size) % page_size == 0,
{
    lemma_entry_boundary(vaddr, level_size);
    let boundary = vaddr + (level_size - vaddr % level_size);
    let q = boundary / level_size;
    lemma_fundamental_div_mod(boundary, level_size);
    assert(boundary == level_size * q);
    let k = level_size / page_size;
    lemma_fundamental_div_mod(level_size, page_size);
    assert(level_size == page_size * k);
    assert(boundary == page_size * (k * q)) by (nonlinear_arith)
        requires
            boundary == level_size * q,
            level_size == page_size * k,
    ;
    lemma_mod_multiples_basic(k * q, page_size);
    lemma_mul_is_commutative(k * q, page_size);
    assert(boundary % page_size == 0);
}

pub proof fn lemma_approved_bit_bound(page_size: int, level_bits: Seq<usize>, index: int)
    requires
        approved_geometry(page_size, level_bits),
        0 <= index && index < level_bits.len(),
    ensures
        level_bits[index] as int <= if page_size == 4096 { 9int } else { 11int },
{
    if page_size == 4096 {
        assert(level_bits == seq![9usize, 9usize, 9usize]);
        if index == 0 {
            assert(level_bits[0] == 9usize);
        } else if index == 1 {
            assert(level_bits[1] == 9usize);
        } else {
            assert(index == 2);
            assert(level_bits[2] == 9usize);
        }
    } else {
        assert(page_size == 16384);
        assert(level_bits == seq![11usize, 11usize, 11usize, 11usize]);
        if index == 0 {
            assert(level_bits[0] == 11usize);
        } else if index == 1 {
            assert(level_bits[1] == 11usize);
        } else if index == 2 {
            assert(level_bits[2] == 11usize);
        } else {
            assert(index == 3);
            assert(level_bits[3] == 11usize);
        }
    }
}

pub proof fn lemma_bits_sum_snoc(level_bits: Seq<usize>, start: int, end: int)
    requires
        0 <= start && start <= end && end < level_bits.len(),
    ensures
        bits_sum(level_bits, start, end + 1)
            == bits_sum(level_bits, start, end) + level_bits[end] as int,
    decreases end - start,
{
    if start == end {
        assert(0 <= start && start < start + 1 && start + 1 <= level_bits.len());
        assert(bits_sum(level_bits, start + 1, start + 1) == 0);
        assert(bits_sum(level_bits, start, start + 1) == level_bits[start] as int);
    } else {
        assert(0 <= start && start < end && end <= level_bits.len());
        assert(bits_sum(level_bits, start, end)
            == level_bits[start] as int + bits_sum(level_bits, start + 1, end));
        lemma_bits_sum_snoc(level_bits, start + 1, end);
        assert(0 <= start && start < end + 1 && end + 1 <= level_bits.len());
        assert(bits_sum(level_bits, start, end + 1)
            == level_bits[start] as int + bits_sum(level_bits, start + 1, end + 1));
    }
}

pub proof fn lemma_bits_sum_le(
    level_bits: Seq<usize>,
    start: int,
    end: int,
    bit_max: int,
)
    requires
        0 <= start && start <= end && end <= level_bits.len(),
        bit_max >= 0,
        forall|i: int| 0 <= i && i < end ==> level_bits[i] as int <= bit_max,
    ensures
        bits_sum(level_bits, start, end) >= 0,
        bits_sum(level_bits, start, end) <= (end - start) * bit_max,
    decreases end - start,
{
    if start < end {
        assert(0 <= start && start < end && end <= level_bits.len());
        lemma_bits_sum_le(level_bits, start + 1, end, bit_max);
        assert(level_bits[start] as int <= bit_max);
        assert(level_bits[start] as int >= 0);
        assert(start + 1 <= end);
        assert(bits_sum(level_bits, start, end)
            == level_bits[start] as int + bits_sum(level_bits, start + 1, end));
        assert(bits_sum(level_bits, start + 1, end) >= 0);
        assert((end - start) * bit_max == bit_max + (end - (start + 1)) * bit_max)
            by (nonlinear_arith);
    } else {
        assert(start == end);
        assert(bits_sum(level_bits, start, end) == 0);
    }
}

pub proof fn lemma_bits_sum_suffix(
    page_size: int,
    level_bits: Seq<usize>,
    level: int,
)
    requires
        approved_geometry(page_size, level_bits),
        2 <= level && level <= level_bits.len(),
    ensures
        bits_sum(
            level_bits,
            level_bits.len() as int - level + 1,
            level_bits.len() as int,
        ) == if page_size == 4096 {
                if level == 2 { 9int } else { 18int }
            } else if level == 2 {
                11int
            } else if level == 3 {
                22int
            } else {
                33int
            },
{
    if page_size == 4096 {
        assert(level_bits == seq![9usize, 9usize, 9usize]);
        assert(level_bits.len() == 3);
        if level == 2 {
            assert(level_bits.len() - level + 1 == 2);
            assert(0 <= 2 && 2 < 3 && 3 <= level_bits.len());
            assert(bits_sum(level_bits, 3, 3) == 0);
            assert(bits_sum(level_bits, 2, 3) == level_bits[2] as int);
            assert(level_bits[2] == 9usize);
        } else {
            assert(level == 3);
            assert(level_bits.len() - level + 1 == 1);
            assert(0 <= 1 && 1 < 3 && 3 <= level_bits.len());
            assert(0 <= 2 && 2 < 3 && 3 <= level_bits.len());
            assert(bits_sum(level_bits, 3, 3) == 0);
            assert(bits_sum(level_bits, 2, 3) == level_bits[2] as int);
            assert(bits_sum(level_bits, 1, 3)
                == level_bits[1] as int + bits_sum(level_bits, 2, 3));
            assert(level_bits[1] == 9usize);
            assert(level_bits[2] == 9usize);
        }
    } else {
        assert(page_size == 16384);
        assert(level_bits == seq![11usize, 11usize, 11usize, 11usize]);
        assert(level_bits.len() == 4);
        if level == 2 {
            assert(level_bits.len() - level + 1 == 3);
            assert(0 <= 3 && 3 < 4 && 4 <= level_bits.len());
            assert(bits_sum(level_bits, 4, 4) == 0);
            assert(bits_sum(level_bits, 3, 4) == level_bits[3] as int);
            assert(level_bits[3] == 11usize);
        } else if level == 3 {
            assert(level_bits.len() - level + 1 == 2);
            assert(0 <= 2 && 2 < 4 && 4 <= level_bits.len());
            assert(0 <= 3 && 3 < 4 && 4 <= level_bits.len());
            assert(bits_sum(level_bits, 4, 4) == 0);
            assert(bits_sum(level_bits, 3, 4) == level_bits[3] as int);
            assert(bits_sum(level_bits, 2, 4)
                == level_bits[2] as int + bits_sum(level_bits, 3, 4));
            assert(level_bits[2] == 11usize);
            assert(level_bits[3] == 11usize);
        } else {
            assert(level == 4);
            assert(level_bits.len() - level + 1 == 1);
            assert(0 <= 1 && 1 < 4 && 4 <= level_bits.len());
            assert(0 <= 2 && 2 < 4 && 4 <= level_bits.len());
            assert(0 <= 3 && 3 < 4 && 4 <= level_bits.len());
            assert(bits_sum(level_bits, 4, 4) == 0);
            assert(bits_sum(level_bits, 3, 4) == level_bits[3] as int);
            assert(bits_sum(level_bits, 2, 4)
                == level_bits[2] as int + bits_sum(level_bits, 3, 4));
            assert(bits_sum(level_bits, 1, 4)
                == level_bits[1] as int + bits_sum(level_bits, 2, 4));
            assert(level_bits[1] == 11usize);
            assert(level_bits[2] == 11usize);
            assert(level_bits[3] == 11usize);
        }
    }
}

pub proof fn lemma_approved_shift_bounds(
    page_size: int,
    level_bits: Seq<usize>,
    level: int,
    shift: int,
)
    requires
        approved_geometry(page_size, level_bits),
        usize::BITS == 64,
        2 <= level && level <= level_bits.len(),
        shift == bits_sum(
            level_bits,
            level_bits.len() as int - level + 1,
            level_bits.len() as int,
        ),
    ensures
        0 <= shift && shift <= 33,
        shift < usize::BITS,
        page_size * pow2(shift as nat) == level_span(page_size, level),
        page_size * pow2(shift as nat) <= usize::MAX as int,
{
    reveal(pow);
    lemma_bits_sum_suffix(page_size, level_bits, level);
    unsigned_int_max_values();
    assert(usize::BITS == 64);
    assert(pow2(usize::BITS as nat) == pow2(64));
    assert(pow2(16) == 65536) by (compute_only);
    assert(pow2(8) == 256) by (compute_only);
    assert(pow2(7) == 128) by (compute_only);
    lemma_pow2_adds(16, 8);
    assert(pow2(24) == 16777216);
    lemma_pow2_adds(24, 8);
    assert(pow2(32) == 4294967296);
    lemma_pow2_adds(32, 8);
    assert(pow2(40) == 1099511627776);
    lemma_pow2_adds(40, 7);
    assert(pow2(47) == 140737488355328);
    lemma_pow2_strictly_increases(47, 64);
    assert(pow2(47) < pow2(64));
    assert(usize::MAX as int >= 140737488355328);
    if page_size == 4096 {
        assert(level_bits == seq![9usize, 9usize, 9usize]);
        if level == 2 {
            assert(shift == 9);
            assert(pow2(9) == 512) by (compute_only);
            assert(pow2(shift as nat) == 512);
            assert(level_span(page_size, level) == 2097152);
            assert(page_size * pow2(shift as nat) == 2097152);
            assert(2097152 <= usize::MAX as int);
        } else {
            assert(level == 3);
            assert(shift == 18);
            assert(pow2(18) == 262144) by (compute_only);
            assert(pow2(shift as nat) == 262144);
            assert(level_span(page_size, level) == 1073741824);
            assert(page_size * pow2(shift as nat) == 1073741824);
            assert(1073741824 <= usize::MAX as int);
        }
    } else {
        assert(page_size == 16384);
        assert(level_bits == seq![11usize, 11usize, 11usize, 11usize]);
        if level == 2 {
            assert(shift == 11);
            assert(pow2(11) == 2048) by (compute_only);
            assert(pow2(shift as nat) == 2048);
            assert(level_span(page_size, level) == 33554432);
            assert(page_size * pow2(shift as nat) == 33554432);
            assert(33554432 <= usize::MAX as int);
        } else if level == 3 {
            assert(shift == 22);
            assert(pow2(22) == 4194304) by (compute_only);
            assert(pow2(shift as nat) == 4194304);
            assert(level_span(page_size, level) == 68719476736);
            assert(page_size * pow2(shift as nat) == 68719476736);
            assert(68719476736 <= usize::MAX as int);
        } else {
            assert(level == 4);
            assert(shift == 33);
            assert(pow2(16) == 65536) by (compute_only);
            assert(pow2(17) == 131072) by (compute_only);
            lemma_pow2_adds(16, 17);
            assert(pow2(33) == 8589934592) by (nonlinear_arith)
                requires
                    pow2(33) == pow2(16) * pow2(17),
                    pow2(16) == 65536,
                    pow2(17) == 131072,
            ;
            assert(pow2(shift as nat) == 8589934592);
            assert(level_span(page_size, level) == 140737488355328);
            assert(page_size * pow2(shift as nat) == 140737488355328);
            assert(140737488355328 <= usize::MAX as int);
        }
    }
    assert(shift < usize::BITS);
}

pub proof fn lemma_approved_bits_sum_bound(
    page_size: int,
    level_bits: Seq<usize>,
    start: int,
    end: int,
)
    requires
        approved_geometry(page_size, level_bits),
        1 <= start && start <= end && end <= level_bits.len(),
    ensures
        bits_sum(level_bits, start, end) >= 0,
        bits_sum(level_bits, start, end)
            <= if page_size == 4096 { 18int } else { 33int },
{
    let bit_max = if page_size == 4096 { 9int } else { 11int };
    assert forall|i: int| 0 <= i && i < end implies level_bits[i] as int <= bit_max by {
        lemma_approved_bit_bound(page_size, level_bits, i);
    }
    lemma_bits_sum_le(level_bits, start, end, bit_max);
    if page_size == 4096 {
        assert(level_bits == seq![9usize, 9usize, 9usize]);
        assert(start <= end && end <= 3);
        assert(start >= 1);
        assert(end - start <= 2);
        assert((end - start) * bit_max <= 18) by (nonlinear_arith)
            requires
                0 <= end - start && end - start <= 2,
                bit_max == 9,
        ;
    } else {
        assert(page_size == 16384);
        assert(level_bits == seq![11usize, 11usize, 11usize, 11usize]);
        assert(start <= end && end <= 4);
        assert(start >= 1);
        assert(end - start <= 3);
        assert((end - start) * bit_max <= 33) by (nonlinear_arith)
            requires
                0 <= end - start && end - start <= 3,
                bit_max == 11,
        ;
    }
}

pub proof fn lemma_level_span_levels(page_size: int, level_bits: Seq<usize>, level: int)
    requires
        approved_geometry(page_size, level_bits),
        1 <= level && level <= level_bits.len(),
    ensures
        level == 1 ==> level_span(page_size, level) == page_size,
{
    if page_size == 4096 {
        assert(level_bits == seq![9usize, 9usize, 9usize]);
        assert(level == 1 || level == 2 || level == 3);
    } else {
        assert(page_size == 16384);
        assert(level_bits == seq![11usize, 11usize, 11usize, 11usize]);
        assert(level == 1 || level == 2 || level == 3 || level == 4);
    }
}

pub proof fn witness_mapping_accepts_partial_page() {
    assert(mapping_request_valid(4096, 0, 0, 4097));
    assert(rounded_page_size(4097, 4096) == 8192);
    assert(mapping_request_valid(4096, 4096, 8192, 4097));
    assert(mapping_request_valid(16384, 0, 0, 16385));
    assert(rounded_page_size(16385, 16384) == 32768);
}

pub proof fn witness_mapping_rounded_size_overflow() {
    let size = usize::MAX as int;
    assert(rounded_page_size(size, 4096) > usize::MAX as int);
    assert(!mapping_request_valid(4096, 0, 0, size));
    assert(rounded_page_size(size, 16384) > usize::MAX as int);
    assert(!mapping_request_valid(16384, 0, 0, size));
}

pub proof fn witness_mapping_rounded_end_overflow() {
    let high4k = usize::MAX as int - 4095;
    assert(high4k % 4096 == 0);
    assert(high4k + 1 <= usize::MAX as int);
    assert(rounded_page_size(1, 4096) == 4096);
    assert(!mapping_request_valid(4096, high4k, 0, 1));
    assert(!mapping_request_valid(4096, 0, high4k, 1));
    let high16k = usize::MAX as int - 16383;
    assert(high16k % 16384 == 0);
    assert(high16k + 1 <= usize::MAX as int);
    assert(!mapping_request_valid(16384, high16k, 0, 1));
    assert(!mapping_request_valid(16384, 0, high16k, 1));
}

pub proof fn witness_chunk_selection_huge_when_exact_and_aligned() {
    assert(approved_geometry(4096, seq![9usize, 9usize, 9usize]));
    assert(level_span(4096, 2) == 2097152);
    assert(chunk_covered(2097152, 2097152, 4194304) == 2097152);
    assert(chunk_huge(2, 2097152, 2, true, 2097152, 2097152, 4194304));
    assert(approved_geometry(
        16384,
        seq![11usize, 11usize, 11usize, 11usize],
    ));
    assert(level_span(16384, 2) == 33554432);
    assert(chunk_covered(33554432, 33554432, 67108864) == 33554432);
    assert(chunk_huge(2, 33554432, 3, true, 33554432, 33554432, 67108864));
}

pub proof fn witness_chunk_selection_short_request_not_huge() {
    assert(level_span(4096, 2) == 2097152);
    assert(chunk_covered(2097152, 0, 2097151) == 2097151);
    assert(!chunk_huge(2, 2097152, 2, true, 0, 0, 2097151));
    assert(level_span(16384, 2) == 33554432);
    assert(chunk_covered(33554432, 0, 33554431) == 33554431);
    assert(!chunk_huge(2, 33554432, 3, true, 0, 0, 33554431));
}

pub proof fn witness_chunk_selection_physical_misaligned_not_promoted() {
    assert(level_span(4096, 2) == 2097152);
    assert(chunk_covered(2097152, 0, 2097152) == 2097152);
    assert(!chunk_huge(2, 2097152, 2, true, 0, 4096, 2097152));
    assert(level_span(16384, 2) == 33554432);
    assert(chunk_covered(33554432, 0, 33554432) == 33554432);
    assert(!chunk_huge(2, 33554432, 3, true, 0, 16384, 33554432));
}

pub proof fn witness_chunk_selection_huge_disabled_not_promoted() {
    assert(!chunk_huge(2, 2097152, 2, false, 0, 0, 2097152));
    assert(!chunk_huge(2, 33554432, 3, false, 0, 0, 33554432));
}

pub proof fn witness_chunk_walk_crosses_entry() {
    let first = PlannedChunk {
        start_vaddr: 2093056usize,
        start_paddr: 2093056usize,
        level_size: 2097152usize,
        covered: 4096usize,
        huge: false,
        leaf: false,
        table_end_vaddr: 2097152usize,
    };
    let second = PlannedChunk {
        start_vaddr: 2097152usize,
        start_paddr: 2097152usize,
        level_size: 2097152usize,
        covered: 4096usize,
        huge: false,
        leaf: false,
        table_end_vaddr: 2101248usize,
    };
    let log: Seq<PlannedChunk> = seq![first, second];
    assert(trace_ordered(
        4096,
        2,
        2097152,
        2,
        true,
        2093056,
        2093056,
        2101248,
        log,
    ));
    assert(trace_end_vaddr(log, 2093056) == 2101248);
    assert(trace_end_paddr(log, 2093056) - 2093056 == 8192);
    assert(traced_child_ranges_compose(4096, 2093056, 2093056, 2101248, log));
}

pub proof fn witness_chunk_walk_covers_partial_tail() {
    let first = PlannedChunk {
        start_vaddr: 0usize,
        start_paddr: 0usize,
        level_size: 4096usize,
        covered: 4096usize,
        huge: false,
        leaf: true,
        table_end_vaddr: 0usize,
    };
    let second = PlannedChunk {
        start_vaddr: 4096usize,
        start_paddr: 4096usize,
        level_size: 4096usize,
        covered: 1usize,
        huge: false,
        leaf: true,
        table_end_vaddr: 4096usize,
    };
    let log: Seq<PlannedChunk> = seq![first, second];
    assert(trace_ordered(4096, 1, 4096, 2, false, 0, 0, 4097, log));
    assert(trace_end_vaddr(log, 0) == 8192);
    assert(align_up_page(4097, 4096) == 8192);
    assert(trace_end_paddr(log, 0) == 8192);
    assert(traced_child_ranges_compose(4096, 0, 0, 4097, log));
}

pub proof fn witness_chunk_walk_callback_failure_stops() {
    let first = PlannedChunk {
        start_vaddr: 2093056usize,
        start_paddr: 2093056usize,
        level_size: 2097152usize,
        covered: 4096usize,
        huge: false,
        leaf: false,
        table_end_vaddr: 2097152usize,
    };
    let attempted = PlannedChunk {
        start_vaddr: 2097152usize,
        start_paddr: 2097152usize,
        level_size: 2097152usize,
        covered: 4096usize,
        huge: false,
        leaf: false,
        table_end_vaddr: 2101248usize,
    };
    let log: Seq<PlannedChunk> = seq![first];
    let outcome = WalkOutcome::Callback {
        completed: 1,
        attempted,
    };
    assert(trace_ordered(
        4096,
        2,
        2097152,
        2,
        true,
        2093056,
        2093056,
        2101248,
        log,
    ));
    assert(planned_chunk_valid(
        4096,
        2,
        2097152,
        2,
        true,
        2101248,
        attempted,
    ));
    assert(walk_error_trace_contract(
        4096,
        2,
        2097152,
        2,
        true,
        2093056,
        2093056,
        2101248,
        log,
        outcome,
    ));
    let visit_results: Seq<bool> = seq![true, false];
    assert(callback_results_ends_with_failure(visit_results));
    assert(walk_visit_results_contract(log.len() as int, visit_results, outcome));
    assert(walk_outcome_is_callback(outcome));
}

pub proof fn witness_recursive_leaf_plan_splits_edges() {
    let bits = seq![9usize, 9usize, 9usize];
    assert(approved_geometry(4096, bits));
    assert(bits.len() == 3);
    assert(level_span(4096, 1) == 4096);
    assert(level_span(4096, 2) == 2097152);
    assert(chunk_covered(2097152, 2093056, 4194305) == 4096);
    assert(chunk_covered(2097152, 2097152, 4194305) == 2097152);
    assert(chunk_covered(4096, 2093056, 2097152) == 4096);
    assert(chunk_covered(4096, 4194304, 4194305) == 1);
    assert(!chunk_huge(2, 2097152, 2, true, 2093056, 2093056, 4194305));
    assert(chunk_huge(2, 2097152, 2, true, 2097152, 2097152, 4194305));
    assert(!chunk_huge(1, 4096, 2, true, 4194304, 4194304, 4194305));

    assert(recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        2097152,
    ) == seq![(1, 2093056, 2093056, 4096, 4096, false)].add(
        recursive_leaf_plan(
            1,
            4096,
            bits,
            2,
            true,
            2097152,
            2097152,
            2097152,
        ),
    ));
    assert(recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        2097152,
        2097152,
        2097152,
    ) == Seq::empty());
    assert(recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        2097152,
    ) == seq![(1, 2093056, 2093056, 4096, 4096, false)]);

    assert(recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
    ) == recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        2097152,
    ).add(recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        2097152,
        2097152,
        4194305,
    )));

    assert(recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        2097152,
        2097152,
        4194305,
    ) == seq![(2, 2097152, 2097152, 2097152, 2097152, true)].add(
        recursive_leaf_plan(
            2,
            4096,
            bits,
            2,
            true,
            4194304,
            4194304,
            4194305,
        ),
    ));

    assert(recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        4194304,
        4194304,
        4194305,
    ) == seq![(1, 4194304, 4194304, 4096, 1, false)].add(
        recursive_leaf_plan(
            1,
            4096,
            bits,
            2,
            true,
            4198400,
            4198400,
            4194305,
        ),
    ));
    assert(recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        4198400,
        4198400,
        4194305,
    ) == Seq::empty());
    assert(recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        4194304,
        4194304,
        4194305,
    ) == seq![(1, 4194304, 4194304, 4096, 1, false)]);

    assert(recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        4194304,
        4194304,
        4194305,
    ) == recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        4194304,
        4194304,
        4194305,
    ).add(recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        4194305,
        4194305,
        4194305,
    )));
    assert(recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        4194305,
        4194305,
        4194305,
    ) == Seq::empty());
    assert(recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        4194304,
        4194304,
        4194305,
    ) == seq![(1, 4194304, 4194304, 4096, 1, false)]);

    assert(recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        2097152,
        2097152,
        4194305,
    ) == seq![
        (2, 2097152, 2097152, 2097152, 2097152, true),
        (1, 4194304, 4194304, 4096, 1, false),
    ]);

    assert(recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
    ) == seq![
        (1, 2093056, 2093056, 4096, 4096, false),
        (2, 2097152, 2097152, 2097152, 2097152, true),
        (1, 4194304, 4194304, 4096, 1, false),
    ]);
}

pub proof fn witness_recursive_leaf_callback_failure_stops() {
    let bits = seq![9usize, 9usize, 9usize];
    let first = (1int, 2093056int, 2093056int, 4096int, 4096int, false);
    assert(approved_geometry(4096, bits));
    assert(bits.len() == 3);
    assert(level_span(4096, 1) == 4096);
    assert(level_span(4096, 2) == 2097152);
    assert(chunk_covered(2097152, 2093056, 4194305) == 4096);
    assert(!chunk_huge(2, 2097152, 2, true, 2093056, 2093056, 4194305));
    assert(chunk_covered(4096, 2093056, 2097152) == 4096);
    assert(recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        2097152,
        2097152,
        2097152,
    ) == Seq::empty());
    assert(recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        2097152,
    ) == seq![first].add(recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        2097152,
        2097152,
        2097152,
    )));
    assert(recursive_leaf_plan(
        1,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        2097152,
    ) == seq![first]);
    let rest_plan = recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        2097152,
        2097152,
        4194305,
    );
    assert(recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
    ) == seq![first].add(rest_plan));
    let prefix: Seq<(int, int, int, int, int, bool)> = seq![first];
    lemma_leaf_plan_prefix_from_append(prefix, rest_plan);
    assert(is_leaf_plan_prefix(prefix, recursive_leaf_plan(
        2,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
    )));
    let attempted = PlannedChunk {
        start_vaddr: 2097152usize,
        start_paddr: 2097152usize,
        level_size: 2097152usize,
        covered: 2097152usize,
        huge: true,
        leaf: true,
        table_end_vaddr: 2097152usize,
    };
    assert(chunk_covered(2097152, 2097152, 4194305) == 2097152);
    assert(chunk_huge(2, 2097152, 2, true, 2097152, 2097152, 4194305));
    assert(planned_chunk_valid(
        4096,
        2,
        2097152,
        2,
        true,
        4194305,
        attempted,
    ));
    let table_chunk = PlannedChunk {
        start_vaddr: 2093056usize,
        start_paddr: 2093056usize,
        level_size: 2097152usize,
        covered: 4096usize,
        huge: false,
        leaf: false,
        table_end_vaddr: 2097152usize,
    };
    let leaf_chunk = PlannedChunk {
        start_vaddr: 2093056usize,
        start_paddr: 2093056usize,
        level_size: 4096usize,
        covered: 4096usize,
        huge: false,
        leaf: true,
        table_end_vaddr: 2093056usize,
    };
    assert(callback_event(2, table_chunk, 4194305)
        == (2int, 2093056int, 2093056int, 2097152int, 4096int, false, false, 2097152int, 4194305int));
    assert(callback_event(1, leaf_chunk, 2097152)
        == (1int, 2093056int, 2093056int, 4096int, 4096int, false, true, 2093056int, 2097152int));
    let table_event = callback_event(2, table_chunk, 4194305);
    let child_event = callback_event(1, leaf_chunk, 2097152);
    let huge_event = callback_event(2, attempted, 4194305);
    let events: Seq<(int, int, int, int, int, bool, bool, int, int)> =
        seq![table_event].add(seq![child_event]).add(seq![huge_event]);
    let tail = recursive_callback_plan(
        2,
        4096,
        bits,
        2,
        true,
        4194304,
        4194304,
        4194305,
    );
    let child_callback_plan = recursive_callback_plan(
        1,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        2097152,
    );
    assert(level_span(4096, 1) == 4096);
    assert(chunk_covered(4096, 2093056, 2097152) == 4096);
    assert(!chunk_huge(1, 4096, 2, true, 2093056, 2093056, 2097152));
    assert(recursive_callback_plan(
        1,
        4096,
        bits,
        2,
        true,
        2097152,
        2097152,
        2097152,
    ) == Seq::empty());
    assert(child_callback_plan == seq![(
        1int,
        2093056int,
        2093056int,
        4096int,
        4096int,
        false,
        true,
        2093056int,
        2097152int,
    )]);
    assert(child_callback_plan == seq![child_event]);
    let rest_callback_plan = recursive_callback_plan(
        2,
        4096,
        bits,
        2,
        true,
        2097152,
        2097152,
        4194305,
    );
    assert(rest_callback_plan == seq![huge_event].add(tail));
    assert(recursive_callback_plan(
        2,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
    ) == (seq![table_event].add(child_callback_plan)).add(rest_callback_plan));
    vstd::seq_lib::lemma_concat_associative(
        seq![table_event],
        child_callback_plan,
        rest_callback_plan,
    );
    assert(recursive_callback_plan(
        2,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
    ) == seq![table_event].add(seq![child_event].add(seq![huge_event].add(tail))));
    lemma_seq_concat4(
        seq![table_event],
        seq![child_event],
        seq![huge_event],
        tail,
    );
    assert(events == (seq![table_event].add(seq![child_event])).add(seq![huge_event]));
    assert(recursive_callback_plan(
        2,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
    ) == events.add(tail));
    assert(is_callback_plan_prefix(events, recursive_callback_plan(
        2,
        4096,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
    )));
    let visit_results: Seq<bool> =
        seq![true].add(seq![true]).add(seq![false]);
    assert(callback_results_ends_with_failure(visit_results));
    assert(events.len() == visit_results.len());
    assert(leaf_view(1, leaf_chunk) == first);
    lemma_callback_events_leaves_singleton(table_event, true);
    assert(!table_event.6);
    assert(callback_events_leaves(seq![table_event], seq![true])
        == Seq::empty());
    lemma_callback_events_leaves_singleton(child_event, true);
    assert(child_event.6);
    assert(callback_events_leaves(seq![child_event], seq![true])
        == seq![first]);
    lemma_callback_events_leaves_singleton(huge_event, false);
    assert(callback_events_leaves(seq![huge_event], seq![false])
        == Seq::empty());
    vstd::seq_lib::lemma_concat_associative(
        seq![table_event],
        seq![child_event],
        seq![huge_event],
    );
    vstd::seq_lib::lemma_concat_associative(
        seq![true],
        seq![true],
        seq![false],
    );
    lemma_callback_events_leaves_append(
        seq![table_event],
        seq![true],
        seq![child_event].add(seq![huge_event]),
        seq![true].add(seq![false]),
    );
    lemma_callback_events_leaves_append(
        seq![child_event],
        seq![true],
        seq![huge_event],
        seq![false],
    );
    assert(events == seq![table_event].add(
        seq![child_event].add(seq![huge_event]),
    ));
    assert(visit_results == seq![true].add(
        seq![true].add(seq![false]),
    ));
    assert(callback_events_leaves(
        seq![child_event].add(seq![huge_event]),
        seq![true].add(seq![false]),
    ) == prefix);
    assert(callback_events_leaves(events, visit_results) == prefix);
    assert(next_leaf_vaddr_after(prefix, 2093056) == 2097152);
    assert(2093056 <= 2097152);
    assert(callback_event(2, attempted, 4194305) == events[events.len() - 1]);
    let attempted_callback = Some((2int, attempted, 4194305int));
    assert(recursive_leaf_trace_contract(
        4096,
        2,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
        LeafWalkOutcome::Callback,
        true,
        prefix,
        events,
        visit_results,
        attempted_callback,
    ));
    let wrong_slice = PlannedChunk {
        start_vaddr: 4194304usize,
        start_paddr: 4194304usize,
        level_size: 2097152usize,
        covered: 1usize,
        huge: false,
        leaf: false,
        table_end_vaddr: 4194305usize,
    };
    assert(!recursive_leaf_trace_contract(
        4096,
        2,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
        LeafWalkOutcome::Callback,
        true,
        prefix,
        events,
        visit_results,
        Some((2int, wrong_slice, 4194305int)),
    ));
    assert(!recursive_leaf_trace_contract(
        4096,
        2,
        bits,
        2,
        true,
        2093056,
        2093056,
        4194305,
        LeafWalkOutcome::Callback,
        true,
        prefix,
        events,
        visit_results,
        Some((2int, attempted, 4194304int)),
    ));
}

pub proof fn witness_table_frames_budget_depends_on_huge() {
    let bits = seq![9usize, 9usize, 9usize];
    reveal(table_count);
    assert(level_span(4096, 2) == 2097152);
    assert(level_span(4096, 3) == 1073741824);
    assert(chunk_covered(1073741824, 0, 2097152) == 2097152);
    assert(!chunk_huge(3, 1073741824, 2, true, 0, 0, 2097152));
    lemma_table_count_step(
        3,
        4096,
        bits,
        2,
        true,
        0,
        0,
        2097152,
        false,
        2097152,
    );
    lemma_table_count_zero(3, 4096, bits, 2, true, 2097152, 2097152, 2097152);
    assert(chunk_covered(2097152, 0, 2097152) == 2097152);
    assert(chunk_huge(2, 2097152, 2, true, 0, 0, 2097152));
    lemma_table_count_step(
        2,
        4096,
        bits,
        2,
        true,
        0,
        0,
        2097152,
        true,
        2097152,
    );
    lemma_table_count_zero(2, 4096, bits, 2, true, 2097152, 2097152, 2097152);
    assert(table_count(3, 4096, bits, 2, true, 0, 0, 2097152) == 1);

    assert(!chunk_huge(3, 1073741824, 2, false, 0, 0, 2097152));
    lemma_table_count_step(
        3,
        4096,
        bits,
        2,
        false,
        0,
        0,
        2097152,
        false,
        2097152,
    );
    lemma_table_count_zero(3, 4096, bits, 2, false, 2097152, 2097152, 2097152);
    assert(!chunk_huge(2, 2097152, 2, false, 0, 0, 2097152));
    lemma_table_count_step(
        2,
        4096,
        bits,
        2,
        false,
        0,
        0,
        2097152,
        false,
        2097152,
    );
    lemma_table_count_zero(1, 4096, bits, 2, false, 0, 0, 2097152);
    lemma_table_count_zero(2, 4096, bits, 2, false, 2097152, 2097152, 2097152);
    assert(table_count(3, 4096, bits, 2, false, 0, 0, 2097152) == 2);
}

} // verus!
