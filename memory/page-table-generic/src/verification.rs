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
use crate::plan::{FrameCountError, PlannedChunk, WalkOutcome};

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
    level_bits: Seq<usize>,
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
        ) && leaf_plan_covers(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ),
        _ => true,
    }
}

pub open spec fn walk_outcome_is_callback(result: WalkOutcome) -> bool {
    match result {
        WalkOutcome::Callback { .. } => true,
        _ => false,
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
    result: WalkOutcome,
) -> bool {
    match result {
        WalkOutcome::Complete => true,
        WalkOutcome::Callback { completed, attempted } => {
            exists|log: Seq<PlannedChunk>| (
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
            )
        }
        WalkOutcome::VirtualAddressOverflow { completed, base, advance } => {
            exists|log: Seq<PlannedChunk>| (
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
            )
            && base as int + advance as int > usize::MAX as int
        }
        WalkOutcome::PhysicalAddressOverflow { completed, base, advance } => {
            exists|log: Seq<PlannedChunk>| (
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
            )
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

/// Proof view of the leaf sequence produced by recursively planning one level.
///
/// A leaf chunk advances by its full level span; a non-leaf chunk first
/// descends one level over its entry-bounded child range and then continues at
/// the same level. The recursion strictly shrinks either the level or the
/// remaining byte range.
pub open spec fn leaf_plan_covers(
    level: int,
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
) -> bool
    decreases
        level,
        if start_vaddr < end_vaddr { end_vaddr - start_vaddr } else { 0 },
{
    if !approved_geometry(page_size, level_bits)
        || level < 1
        || level > level_bits.len()
        || start_vaddr < 0
    {
        false
    } else if start_vaddr >= end_vaddr {
        true
    } else if start_vaddr % page_size != 0 {
        false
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
            false
        } else if level == 1 || huge {
            leaf_plan_covers(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr + level_size,
                start_paddr + level_size,
                end_vaddr,
            )
        } else if covered <= end_vaddr - start_vaddr {
            leaf_plan_covers(
                level - 1,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                start_vaddr + covered,
            ) && leaf_plan_covers(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr + covered,
                start_paddr + covered,
                end_vaddr,
            )
        } else {
            false
        }
    }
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
    &&& (forall|i: int|
        0 < i && i < log.len() ==> log[i].start_vaddr as int == #[trigger] chunk_next_vaddr(
            log[i - 1],
        ) && log[i].start_paddr as int == chunk_next_paddr(log[i - 1]))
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

pub proof fn lemma_leaf_plan_covers(
    level: int,
    page_size: int,
    level_bits: Seq<usize>,
    max_block_level: int,
    allow_huge: bool,
    start_vaddr: int,
    start_paddr: int,
    end_vaddr: int,
)
    requires
        approved_geometry(page_size, level_bits),
        1 <= level && level <= level_bits.len(),
        start_vaddr >= 0,
        start_vaddr % page_size == 0,
    ensures
        leaf_plan_covers(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ),
    decreases
        level,
        if start_vaddr < end_vaddr { end_vaddr - start_vaddr } else { 0 },
{
    if start_vaddr >= end_vaddr {
        assert(leaf_plan_covers(
            level,
            page_size,
            level_bits,
            max_block_level,
            allow_huge,
            start_vaddr,
            start_paddr,
            end_vaddr,
        ));
    } else {
        let level_size = level_span(page_size, level);
        lemma_approved_level_span(page_size, level_bits, level);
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
        if level == 1 || huge {
            let next_vaddr = start_vaddr + level_size;
            let next_paddr = start_paddr + level_size;
            if next_vaddr < end_vaddr {
                lemma_level_span_multiple(page_size, level_bits, level);
                lemma_mod_adds(start_vaddr, level_size, page_size);
                assert(next_vaddr % page_size == 0);
                lemma_leaf_plan_covers(
                    level,
                    page_size,
                    level_bits,
                    max_block_level,
                    allow_huge,
                    next_vaddr,
                    next_paddr,
                    end_vaddr,
                );
            } else {
                assert(leaf_plan_covers(
                    level,
                    page_size,
                    level_bits,
                    max_block_level,
                    allow_huge,
                    next_vaddr,
                    next_paddr,
                    end_vaddr,
                ));
            }
            assert(leaf_plan_covers(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                end_vaddr,
            ));
        } else {
            assert(level > 1);
            let child_end = start_vaddr + covered;
            assert(covered > 0);
            assert(covered <= end_vaddr - start_vaddr);
            lemma_leaf_plan_covers(
                level - 1,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                child_end,
            );
            if child_end < end_vaddr {
                assert(covered < end_vaddr - start_vaddr);
                assert(covered == level_size - start_vaddr % level_size);
                assert(child_end == entry_boundary(start_vaddr, level_size));
                lemma_level_span_multiple(page_size, level_bits, level);
                lemma_boundary_page_aligned(start_vaddr, level_size, page_size);
                assert(child_end % page_size == 0);
                lemma_leaf_plan_covers(
                    level,
                    page_size,
                    level_bits,
                    max_block_level,
                    allow_huge,
                    child_end,
                    start_paddr + covered,
                    end_vaddr,
                );
            } else {
                assert(leaf_plan_covers(
                    level,
                    page_size,
                    level_bits,
                    max_block_level,
                    allow_huge,
                    child_end,
                    start_paddr + covered,
                    end_vaddr,
                ));
            }
            assert(leaf_plan_covers(
                level,
                page_size,
                level_bits,
                max_block_level,
                allow_huge,
                start_vaddr,
                start_paddr,
                end_vaddr,
            ));
        }
    }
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

} // verus!
