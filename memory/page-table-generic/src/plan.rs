//! Pure numeric mapping-planning helpers shared by the live page-table walkers.
//!
//! Keeping the arithmetic independent of address newtypes, table metadata, and
//! allocation lets the same production steps be verified with Verus proofs
//! without introducing a second traversal.

#[cfg(feature = "verus")]
use vstd::prelude::*;
#[cfg(verus_only)]
use vstd::{
    arithmetic::{div_mod::lemma_mod_adds, power2::pow2},
    bits::lemma_usize_shl_is_mul,
};

#[cfg(verus_only)]
use crate::verification::{
    align_up_page, approved_geometry, bits_sum, callback_event, callback_event_leaf_view,
    callback_events_leaves, callback_events_of_log, callback_results_all_ok,
    callback_results_ends_with_failure, chunk_advance, chunk_covered, chunk_decision_contract,
    chunk_huge, chunk_next_paddr, chunk_next_vaddr, entry_boundary, geometry_level_span_contract,
    is_callback_plan_prefix, is_leaf_plan_prefix, leaf_view, leaf_views,
    lemma_align_up_page_at_least, lemma_align_up_page_divisible,
    lemma_callback_events_leaves_append, lemma_callback_events_leaves_singleton,
    lemma_callback_events_of_log_leaves, lemma_callback_events_of_log_len,
    lemma_callback_plan_prefix_from_append, lemma_callback_results_all_ok_append,
    lemma_callback_results_ends_with_failure_append, lemma_leaf_plan_prefix_from_append,
    lemma_leaf_views_len, lemma_level1_callback_events_prefix_after_trace,
    lemma_level1_leaf_plan_prefix_after_trace, lemma_level1_leaf_views_next_vaddr,
    lemma_level1_trace_log_all_leaf, lemma_next_leaf_vaddr_after_append,
    lemma_next_leaf_vaddr_after_nonempty_ignores_start, lemma_recursive_leaf_plan_next_aligned,
    lemma_recursive_leaf_plan_nonempty, lemma_seq_concat4, lemma_trace_end_paddr_offset,
    lemma_trace_end_vaddr_ge_start, level_span, mapping_request_acceptance_contract,
    mapping_request_valid, next_leaf_vaddr_after, planned_chunk_valid, recursive_callback_plan,
    recursive_leaf_coverage_contract, recursive_leaf_plan, recursive_leaf_trace_contract,
    rounded_page_size, table_count, table_frames_counts_contract, table_frames_error_contract,
    trace_end_paddr, trace_end_vaddr, trace_ordered, traced_child_ranges_compose,
    walk_complete_log_contract, walk_error_trace_contract, walk_ordered_coverage_contract,
    walk_outcome_is_callback, walk_visit_results_contract,
};
#[cfg(verus_only)]
use crate::verification::{
    lemma_aligned_ceiling, lemma_approved_bit_bound, lemma_approved_bits_sum_bound,
    lemma_approved_level_span, lemma_approved_shift_bounds, lemma_bits_sum_snoc,
    lemma_boundary_page_aligned, lemma_chunk_covered_props, lemma_entry_boundary,
    lemma_level_span_levels, lemma_level_span_multiple, lemma_level1_leaf_plan_matches_log,
    lemma_page_step_within_rounded_end, lemma_table_count_step, lemma_table_count_zero,
};

#[cfg(not(feature = "verus"))]
macro_rules! proof_with {
    ($($tt:tt)*) => {};
}

/// Error returned while validating a mapping request before any chunk is visited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub enum MappingRequestError {
    ZeroSize,
    VirtualStartUnaligned,
    PhysicalStartUnaligned,
    AddressOverflow,
}

/// Validated mapping bounds for a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct ValidatedMapping {
    pub mapped_size: usize,
    pub end_vaddr: usize,
}

/// One current-level chunk decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct ChunkDecision {
    pub covered: usize,
    pub huge: bool,
    pub leaf: bool,
}

/// One planned callback chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct PlannedChunk {
    pub start_vaddr: usize,
    pub start_paddr: usize,
    pub level_size: usize,
    pub covered: usize,
    pub huge: bool,
    pub leaf: bool,
    /// Exclusive child-range end for table chunks; equal to `start_vaddr` for
    /// leaf chunks.
    pub table_end_vaddr: usize,
}

/// Address range and preserved offset for one planning walk.
#[derive(Clone, Copy)]
#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) struct WalkRange {
    pub start_vaddr: usize,
    pub start_paddr: usize,
    pub end_vaddr: usize,
}

/// Block-promotion policy shared by the pure planning steps.
#[derive(Clone, Copy)]
#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) struct WalkPolicy {
    pub max_block_level: usize,
    pub allow_huge: bool,
}

/// Outcome returned by the single-level chunk walker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub enum WalkOutcome {
    Complete,
    Callback {
        completed: usize,
        attempted: PlannedChunk,
    },
    VirtualAddressOverflow {
        completed: usize,
        base: usize,
        advance: usize,
    },
    PhysicalAddressOverflow {
        completed: usize,
        base: usize,
        advance: usize,
    },
}

/// Outcome returned by the recursive leaf-planning walker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub enum LeafWalkOutcome {
    Complete,
    Callback,
    VirtualAddressOverflow { base: usize, advance: usize },
    PhysicalAddressOverflow { base: usize, advance: usize },
}

/// Visitor receiving the leaf/table recursion of the planning walker.
#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) trait RecursiveLeafVisitor<E> {
    type Parent;

    fn visit_leaf(&mut self, level: usize, chunk: PlannedChunk) -> Result<(), E>;
    fn enter_table(&mut self, level: usize, chunk: PlannedChunk) -> Result<Self::Parent, E>;
    fn leave_table(&mut self, parent: Self::Parent);
}

/// Single-level walker result together with the proof-only emitted chunk log.
#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) struct PlannedWalkResult {
    pub outcome: WalkOutcome,
    #[cfg(verus_keep_ghost_body)]
    pub log: Ghost<Seq<PlannedChunk>>,
    #[cfg(verus_keep_ghost_body)]
    pub visit_results: Ghost<Seq<bool>>,
}

/// Recursive leaf walker result together with the proof-only emitted leaf log.
#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) struct LeafWalkResult {
    pub outcome: LeafWalkOutcome,
    #[cfg(verus_keep_ghost_body)]
    pub leaves: Ghost<Seq<(int, int, int, int, int, bool)>>,
    #[cfg(verus_keep_ghost_body)]
    pub callback_events: Ghost<Seq<(int, int, int, int, int, bool, bool, int, int)>>,
    #[cfg(verus_keep_ghost_body)]
    pub visit_results: Ghost<Seq<bool>>,
    #[cfg(verus_keep_ghost_body)]
    pub attempted_callback: Ghost<Option<(int, PlannedChunk, int)>>,
}

/// Child range and decreased level produced by one non-leaf chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) struct ChildWalk {
    pub level: usize,
    pub start_vaddr: usize,
    pub start_paddr: usize,
    pub end_vaddr: usize,
}

/// Error returned by structural frame counting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub enum FrameCountError {
    VirtualAddress { base: usize, advance: usize },
    PhysicalAddress { base: usize, advance: usize },
    TooManyFrames { frames: usize, additional: usize },
}

/// Derives the unique child range and descended level of a non-leaf chunk.
#[cfg_attr(feature = "verus", verus_verify)]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            1 < level && level <= usize::BITS,
            start_vaddr <= end_vaddr,
        ensures
            #[verifier::proof_note("recursive_leaf_coverage")]
            ret.level == level - 1,
            ret.start_vaddr == start_vaddr,
            ret.start_paddr == start_paddr,
            ret.end_vaddr == end_vaddr,
    )
)]
pub(crate) fn child_transition(
    level: usize,
    start_vaddr: usize,
    start_paddr: usize,
    end_vaddr: usize,
) -> ChildWalk {
    ChildWalk {
        level: level - 1,
        start_vaddr,
        start_paddr,
        end_vaddr,
    }
}

/// Computes the byte span represented by `level` for the supplied geometry.
#[cfg_attr(feature = "verus", verus_verify)]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            approved_geometry(page_size as int, level_bits@),
            usize::BITS == 64,
            1 <= level && level <= level_bits@.len(),
        ensures
            #[verifier::proof_note("geometry_level_span")]
            geometry_level_span_contract(page_size as int, level as int, ret as int),
    )
)]
pub(crate) fn level_size(page_size: usize, level_bits: &[usize], level: usize) -> usize {
    if level == 1 {
        return page_size;
    }
    let total_levels = level_bits.len();
    let start_index = total_levels - level + 1;
    let mut shift = 0usize;
    let mut index = start_index;
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            invariant
                approved_geometry(page_size as int, level_bits@),
                usize::BITS == 64,
                1 <= level && level <= level_bits@.len(),
                page_size > 0,
                total_levels == level_bits.len(),
                1 <= start_index && start_index <= index && index <= total_levels,
                shift as int == bits_sum(level_bits@, start_index as int, index as int),
                shift <= 33,
            decreases
                total_levels - index,
        )
    )]
    while index < total_levels {
        #[cfg(verus_only)]
        proof! {
            assert(index < level_bits.len());
            crate::verification::lemma_approved_bit_bound(
                page_size as int,
                level_bits@,
                index as int,
            );
            assert(level_bits@[index as int] as int
                <= if page_size == 4096 { 9int } else { 11int });
        }
        shift += level_bits[index];
        index += 1;
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_bits_sum_snoc(
                level_bits@,
                start_index as int,
                (index as int) - 1,
            );
            crate::verification::lemma_approved_bits_sum_bound(
                page_size as int,
                level_bits@,
                start_index as int,
                index as int,
            );
            assert(shift as int == bits_sum(level_bits@, start_index as int, index as int));
            assert(shift <= 33);
        }
    }
    #[cfg(verus_only)]
    proof! {
        assert(page_size > 0);
        assert(start_index as int
            == (level_bits@.len() as int) - level as int + 1);
        assert(total_levels as int == level_bits@.len() as int);
        assert(shift as int
            == bits_sum(
                level_bits@,
                (level_bits@.len() as int) - level as int + 1,
                level_bits@.len() as int,
            ));
        crate::verification::lemma_approved_shift_bounds(
            page_size as int,
            level_bits@,
            level as int,
            shift as int,
        );
        assert(shift < usize::BITS);
        assert(page_size * pow2(shift as nat) <= usize::MAX as int);
        lemma_usize_shl_is_mul(page_size, shift);
    }
    let result = page_size << shift;
    #[cfg(verus_only)]
    proof! {
        assert(result as int
            == page_size as int * pow2(shift as nat));
        assert(result as int == level_span(page_size as int, level as int));
    }
    result
}

/// Validates a mapping request before any chunk is visited.
#[cfg_attr(feature = "verus", verus_verify)]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            page_size > 0,
        ensures
            #[verifier::proof_note("mapping_request_validation")]
            mapping_request_acceptance_contract(
                page_size as int,
                vaddr as int,
                paddr as int,
                size as int,
                ret is Ok,
            ),
            ret is Ok ==> ret->Ok_0.mapped_size as int == rounded_page_size(
                size as int,
                page_size as int,
            ),
            ret is Ok ==> ret->Ok_0.end_vaddr as int == vaddr as int + size as int,
    )
)]
pub(crate) fn validate_mapping_request(
    page_size: usize,
    vaddr: usize,
    paddr: usize,
    size: usize,
) -> Result<ValidatedMapping, MappingRequestError> {
    if size == 0 {
        return Err(MappingRequestError::ZeroSize);
    }
    if !vaddr.is_multiple_of(page_size) {
        return Err(MappingRequestError::VirtualStartUnaligned);
    }
    if !paddr.is_multiple_of(page_size) {
        return Err(MappingRequestError::PhysicalStartUnaligned);
    }
    let mapped_size = size
        .checked_next_multiple_of(page_size)
        .ok_or(MappingRequestError::AddressOverflow)?;
    if vaddr.checked_add(mapped_size).is_none() || paddr.checked_add(mapped_size).is_none() {
        return Err(MappingRequestError::AddressOverflow);
    }
    let end_vaddr = vaddr
        .checked_add(size)
        .ok_or(MappingRequestError::AddressOverflow)?;
    Ok(ValidatedMapping {
        mapped_size,
        end_vaddr,
    })
}

/// Chooses the next chunk at `level` without reading or writing a page table.
#[cfg_attr(feature = "verus", verus_verify)]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            level_size > 0,
            vaddr < end_vaddr,
        ensures
            #[verifier::proof_note("chunk_selection_matches_plan")]
            chunk_decision_contract(
                level as int,
                level_size as int,
                max_block_level as int,
                allow_huge,
                vaddr as int,
                paddr as int,
                end_vaddr as int,
                ret.covered as int,
                ret.huge,
                ret.leaf,
            ),
            ret.covered as int == chunk_covered(
                level_size as int,
                vaddr as int,
                end_vaddr as int,
            ),
            ret.covered > 0,
            ret.covered <= level_size,
            ret.huge == chunk_huge(
                level as int,
                level_size as int,
                max_block_level as int,
                allow_huge,
                vaddr as int,
                paddr as int,
                end_vaddr as int,
            ),
            ret.leaf == (level == 1 || ret.huge),
            ret.huge ==> vaddr % level_size == 0,
    )
)]
pub(crate) fn decide_chunk(
    level: usize,
    level_size: usize,
    max_block_level: usize,
    allow_huge: bool,
    vaddr: usize,
    paddr: usize,
    end_vaddr: usize,
) -> ChunkDecision {
    let remaining = end_vaddr - vaddr;
    // Work from the offset to avoid overflowing at the final sign-extended
    // page-table entry.
    let entry_remaining = level_size - vaddr % level_size;
    let covered = remaining.min(entry_remaining);
    let huge = level > 1
        && allow_huge
        && level <= max_block_level
        && covered == level_size
        && paddr.is_multiple_of(level_size);
    ChunkDecision {
        covered,
        huge,
        leaf: level == 1 || huge,
    }
}

/// Visits each chunk at one table level in ascending address order.
#[cfg_attr(feature = "verus", verus_verify)]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret =>
        requires
            approved_geometry(page_size as int, level_bits@),
            usize::BITS == 64,
            1 <= level && level <= level_bits@.len(),
            range.start_vaddr <= range.end_vaddr,
            range.start_vaddr % page_size == 0,
            (*callback_error) is None,
        ensures
            #[verifier::proof_note("chunk_walk_ordered_coverage")]
            walk_ordered_coverage_contract(
                page_size as int,
                level as int,
                level_span(page_size as int, level as int),
                policy.max_block_level as int,
                policy.allow_huge,
                range.start_vaddr as int,
                range.start_paddr as int,
                range.end_vaddr as int,
                ret.outcome,
            ),
            #[verifier::proof_note("chunk_walk_stops_on_error")]
            walk_error_trace_contract(
                page_size as int,
                level as int,
                level_span(page_size as int, level as int),
                policy.max_block_level as int,
                policy.allow_huge,
                range.start_vaddr as int,
                range.start_paddr as int,
                range.end_vaddr as int,
                ret.log@,
                ret.outcome,
            ),
            #[verifier::proof_note("chunk_walk_stops_on_error")]
            walk_visit_results_contract(
                ret.log@.len() as int,
                ret.visit_results@,
                ret.outcome,
            ),
            ret.outcome == WalkOutcome::Complete ==> walk_complete_log_contract(
                page_size as int,
                level as int,
                level_span(page_size as int, level as int),
                policy.max_block_level as int,
                policy.allow_huge,
                range.start_vaddr as int,
                range.start_paddr as int,
                range.end_vaddr as int,
                ret.log@,
            ),
            walk_outcome_is_callback(ret.outcome) ==> (*final(callback_error)) is Some,
            !walk_outcome_is_callback(ret.outcome) ==> (*final(callback_error)) is None,
    )
)]
pub(crate) fn for_each_planned_chunk<E>(
    level: usize,
    page_size: usize,
    level_bits: &[usize],
    policy: WalkPolicy,
    range: WalkRange,
    callback_error: &mut Option<E>,
    visitor: &mut impl RecursiveLeafVisitor<E>,
) -> PlannedWalkResult {
    let WalkRange {
        start_vaddr,
        start_paddr,
        end_vaddr,
    } = range;
    let WalkPolicy {
        max_block_level,
        allow_huge,
    } = policy;
    #[cfg(verus_only)]
    proof! {
        assert(start_vaddr == range.start_vaddr);
        assert(start_paddr == range.start_paddr);
        assert(end_vaddr == range.end_vaddr);
        assert(max_block_level == policy.max_block_level);
        assert(allow_huge == policy.allow_huge);
    }
    #[cfg(verus_only)]
    proof_decl! {
        let ghost mut log: Seq<PlannedChunk> = Seq::empty();
        let ghost mut visit_results: Seq<bool> = Seq::empty();
    }
    let level_size = level_size(page_size, level_bits, level);
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_approved_level_span(
            page_size as int,
            level_bits@,
            level as int,
        );
        crate::verification::lemma_level_span_levels(
            page_size as int,
            level_bits@,
            level as int,
        );
        crate::verification::lemma_level_span_multiple(
            page_size as int,
            level_bits@,
            level as int,
        );
        assert(level_size as int == level_span(page_size as int, level as int));
        assert(level_size as int % page_size as int == 0);
        if level == 1 {
            assert(level_size == page_size);
        }
    }
    let mut vaddr = start_vaddr;
    let mut paddr = start_paddr;
    let mut completed = 0usize;

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            invariant
                approved_geometry(page_size as int, level_bits@),
                usize::BITS == 64,
                1 <= level && level <= level_bits@.len(),
                start_vaddr == range.start_vaddr,
                start_paddr == range.start_paddr,
                end_vaddr == range.end_vaddr,
                max_block_level == policy.max_block_level,
                allow_huge == policy.allow_huge,
                (*callback_error) is None,
                page_size > 0,
                level_size > 0,
                level_size as int == level_span(page_size as int, level as int),
                level_size as int % page_size as int == 0,
                trace_ordered(
                    page_size as int,
                    level as int,
                    level_size as int,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    log,
                ),
                start_vaddr <= vaddr,
                if level == 1 {
                    vaddr as int <= align_up_page(end_vaddr as int, page_size as int)
                } else {
                    vaddr <= end_vaddr
                },
                vaddr as int - start_vaddr as int == paddr as int - start_paddr as int,
                vaddr < end_vaddr ==> vaddr % page_size == 0,
                trace_end_vaddr(log, start_vaddr as int) == vaddr as int,
                trace_end_paddr(log, start_paddr as int) == paddr as int,
                completed as int == log.len(),
                completed as int <= vaddr as int - start_vaddr as int,
                visit_results.len() == completed as int,
                callback_results_all_ok(visit_results),
            decreases
                if vaddr < end_vaddr {
                    end_vaddr - vaddr
                } else {
                    0
                },
        )
    )]
    while vaddr < end_vaddr {
        let decision = decide_chunk(
            level,
            level_size,
            max_block_level,
            allow_huge,
            vaddr,
            paddr,
            end_vaddr,
        );
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_chunk_covered_props(
                level_size as int,
                vaddr as int,
                end_vaddr as int,
            );
            assert(decision.covered as int == chunk_covered(
                level_size as int,
                vaddr as int,
                end_vaddr as int,
            ));
            assert(decision.covered as int > 0);
            assert(decision.covered as int <= end_vaddr as int - vaddr as int);
            assert(decision.covered as int <= level_size as int - vaddr as int % level_size as int);
            if decision.huge {
                assert(decision.covered == level_size);
                assert(vaddr % level_size == 0);
            }
        }
        let table_end_vaddr = if decision.leaf {
            vaddr
        } else {
            match vaddr.checked_add(decision.covered) {
                Some(end) => end,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(vaddr as int + decision.covered as int
                            > usize::MAX as int);
                        assert(trace_ordered(
                            page_size as int,
                            level as int,
                            level_size as int,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            log,
                        ));
                        assert(log.len() == completed as int);
                    }
                    return {
                        proof_with! {
                            log: Ghost(log),
                            visit_results: Ghost(visit_results)
                        }
                        PlannedWalkResult {
                            outcome: WalkOutcome::VirtualAddressOverflow {
                                completed,
                                base: vaddr,
                                advance: decision.covered,
                            },
                        }
                    };
                }
            }
        };
        let chunk = PlannedChunk {
            start_vaddr: vaddr,
            start_paddr: paddr,
            level_size,
            covered: decision.covered,
            huge: decision.huge,
            leaf: decision.leaf,
            table_end_vaddr,
        };
        #[cfg(verus_only)]
        proof! {
            assert(chunk.start_vaddr as int % page_size as int == 0);
            assert(chunk.level_size as int == level_size as int);
            assert(chunk.covered as int == chunk_covered(
                level_size as int,
                chunk.start_vaddr as int,
                end_vaddr as int,
            ));
            assert(chunk.huge == chunk_huge(
                level as int,
                level_size as int,
                max_block_level as int,
                allow_huge,
                chunk.start_vaddr as int,
                chunk.start_paddr as int,
                end_vaddr as int,
            ));
            assert(chunk.leaf == (level == 1 || chunk.huge));
            assert(chunk.table_end_vaddr as int == (if chunk.leaf {
                chunk.start_vaddr as int
            } else {
                chunk.start_vaddr as int + chunk.covered as int
            }));
            assert(chunk_advance(chunk) > 0);
            assert(chunk_advance(chunk) <= level_size as int);
            assert(chunk.huge ==> chunk.start_vaddr as int % level_size as int == 0);
            assert(planned_chunk_valid(
                page_size as int,
                level as int,
                level_size as int,
                max_block_level as int,
                allow_huge,
                end_vaddr as int,
                chunk,
            ));
            if log.len() > 0 {
                let old = log[log.len() - 1];
                assert(planned_chunk_valid(
                    page_size as int,
                    level as int,
                    level_size as int,
                    max_block_level as int,
                    allow_huge,
                    end_vaddr as int,
                    log[log.len() - 1],
                ));
                assert(old == log[log.len() - 1]);
                assert(chunk_next_vaddr(old) == vaddr as int);
                assert(chunk_next_vaddr(old) < end_vaddr as int);
                if old.leaf {
                    if level == 1 {
                        assert(old.level_size as int == level_size as int);
                        assert(old.level_size as int == page_size as int);
                        assert(old.start_vaddr as int % level_size as int == 0);
                        assert(old.covered as int == chunk_covered(
                            level_size as int,
                            old.start_vaddr as int,
                            end_vaddr as int,
                        ));
                        crate::verification::lemma_chunk_covered_props(
                            level_size as int,
                            old.start_vaddr as int,
                            end_vaddr as int,
                        );
                        assert(end_vaddr as int - old.start_vaddr as int > level_size as int);
                        assert(old.covered as int == level_size as int);
                    } else {
                        assert(old.huge);
                        assert(old.covered as int == level_size as int);
                    }
                } else {
                    assert(old.table_end_vaddr as int
                        == old.start_vaddr as int + old.covered as int);
                    assert((old.covered as int)
                        < (end_vaddr as int) - (old.start_vaddr as int));
                    assert(old.covered as int == chunk_covered(
                        level_size as int,
                        old.start_vaddr as int,
                        end_vaddr as int,
                    ));
                    crate::verification::lemma_chunk_covered_props(
                        level_size as int,
                        old.start_vaddr as int,
                        end_vaddr as int,
                    );
                    assert(old.covered as int
                        == level_size as int - old.start_vaddr as int % level_size as int);
                    assert(old.table_end_vaddr as int
                        == entry_boundary(old.start_vaddr as int, level_size as int));
                    crate::verification::lemma_entry_boundary(
                        old.start_vaddr as int,
                        level_size as int,
                    );
                    assert(old.table_end_vaddr as int % level_size as int == 0);
                }
            }
            assert(exists|trace: Seq<PlannedChunk>| (
                trace_ordered(
                    page_size as int,
                    level as int,
                    level_size as int,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    trace,
                )
                && trace.len() == completed as int
                && planned_chunk_valid(
                    page_size as int,
                    level as int,
                    level_size as int,
                    max_block_level as int,
                    allow_huge,
                    end_vaddr as int,
                    chunk,
                )
                && chunk.start_vaddr as int == trace_end_vaddr(trace, start_vaddr as int)
                && chunk.start_paddr as int == trace_end_paddr(trace, start_paddr as int)
                && chunk.start_paddr as int - start_paddr as int
                    == chunk.start_vaddr as int - start_vaddr as int
            ));
        }
        match visitor.visit_leaf(level, chunk) {
            Ok(()) => {
                #[cfg(verus_only)]
                proof! {
                    log = log.push(chunk);
                    let old_results = visit_results;
                    visit_results = visit_results.push(true);
                    assert(visit_results.subrange(0, old_results.len() as int) == old_results);
                    assert(callback_results_all_ok(visit_results));
                    assert(trace_ordered(
                        page_size as int,
                        level as int,
                        level_size as int,
                        max_block_level as int,
                        allow_huge,
                        start_vaddr as int,
                        start_paddr as int,
                        end_vaddr as int,
                        log,
                    ));
                    assert(log.len() as int == completed as int + 1);
                    assert(vaddr < usize::MAX);
                    assert(completed < usize::MAX);
                }
            }
            Err(error) => {
                #[cfg(verus_only)]
                proof! {
                    assert(trace_ordered(
                        page_size as int,
                        level as int,
                        level_size as int,
                        max_block_level as int,
                        allow_huge,
                        start_vaddr as int,
                        start_paddr as int,
                        end_vaddr as int,
                        log,
                    ));
                    assert(log.len() == completed as int);
                    assert(planned_chunk_valid(
                        page_size as int,
                        level as int,
                        level_size as int,
                        max_block_level as int,
                        allow_huge,
                        end_vaddr as int,
                        chunk,
                    ));
                    assert(chunk.start_vaddr as int
                        == trace_end_vaddr(log, start_vaddr as int));
                    assert(chunk.start_paddr as int
                        == trace_end_paddr(log, start_paddr as int));
                    assert(chunk.start_paddr as int - start_paddr as int
                        == chunk.start_vaddr as int - start_vaddr as int);
                    visit_results = visit_results.push(false);
                }
                *callback_error = Some(error);
                return {
                    proof_with! {
                        log: Ghost(log),
                        visit_results: Ghost(visit_results)
                    }
                    PlannedWalkResult {
                        outcome: WalkOutcome::Callback {
                            completed,
                            attempted: chunk,
                        },
                    }
                };
            }
        }
        completed += 1;
        #[cfg(verus_only)]
        proof! {
            assert(completed as int == log.len());
            assert(visit_results.len() == completed as int);
            assert(callback_results_all_ok(visit_results));
        }

        if decision.leaf {
            match vaddr.checked_add(level_size) {
                Some(next) => vaddr = next,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(vaddr as int + level_size as int > usize::MAX as int);
                        assert(trace_ordered(
                            page_size as int,
                            level as int,
                            level_size as int,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            log,
                        ));
                        assert(log.len() == completed as int);
                    }
                    return {
                        proof_with! {
                            log: Ghost(log),
                            visit_results: Ghost(visit_results)
                        }
                        PlannedWalkResult {
                            outcome: WalkOutcome::VirtualAddressOverflow {
                                completed,
                                base: vaddr,
                                advance: level_size,
                            },
                        }
                    };
                }
            }
            match paddr.checked_add(level_size) {
                Some(next) => paddr = next,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(paddr as int + level_size as int > usize::MAX as int);
                        assert(trace_ordered(
                            page_size as int,
                            level as int,
                            level_size as int,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            log,
                        ));
                        assert(log.len() == completed as int);
                    }
                    return {
                        proof_with! {
                            log: Ghost(log),
                            visit_results: Ghost(visit_results)
                        }
                        PlannedWalkResult {
                            outcome: WalkOutcome::PhysicalAddressOverflow {
                                completed,
                                base: paddr,
                                advance: level_size,
                            },
                        }
                    };
                }
            }
        } else {
            vaddr = table_end_vaddr;
            match paddr.checked_add(decision.covered) {
                Some(next) => paddr = next,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(paddr as int + decision.covered as int > usize::MAX as int);
                        assert(trace_ordered(
                            page_size as int,
                            level as int,
                            level_size as int,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            log,
                        ));
                        assert(log.len() == completed as int);
                    }
                    return {
                        proof_with! {
                            log: Ghost(log),
                            visit_results: Ghost(visit_results)
                        }
                        PlannedWalkResult {
                            outcome: WalkOutcome::PhysicalAddressOverflow {
                                completed,
                                base: paddr,
                                advance: decision.covered,
                            },
                        }
                    };
                }
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(log.len() > 0);
            assert(log[log.len() - 1] == chunk);
            assert(chunk_advance(chunk) == if decision.leaf {
                level_size as int
            } else {
                decision.covered as int
            });
            assert(chunk_next_vaddr(chunk) == vaddr as int);
            assert(chunk_next_paddr(chunk) == paddr as int);
            assert(trace_end_vaddr(log, start_vaddr as int) == vaddr as int);
            assert(trace_end_paddr(log, start_paddr as int) == paddr as int);
            assert(vaddr as int - start_vaddr as int == paddr as int - start_paddr as int);
            if level == 1 {
                crate::verification::lemma_page_step_within_rounded_end(
                    chunk.start_vaddr as int,
                    end_vaddr as int,
                    page_size as int,
                );
                assert(vaddr as int <= align_up_page(end_vaddr as int, page_size as int));
            } else if decision.leaf {
                crate::verification::lemma_chunk_covered_props(
                    level_size as int,
                    chunk.start_vaddr as int,
                    end_vaddr as int,
                );
                assert(decision.huge);
                assert(decision.covered == level_size);
                assert(decision.covered as int
                    <= end_vaddr as int - chunk.start_vaddr as int);
                assert(vaddr as int <= end_vaddr as int);
            } else {
                crate::verification::lemma_chunk_covered_props(
                    level_size as int,
                    chunk.start_vaddr as int,
                    end_vaddr as int,
                );
                assert(decision.covered as int
                    <= end_vaddr as int - chunk.start_vaddr as int);
                assert(vaddr as int <= end_vaddr as int);
            }
            if vaddr < end_vaddr {
                assert(chunk.start_vaddr as int % page_size as int == 0);
                if decision.leaf {
                    assert(vaddr as int
                        == chunk.start_vaddr as int + level_size as int);
                    lemma_mod_adds(
                        chunk.start_vaddr as int,
                        level_size as int,
                        page_size as int,
                    );
                    assert(chunk.start_vaddr as int % page_size as int == 0);
                    assert(level_size as int % page_size as int == 0);
                    assert(vaddr % page_size == 0);
                } else {
                    crate::verification::lemma_chunk_covered_props(
                        level_size as int,
                        chunk.start_vaddr as int,
                        end_vaddr as int,
                    );
                    assert((decision.covered as int)
                        < (end_vaddr as int) - (chunk.start_vaddr as int));
                    assert(decision.covered as int
                        == level_size as int - chunk.start_vaddr as int % level_size as int);
                    assert(vaddr as int
                        == entry_boundary(chunk.start_vaddr as int, level_size as int));
                    crate::verification::lemma_boundary_page_aligned(
                        chunk.start_vaddr as int,
                        level_size as int,
                        page_size as int,
                    );
                    assert(vaddr % page_size == 0);
                }
            }
            assert(chunk_advance(chunk) >= 1);
            assert(completed as int <= vaddr as int - start_vaddr as int);
        }
    }
    #[cfg(verus_only)]
    proof! {
        assert(trace_ordered(
            page_size as int,
            level as int,
            level_size as int,
            max_block_level as int,
            allow_huge,
            start_vaddr as int,
            start_paddr as int,
            end_vaddr as int,
            log,
        ));
        assert(!(vaddr < end_vaddr));
        assert(trace_end_vaddr(log, start_vaddr as int) == vaddr as int);
        assert(trace_end_paddr(log, start_paddr as int) == paddr as int);
        if level == 1 {
            if log.len() == 0 {
                assert(vaddr == start_vaddr);
                assert(vaddr == end_vaddr);
                assert(start_vaddr % page_size == 0);
                assert(align_up_page(end_vaddr as int, page_size as int)
                    == start_vaddr as int);
            } else {
                let last = log[log.len() - 1];
                assert(planned_chunk_valid(
                    page_size as int,
                    level as int,
                    level_size as int,
                    max_block_level as int,
                    allow_huge,
                    end_vaddr as int,
                    last,
                ));
                assert((last.start_vaddr as int) < (end_vaddr as int));
                assert(last.level_size as int == level_size as int);
                assert(level_size as int == page_size as int);
                assert(chunk_advance(last) == page_size as int);
                assert(trace_end_vaddr(log, start_vaddr as int)
                    == chunk_next_vaddr(last));
                assert(chunk_next_vaddr(last)
                    == last.start_vaddr as int + page_size as int);
                assert(vaddr as int == last.start_vaddr as int + page_size as int);
                assert(vaddr as int >= end_vaddr as int);
                crate::verification::lemma_aligned_ceiling(
                    last.start_vaddr as int,
                    end_vaddr as int,
                    page_size as int,
                );
                assert(trace_end_vaddr(log, start_vaddr as int)
                    == align_up_page(end_vaddr as int, page_size as int));
            }
        } else {
            assert(vaddr == end_vaddr);
            assert(trace_end_vaddr(log, start_vaddr as int) == end_vaddr as int);
        }
        if log.len() == 0 {
            assert(trace_end_paddr(log, start_paddr as int) == start_paddr as int);
            assert(trace_end_vaddr(log, start_vaddr as int) == start_vaddr as int);
        } else {
            let last = log[log.len() - 1];
            assert(chunk_next_paddr(last) - start_paddr as int
                == chunk_next_vaddr(last) - start_vaddr as int);
            assert(trace_end_paddr(log, start_paddr as int) - start_paddr as int
                == trace_end_vaddr(log, start_vaddr as int) - start_vaddr as int);
        }
        assert(trace_end_vaddr(log, start_vaddr as int)
            == if level == 1 {
                align_up_page(end_vaddr as int, page_size as int)
            } else {
                end_vaddr as int
            });
        assert(trace_end_paddr(log, start_paddr as int) - start_paddr as int
            == trace_end_vaddr(log, start_vaddr as int) - start_vaddr as int);
        crate::verification::lemma_traced_child_ranges_compose(
            page_size as int,
            level as int,
            level_size as int,
            max_block_level as int,
            allow_huge,
            start_vaddr as int,
            start_paddr as int,
            end_vaddr as int,
            log,
        );
        assert(exists|trace: Seq<PlannedChunk>| (
            trace_ordered(
                page_size as int,
                level as int,
                level_size as int,
                max_block_level as int,
                allow_huge,
                start_vaddr as int,
                start_paddr as int,
                end_vaddr as int,
                trace,
            )
            && trace_end_vaddr(trace, start_vaddr as int) == if level == 1 {
                align_up_page(end_vaddr as int, page_size as int)
            } else {
                end_vaddr as int
            }
            && trace_end_paddr(trace, start_paddr as int) - start_paddr as int
                == trace_end_vaddr(trace, start_vaddr as int) - start_vaddr as int
            && traced_child_ranges_compose(
                page_size as int,
                start_vaddr as int,
                start_paddr as int,
                end_vaddr as int,
                trace,
            )
        ));
        assert(callback_results_all_ok(visit_results));
        assert(visit_results.len() == log.len() as int);
    }
    {
        proof_with! {
            log: Ghost(log),
            visit_results: Ghost(visit_results)
        }
        PlannedWalkResult {
            outcome: WalkOutcome::Complete,
        }
    }
}

/// Walks the complete recursive mapping plan and reports its leaf sequence.
#[cfg_attr(all(feature = "verus", verus_only), verifier::rlimit(200))]
#[cfg_attr(feature = "verus", verus_verify)]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret =>
        requires
            approved_geometry(page_size as int, level_bits@),
            usize::BITS == 64,
            1 <= level && level <= level_bits@.len(),
            range.start_vaddr <= range.end_vaddr,
            range.start_vaddr % page_size == 0,
            (*callback_error) is None,
        ensures
            #[verifier::proof_note("recursive_leaf_coverage")]
            recursive_leaf_coverage_contract(
                page_size as int,
                level as int,
                level_bits@,
                policy.max_block_level as int,
                policy.allow_huge,
                range.start_vaddr as int,
                range.start_paddr as int,
                range.end_vaddr as int,
                ret.outcome,
                (*final(callback_error)) is Some,
                ret.leaves@,
            ),
            #[verifier::proof_note("recursive_leaf_coverage")]
            recursive_leaf_trace_contract(
                page_size as int,
                level as int,
                level_bits@,
                policy.max_block_level as int,
                policy.allow_huge,
                range.start_vaddr as int,
                range.start_paddr as int,
                range.end_vaddr as int,
                ret.outcome,
                (*final(callback_error)) is Some,
                ret.leaves@,
                ret.callback_events@,
                ret.visit_results@,
                ret.attempted_callback@,
            ),
        decreases
            level,
    )
)]
pub(crate) fn for_each_recursive_leaf<E, V: RecursiveLeafVisitor<E>>(
    level: usize,
    page_size: usize,
    level_bits: &[usize],
    policy: WalkPolicy,
    range: WalkRange,
    callback_error: &mut Option<E>,
    visitor: &mut V,
) -> LeafWalkResult {
    let WalkRange {
        start_vaddr,
        start_paddr,
        end_vaddr,
    } = range;
    let WalkPolicy {
        max_block_level,
        allow_huge,
    } = policy;
    #[cfg(verus_only)]
    proof! {
        assert(start_vaddr == range.start_vaddr);
        assert(start_paddr == range.start_paddr);
        assert(end_vaddr == range.end_vaddr);
        assert(max_block_level == policy.max_block_level);
        assert(allow_huge == policy.allow_huge);
    }
    if level == 1 {
        let planned = for_each_planned_chunk(
            level,
            page_size,
            level_bits,
            policy,
            range,
            callback_error,
            visitor,
        );
        #[cfg(verus_only)]
        proof_decl! {
            let ghost level1_leaves = leaf_views(level as int, planned.log@);
            let ghost mut level1_events =
                callback_events_of_log(1, planned.log@, end_vaddr as int);
            let ghost level1_visit_results = planned.visit_results@;
            let ghost mut level1_attempted: Option<(int, PlannedChunk, int)> = None;
        }
        let outcome = match planned.outcome {
            WalkOutcome::Complete => LeafWalkOutcome::Complete,
            WalkOutcome::Callback { .. } => LeafWalkOutcome::Callback,
            WalkOutcome::VirtualAddressOverflow { base, advance, .. } => {
                LeafWalkOutcome::VirtualAddressOverflow { base, advance }
            }
            WalkOutcome::PhysicalAddressOverflow { base, advance, .. } => {
                LeafWalkOutcome::PhysicalAddressOverflow { base, advance }
            }
        };
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_level_span_levels(
                page_size as int,
                level_bits@,
                level as int,
            );
            assert(level_span(page_size as int, level as int) == page_size as int);
            assert(start_vaddr >= 0);
            assert(start_paddr >= 0);
            assert(end_vaddr >= 0);
            assert(page_size > 0);
            assert(start_vaddr % page_size == 0);
            assert(level == 1);
            crate::verification::lemma_leaf_views_len(level as int, planned.log@);
            assert(level1_leaves.len() == planned.log@.len());
            lemma_callback_events_of_log_len(1, planned.log@, end_vaddr as int);
            assert(walk_visit_results_contract(
                planned.log@.len() as int,
                level1_visit_results,
                planned.outcome,
            ));
            match planned.outcome {
                WalkOutcome::Callback { attempted, .. } => {
                    level1_attempted = Some((1int, attempted, end_vaddr as int));
                    level1_events = level1_events.push(callback_event(
                        1,
                        attempted,
                        end_vaddr as int,
                    ));
                }
                _ => {}
            }
            if planned.outcome == WalkOutcome::Complete {
                assert(walk_complete_log_contract(
                    page_size as int,
                    level as int,
                    level_span(page_size as int, level as int),
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                ));
                assert(trace_ordered(
                    page_size as int,
                    1,
                    page_size as int,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                ));
                lemma_level1_trace_log_all_leaf(
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                );
                lemma_level1_leaf_plan_matches_log(
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                );
                assert(level1_leaves == recursive_leaf_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                ));
                assert(callback_results_all_ok(level1_visit_results));
                assert(level1_attempted is None);
                lemma_level1_callback_events_prefix_after_trace(
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                );
                lemma_align_up_page_at_least(end_vaddr as int, page_size as int);
                assert(trace_end_vaddr(planned.log@, start_vaddr as int)
                    == align_up_page(end_vaddr as int, page_size as int));
                assert(trace_end_vaddr(planned.log@, start_vaddr as int)
                    >= end_vaddr as int);
                let callback_tail = recursive_callback_plan(
                    1,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    trace_end_vaddr(planned.log@, start_vaddr as int),
                    start_paddr as int
                        + (trace_end_vaddr(planned.log@, start_vaddr as int)
                            - start_vaddr as int),
                    end_vaddr as int,
                );
                assert(callback_tail == Seq::empty());
                assert(level1_events
                    == callback_events_of_log(1, planned.log@, end_vaddr as int));
                assert(level1_events.add(callback_tail)
                    == recursive_callback_plan(
                        level as int,
                        page_size as int,
                        level_bits@,
                        max_block_level as int,
                        allow_huge,
                        start_vaddr as int,
                        start_paddr as int,
                        end_vaddr as int,
                    ));
                assert(level1_events == recursive_callback_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                ));
                assert(level1_events.len() == level1_visit_results.len());
                lemma_callback_events_of_log_leaves(
                    planned.log@,
                    end_vaddr as int,
                    level1_visit_results,
                );
                assert(callback_events_leaves(
                    level1_events,
                    level1_visit_results,
                ) == level1_leaves);
            } else {
                assert(walk_error_trace_contract(
                    page_size as int,
                    level as int,
                    level_span(page_size as int, level as int),
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                    planned.outcome,
                ));
                assert(trace_ordered(
                    page_size as int,
                    1,
                    page_size as int,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                ));
                lemma_level1_trace_log_all_leaf(
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                );
                lemma_level1_leaf_plan_prefix_after_trace(
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                );
                let rest_plan = recursive_leaf_plan(
                    1,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    trace_end_vaddr(planned.log@, start_vaddr as int),
                    start_paddr as int
                        + (trace_end_vaddr(planned.log@, start_vaddr as int)
                            - start_vaddr as int),
                    end_vaddr as int,
                );
                lemma_leaf_plan_prefix_from_append(level1_leaves, rest_plan);
                assert(level1_leaves.add(rest_plan) == recursive_leaf_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                ));
                lemma_level1_callback_events_prefix_after_trace(
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                );
                lemma_trace_end_paddr_offset(
                    page_size as int,
                    level as int,
                    level_span(page_size as int, level as int),
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                    planned.log@,
                );
                assert(trace_end_paddr(planned.log@, start_paddr as int)
                    == start_paddr as int
                        + (trace_end_vaddr(planned.log@, start_vaddr as int)
                            - start_vaddr as int));
                let callback_tail = recursive_callback_plan(
                    1,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    trace_end_vaddr(planned.log@, start_vaddr as int),
                    start_paddr as int
                        + (trace_end_vaddr(planned.log@, start_vaddr as int)
                            - start_vaddr as int),
                    end_vaddr as int,
                );
                assert(callback_events_of_log(1, planned.log@, end_vaddr as int)
                    .add(callback_tail) == recursive_callback_plan(
                        level as int,
                        page_size as int,
                        level_bits@,
                        max_block_level as int,
                        allow_huge,
                        start_vaddr as int,
                        start_paddr as int,
                        end_vaddr as int,
                    ));
                match planned.outcome {
                    WalkOutcome::Complete => {}
                    WalkOutcome::Callback { completed, attempted } => {
                        assert((*callback_error) is Some);
                        assert(level1_attempted == Some((1int, attempted, end_vaddr as int)));
                        assert((attempted.start_vaddr as int) < (end_vaddr as int));
                        assert(planned_chunk_valid(
                            page_size as int,
                            1,
                            level_span(page_size as int, 1),
                            max_block_level as int,
                            allow_huge,
                            end_vaddr as int,
                            attempted,
                        ));
                        assert(attempted.leaf);
                        assert(completed as int == level1_leaves.len());
                        assert(level1_visit_results.len() == completed as int + 1);
                        assert(callback_results_all_ok(
                            level1_visit_results.subrange(0, completed as int),
                        ));
                        assert(!level1_visit_results[completed as int]);
                        assert(callback_results_ends_with_failure(level1_visit_results));
                        let failed_event = callback_event(1, attempted, end_vaddr as int);
                        assert(level1_events == callback_events_of_log(
                            1,
                            planned.log@,
                            end_vaddr as int,
                        ).add(seq![failed_event]));
                        assert(level1_events.len() > 0);
                        assert(level1_events[level1_events.len() - 1]
                            == failed_event);
                        assert(attempted.start_vaddr as int
                            == trace_end_vaddr(planned.log@, start_vaddr as int));
                        assert(attempted.start_paddr as int
                            == trace_end_paddr(planned.log@, start_paddr as int));
                        assert(level_span(page_size as int, 1) == page_size as int);
                        assert(attempted.level_size as int == page_size as int);
                        assert(attempted.covered as int == chunk_covered(
                            page_size as int,
                            attempted.start_vaddr as int,
                            end_vaddr as int,
                        ));
                        assert(!attempted.huge);
                        assert(attempted.table_end_vaddr as int
                            == attempted.start_vaddr as int);
                        let after_failed = recursive_callback_plan(
                            1,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            attempted.start_vaddr as int + page_size as int,
                            attempted.start_paddr as int + page_size as int,
                            end_vaddr as int,
                        );
                        assert(callback_tail == seq![failed_event].add(after_failed));
                        assert(callback_events_of_log(
                            1,
                            planned.log@,
                            end_vaddr as int,
                        ).add(callback_tail) == level1_events.add(after_failed));
                        lemma_callback_plan_prefix_from_append(level1_events, after_failed);
                        lemma_level1_leaf_views_next_vaddr(
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            planned.log@,
                        );
                        lemma_trace_end_vaddr_ge_start(
                            page_size as int,
                            level as int,
                            level_span(page_size as int, level as int),
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            planned.log@,
                        );
                        assert(next_leaf_vaddr_after(
                            level1_leaves,
                            start_vaddr as int,
                        ) == attempted.start_vaddr as int);
                        assert(start_vaddr as int <= attempted.start_vaddr as int);
                        let completed_results = level1_visit_results.subrange(
                            0,
                            completed as int,
                        );
                        assert(completed as int == planned.log@.len());
                        assert(completed_results.len() == planned.log@.len());
                        assert(callback_results_all_ok(completed_results));
                        lemma_callback_events_of_log_leaves(
                            planned.log@,
                            end_vaddr as int,
                            completed_results,
                        );
                        assert(callback_events_leaves(
                            callback_events_of_log(1, planned.log@, end_vaddr as int),
                            completed_results,
                        ) == level1_leaves);
                        assert(level1_visit_results == completed_results.add(seq![false]));
                        lemma_callback_events_leaves_append(
                            callback_events_of_log(1, planned.log@, end_vaddr as int),
                            completed_results,
                            seq![failed_event],
                            seq![false],
                        );
                        assert(attempted.leaf);
                        lemma_callback_events_leaves_singleton(
                            failed_event,
                            false,
                        );
                        assert(callback_events_leaves(
                            seq![failed_event],
                            seq![false],
                        ) == Seq::empty());
                        assert(level1_events == callback_events_of_log(
                            1,
                            planned.log@,
                            end_vaddr as int,
                        ).add(seq![failed_event]));
                        assert(callback_events_leaves(
                            level1_events,
                            level1_visit_results,
                        ) == level1_leaves);
                    }
                    WalkOutcome::VirtualAddressOverflow { completed, base, advance } => {
                        assert((*callback_error) is None);
                        assert(base as int + advance as int > usize::MAX as int);
                        assert(callback_results_all_ok(level1_visit_results));
                        assert(level1_attempted is None);
                        assert(level1_events
                            == callback_events_of_log(1, planned.log@, end_vaddr as int));
                        assert(level1_events.add(callback_tail)
                            == recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ));
                        lemma_callback_plan_prefix_from_append(level1_events, callback_tail);
                        assert(planned.log@.len() == completed as int);
                        assert(level1_visit_results.len() == completed as int);
                        assert(level1_events.len() == level1_visit_results.len());
                        lemma_callback_events_of_log_leaves(
                            planned.log@,
                            end_vaddr as int,
                            level1_visit_results,
                        );
                        assert(callback_events_leaves(
                            level1_events,
                            level1_visit_results,
                        ) == level1_leaves);
                    }
                    WalkOutcome::PhysicalAddressOverflow { completed, base, advance } => {
                        assert((*callback_error) is None);
                        assert(base as int + advance as int > usize::MAX as int);
                        assert(callback_results_all_ok(level1_visit_results));
                        assert(level1_attempted is None);
                        assert(level1_events
                            == callback_events_of_log(1, planned.log@, end_vaddr as int));
                        assert(level1_events.add(callback_tail)
                            == recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ));
                        lemma_callback_plan_prefix_from_append(level1_events, callback_tail);
                        assert(planned.log@.len() == completed as int);
                        assert(level1_visit_results.len() == completed as int);
                        assert(level1_events.len() == level1_visit_results.len());
                        lemma_callback_events_of_log_leaves(
                            planned.log@,
                            end_vaddr as int,
                            level1_visit_results,
                        );
                        assert(callback_events_leaves(
                            level1_events,
                            level1_visit_results,
                        ) == level1_leaves);
                    }
                }
            }
            assert(recursive_leaf_coverage_contract(
                page_size as int,
                level as int,
                level_bits@,
                max_block_level as int,
                allow_huge,
                start_vaddr as int,
                start_paddr as int,
                end_vaddr as int,
                outcome,
                (*callback_error) is Some,
                level1_leaves,
            ));
            assert(recursive_leaf_trace_contract(
                page_size as int,
                level as int,
                level_bits@,
                max_block_level as int,
                allow_huge,
                start_vaddr as int,
                start_paddr as int,
                end_vaddr as int,
                outcome,
                (*callback_error) is Some,
                level1_leaves,
                level1_events,
                level1_visit_results,
                level1_attempted,
            ));
        }
        return {
            proof_with! {
                leaves: Ghost(level1_leaves),
                callback_events: Ghost(level1_events),
                visit_results: Ghost(level1_visit_results),
                attempted_callback: Ghost(level1_attempted)
            }
            LeafWalkResult { outcome }
        };
    }
    let level_size = level_size(page_size, level_bits, level);
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_approved_level_span(
            page_size as int,
            level_bits@,
            level as int,
        );
        crate::verification::lemma_level_span_levels(
            page_size as int,
            level_bits@,
            level as int,
        );
        crate::verification::lemma_level_span_multiple(
            page_size as int,
            level_bits@,
            level as int,
        );
        assert(level_size as int == level_span(page_size as int, level as int));
        assert(level_size as int % page_size as int == 0);
        assert(level > 1);
    }
    let mut vaddr = start_vaddr;
    let mut paddr = start_paddr;
    #[cfg(verus_only)]
    proof_decl! {
        let ghost mut leaves: Seq<(int, int, int, int, int, bool)> = Seq::empty();
        let ghost mut callback_events: Seq<(
            int,
            int,
            int,
            int,
            int,
            bool,
            bool,
            int,
            int,
        )> = Seq::empty();
        let ghost mut visit_results: Seq<bool> = Seq::empty();
        let ghost mut attempted_callback: Option<(int, PlannedChunk, int)> = None;
    }
    #[cfg(verus_only)]
    proof! {
        assert(callback_events == Seq::empty());
        assert(leaves == Seq::empty());
        assert(visit_results == Seq::empty());
        assert(callback_events.add(recursive_callback_plan(
            level as int,
            page_size as int,
            level_bits@,
            max_block_level as int,
            allow_huge,
            vaddr as int,
            paddr as int,
            end_vaddr as int,
        )) == recursive_callback_plan(
            level as int,
            page_size as int,
            level_bits@,
            max_block_level as int,
            allow_huge,
            start_vaddr as int,
            start_paddr as int,
            end_vaddr as int,
        ));
        assert(callback_events.len() == visit_results.len());
        assert(leaves == callback_events_leaves(callback_events, visit_results));
        assert(vaddr < end_vaddr ==> vaddr as int
            == next_leaf_vaddr_after(leaves, start_vaddr as int));
    }
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            invariant
                approved_geometry(page_size as int, level_bits@),
                usize::BITS == 64,
                1 <= level && level <= level_bits@.len(),
                start_vaddr == range.start_vaddr,
                start_paddr == range.start_paddr,
                end_vaddr == range.end_vaddr,
                max_block_level == policy.max_block_level,
                allow_huge == policy.allow_huge,
                (*callback_error) is None,
                page_size > 0,
                level > 1,
                level_size > 0,
                level_size as int == level_span(page_size as int, level as int),
                level_size as int % page_size as int == 0,
                start_vaddr <= vaddr,
                vaddr <= end_vaddr,
                vaddr as int - start_vaddr as int == paddr as int - start_paddr as int,
                vaddr < end_vaddr ==> vaddr % page_size == 0,
                vaddr < end_vaddr ==> vaddr as int
                    == next_leaf_vaddr_after(leaves, start_vaddr as int),
                callback_events.add(recursive_callback_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    end_vaddr as int,
                )) == recursive_callback_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                ),
                callback_events.len() == visit_results.len(),
                leaves == callback_events_leaves(callback_events, visit_results),
                leaves.add(recursive_leaf_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    end_vaddr as int,
                )) == recursive_leaf_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                ),
                callback_results_all_ok(visit_results),
                attempted_callback is None,
            decreases
                if vaddr < end_vaddr {
                    end_vaddr - vaddr
                } else {
                    0
                },
        )
    )]
    while vaddr < end_vaddr {
        let decision = decide_chunk(
            level,
            level_size,
            max_block_level,
            allow_huge,
            vaddr,
            paddr,
            end_vaddr,
        );
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_chunk_covered_props(
                level_size as int,
                vaddr as int,
                end_vaddr as int,
            );
            assert(decision.covered as int == chunk_covered(
                level_size as int,
                vaddr as int,
                end_vaddr as int,
            ));
            assert(decision.covered as int > 0);
            assert(decision.covered as int <= end_vaddr as int - vaddr as int);
            assert(decision.covered as int <= level_size as int - vaddr as int % level_size as int);
            assert(decision.huge == chunk_huge(
                level as int,
                level_size as int,
                max_block_level as int,
                allow_huge,
                vaddr as int,
                paddr as int,
                end_vaddr as int,
            ));
            assert(decision.leaf == (level == 1 || decision.huge));
            if decision.huge {
                assert(decision.covered == level_size);
                assert(vaddr % level_size == 0);
            }
        }
        if decision.leaf {
            let chunk = PlannedChunk {
                start_vaddr: vaddr,
                start_paddr: paddr,
                level_size,
                covered: decision.covered,
                huge: decision.huge,
                leaf: decision.leaf,
                table_end_vaddr: vaddr,
            };
            #[cfg(verus_only)]
            proof! {
                assert(chunk.start_vaddr as int % page_size as int == 0);
                assert(chunk.level_size as int == level_size as int);
                assert(chunk.covered as int == chunk_covered(
                    level_size as int,
                    chunk.start_vaddr as int,
                    end_vaddr as int,
                ));
                assert(chunk.huge == chunk_huge(
                    level as int,
                    level_size as int,
                    max_block_level as int,
                    allow_huge,
                    chunk.start_vaddr as int,
                    chunk.start_paddr as int,
                    end_vaddr as int,
                ));
                assert(chunk.leaf == (level == 1 || chunk.huge));
                assert(chunk.table_end_vaddr as int == chunk.start_vaddr as int);
                assert(planned_chunk_valid(
                    page_size as int,
                    level as int,
                    level_size as int,
                    max_block_level as int,
                    allow_huge,
                    end_vaddr as int,
                    chunk,
                ));
                assert(chunk.leaf);
            }
            match visitor.visit_leaf(level, chunk) {
                Ok(()) => {
                    #[cfg(verus_only)]
                    proof! {
                        let head = seq![leaf_view(level as int, chunk)];
                        let plan_next = recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int + level_size as int,
                            paddr as int + level_size as int,
                            end_vaddr as int,
                        );
                        assert(recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        ) == head.add(plan_next));
                        let event = callback_event(level as int, chunk, end_vaddr as int);
                        let callback_tail = recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int + level_size as int,
                            paddr as int + level_size as int,
                            end_vaddr as int,
                        );
                        assert(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        ) == seq![event].add(callback_tail));
                        let old_leaves = leaves;
                        let old_events = callback_events;
                        let old_visit_results = visit_results;
                        leaves = leaves.add(head);
                        callback_events = old_events.add(seq![event]);
                        visit_results = old_visit_results.add(seq![true]);
                        assert(visit_results.subrange(0, old_visit_results.len() as int)
                            == old_visit_results);
                        assert(callback_results_all_ok(visit_results));
                        vstd::seq_lib::lemma_concat_associative(
                            old_leaves,
                            head,
                            plan_next,
                        );
                        assert(leaves.add(plan_next) == recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        assert(old_events.add(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        )) == recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        vstd::seq_lib::lemma_concat_associative(
                            old_events,
                            seq![event],
                            callback_tail,
                        );
                        assert(callback_events.add(callback_tail)
                            == recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ));
                        assert(old_events.len() == old_visit_results.len());
                        assert(callback_events.len() == visit_results.len());
                        lemma_callback_events_leaves_append(
                            old_events,
                            old_visit_results,
                            seq![event],
                            seq![true],
                        );
                        assert(chunk.leaf);
                        assert(event.6);
                        lemma_callback_events_leaves_singleton(event, true);
                        assert(callback_event_leaf_view(event)
                            == leaf_view(level as int, chunk));
                        assert(callback_events_leaves(seq![event], seq![true]) == head);
                        assert(callback_events_leaves(callback_events, visit_results)
                            == leaves);
                        lemma_next_leaf_vaddr_after_append(
                            old_leaves,
                            head,
                            start_vaddr as int,
                        );
                        assert(next_leaf_vaddr_after(leaves, start_vaddr as int)
                            == vaddr as int + level_size as int);
                        if (vaddr as int) + (level_size as int) < (end_vaddr as int) {
                            assert(next_leaf_vaddr_after(leaves, start_vaddr as int)
                                == vaddr as int + level_size as int);
                        }
                    }
                }
                Err(error) => {
                    *callback_error = Some(error);
                    #[cfg(verus_only)]
                    proof! {
                        let old_events = callback_events;
                        let old_visit_results = visit_results;
                        let event = callback_event(level as int, chunk, end_vaddr as int);
                        let callback_tail = recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int + level_size as int,
                            paddr as int + level_size as int,
                            end_vaddr as int,
                        );
                        assert(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        ) == seq![event].add(callback_tail));
                        callback_events = old_events.add(seq![event]);
                        visit_results = old_visit_results.add(seq![false]);
                        attempted_callback = Some((level as int, chunk, end_vaddr as int));
                        let plan_tail = recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        );
                        assert(leaves.add(plan_tail) == recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        lemma_leaf_plan_prefix_from_append(leaves, plan_tail);
                        assert(is_leaf_plan_prefix(leaves, recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        )));
                        assert(visit_results.len() > 0);
                        assert(visit_results.subrange(0, old_visit_results.len() as int)
                            == old_visit_results);
                        assert(callback_results_all_ok(
                            visit_results.subrange(0, visit_results.len() - 1),
                        ));
                        assert(!visit_results[visit_results.len() - 1]);
                        assert(callback_results_ends_with_failure(visit_results));
                        assert((chunk.start_vaddr as int) < (end_vaddr as int));
                        assert(chunk.start_vaddr as int % page_size as int == 0);
                        assert(chunk.start_paddr as int - start_paddr as int
                            == chunk.start_vaddr as int - start_vaddr as int);
                        assert(old_events.add(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        )) == recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        vstd::seq_lib::lemma_concat_associative(
                            old_events,
                            seq![event],
                            callback_tail,
                        );
                        assert(callback_events.add(callback_tail)
                            == recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ));
                        lemma_callback_plan_prefix_from_append(
                            callback_events,
                            callback_tail,
                        );
                        assert(is_callback_plan_prefix(
                            callback_events,
                            recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ),
                        ));
                        assert(old_events.len() == old_visit_results.len());
                        assert(callback_events.len() == visit_results.len());
                        lemma_callback_events_leaves_append(
                            old_events,
                            old_visit_results,
                            seq![event],
                            seq![false],
                        );
                        lemma_callback_events_leaves_singleton(event, false);
                        assert(callback_events_leaves(
                            seq![event],
                            seq![false],
                        ) == Seq::empty());
                        assert(callback_events_leaves(
                            callback_events,
                            visit_results,
                        ) == leaves);
                        assert(vaddr as int
                            == next_leaf_vaddr_after(leaves, start_vaddr as int));
                        assert(vaddr as int <= end_vaddr as int);
                        assert(chunk.start_vaddr as int == vaddr as int);
                        assert(start_vaddr as int <= chunk.start_vaddr as int);
                        assert(callback_events.len() > 0);
                        assert(callback_event(level as int, chunk, end_vaddr as int)
                            == callback_events[callback_events.len() - 1]);
                        assert(recursive_leaf_coverage_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            LeafWalkOutcome::Callback,
                            (*callback_error) is Some,
                            leaves,
                        ));
                        assert(recursive_leaf_trace_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            LeafWalkOutcome::Callback,
                            (*callback_error) is Some,
                            leaves,
                            callback_events,
                            visit_results,
                            attempted_callback,
                        ));
                    }
                    return {
                        proof_with! {
                            leaves: Ghost(leaves),
                            callback_events: Ghost(callback_events),
                            visit_results: Ghost(visit_results),
                            attempted_callback: Ghost(attempted_callback)
                        }
                        LeafWalkResult {
                            outcome: LeafWalkOutcome::Callback,
                        }
                    };
                }
            }
            let next_vaddr = match vaddr.checked_add(level_size) {
                Some(next) => next,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(vaddr as int + level_size as int > usize::MAX as int);
                        assert(recursive_leaf_coverage_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            LeafWalkOutcome::VirtualAddressOverflow {
                                base: vaddr,
                                advance: level_size,
                            },
                            (*callback_error) is Some,
                            leaves,
                        ));
                        let tail = recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int + level_size as int,
                            paddr as int + level_size as int,
                            end_vaddr as int,
                        );
                        assert(leaves.add(tail) == recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        lemma_leaf_plan_prefix_from_append(leaves, tail);
                        let callback_tail = recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int + level_size as int,
                            paddr as int + level_size as int,
                            end_vaddr as int,
                        );
                        assert(callback_events.add(callback_tail)
                            == recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ));
                        lemma_callback_plan_prefix_from_append(
                            callback_events,
                            callback_tail,
                        );
                        assert(is_callback_plan_prefix(
                            callback_events,
                            recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ),
                        ));
                        assert(callback_events.len() == visit_results.len());
                        assert(callback_events_leaves(
                            callback_events,
                            visit_results,
                        ) == leaves);
                        assert(callback_results_all_ok(visit_results));
                        assert(attempted_callback is None);
                        assert(recursive_leaf_trace_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            LeafWalkOutcome::VirtualAddressOverflow {
                                base: vaddr,
                                advance: level_size,
                            },
                            (*callback_error) is Some,
                            leaves,
                            callback_events,
                            visit_results,
                            attempted_callback,
                        ));
                    }
                    return {
                        proof_with! {
                            leaves: Ghost(leaves),
                            callback_events: Ghost(callback_events),
                            visit_results: Ghost(visit_results),
                            attempted_callback: Ghost(attempted_callback)
                        }
                        LeafWalkResult {
                            outcome: LeafWalkOutcome::VirtualAddressOverflow {
                                base: vaddr,
                                advance: level_size,
                            },
                        }
                    };
                }
            };
            let next_paddr = match paddr.checked_add(level_size) {
                Some(next) => next,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(paddr as int + level_size as int > usize::MAX as int);
                        assert(recursive_leaf_coverage_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            LeafWalkOutcome::PhysicalAddressOverflow {
                                base: paddr,
                                advance: level_size,
                            },
                            (*callback_error) is Some,
                            leaves,
                        ));
                        let tail = recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int + level_size as int,
                            paddr as int + level_size as int,
                            end_vaddr as int,
                        );
                        assert(leaves.add(tail) == recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        lemma_leaf_plan_prefix_from_append(leaves, tail);
                        let callback_tail = recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int + level_size as int,
                            paddr as int + level_size as int,
                            end_vaddr as int,
                        );
                        assert(callback_events.add(callback_tail)
                            == recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ));
                        lemma_callback_plan_prefix_from_append(
                            callback_events,
                            callback_tail,
                        );
                        assert(is_callback_plan_prefix(
                            callback_events,
                            recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ),
                        ));
                        assert(callback_events.len() == visit_results.len());
                        assert(callback_events_leaves(
                            callback_events,
                            visit_results,
                        ) == leaves);
                        assert(callback_results_all_ok(visit_results));
                        assert(attempted_callback is None);
                        assert(recursive_leaf_trace_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            LeafWalkOutcome::PhysicalAddressOverflow {
                                base: paddr,
                                advance: level_size,
                            },
                            (*callback_error) is Some,
                            leaves,
                            callback_events,
                            visit_results,
                            attempted_callback,
                        ));
                    }
                    return {
                        proof_with! {
                            leaves: Ghost(leaves),
                            callback_events: Ghost(callback_events),
                            visit_results: Ghost(visit_results),
                            attempted_callback: Ghost(attempted_callback)
                        }
                        LeafWalkResult {
                            outcome: LeafWalkOutcome::PhysicalAddressOverflow {
                                base: paddr,
                                advance: level_size,
                            },
                        }
                    };
                }
            };
            vaddr = next_vaddr;
            paddr = next_paddr;
            #[cfg(verus_only)]
            proof! {
                let plan_next = recursive_leaf_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    end_vaddr as int,
                );
                assert(vaddr as int == chunk.start_vaddr as int + level_size as int);
                assert(paddr as int == chunk.start_paddr as int + level_size as int);
                assert(leaves.add(plan_next) == recursive_leaf_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                ));
                assert(vaddr <= end_vaddr);
                assert(start_vaddr <= vaddr);
                assert(vaddr as int - start_vaddr as int == paddr as int - start_paddr as int);
                assert(callback_events.add(recursive_callback_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    end_vaddr as int,
                )) == recursive_callback_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                ));
                assert(callback_events.len() == visit_results.len());
                assert(callback_events_leaves(callback_events, visit_results) == leaves);
                assert(callback_results_all_ok(visit_results));
                assert(attempted_callback is None);
                if vaddr < end_vaddr {
                    assert(chunk.start_vaddr as int % page_size as int == 0);
                    lemma_mod_adds(
                        chunk.start_vaddr as int,
                        level_size as int,
                        page_size as int,
                    );
                    assert(vaddr as int
                        == chunk.start_vaddr as int + level_size as int);
                    assert(vaddr % page_size == 0);
                    assert(next_leaf_vaddr_after(leaves, start_vaddr as int)
                        == vaddr as int);
                }
            }
        } else {
            let table_end_vaddr = match vaddr.checked_add(decision.covered) {
                Some(end) => end,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(vaddr as int + decision.covered as int > usize::MAX as int);
                        assert(recursive_leaf_coverage_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            LeafWalkOutcome::VirtualAddressOverflow {
                                base: vaddr,
                                advance: decision.covered,
                            },
                            (*callback_error) is Some,
                            leaves,
                        ));
                        let tail = recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        );
                        assert(leaves.add(tail) == recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        lemma_leaf_plan_prefix_from_append(leaves, tail);
                        let callback_tail = recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        );
                        assert(callback_events.add(callback_tail)
                            == recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ));
                        lemma_callback_plan_prefix_from_append(
                            callback_events,
                            callback_tail,
                        );
                        assert(is_callback_plan_prefix(
                            callback_events,
                            recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ),
                        ));
                        assert(callback_events.len() == visit_results.len());
                        assert(callback_events_leaves(
                            callback_events,
                            visit_results,
                        ) == leaves);
                        assert(callback_results_all_ok(visit_results));
                        assert(attempted_callback is None);
                        assert(recursive_leaf_trace_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            LeafWalkOutcome::VirtualAddressOverflow {
                                base: vaddr,
                                advance: decision.covered,
                            },
                            (*callback_error) is Some,
                            leaves,
                            callback_events,
                            visit_results,
                            attempted_callback,
                        ));
                    }
                    return {
                        proof_with! {
                            leaves: Ghost(leaves),
                            callback_events: Ghost(callback_events),
                            visit_results: Ghost(visit_results),
                            attempted_callback: Ghost(attempted_callback)
                        }
                        LeafWalkResult {
                            outcome: LeafWalkOutcome::VirtualAddressOverflow {
                                base: vaddr,
                                advance: decision.covered,
                            },
                        }
                    };
                }
            };
            let chunk = PlannedChunk {
                start_vaddr: vaddr,
                start_paddr: paddr,
                level_size,
                covered: decision.covered,
                huge: decision.huge,
                leaf: decision.leaf,
                table_end_vaddr,
            };
            #[cfg(verus_only)]
            proof! {
                assert(chunk.start_vaddr as int % page_size as int == 0);
                assert(chunk.level_size as int == level_size as int);
                assert(chunk.covered as int == chunk_covered(
                    level_size as int,
                    chunk.start_vaddr as int,
                    end_vaddr as int,
                ));
                assert(chunk.huge == chunk_huge(
                    level as int,
                    level_size as int,
                    max_block_level as int,
                    allow_huge,
                    chunk.start_vaddr as int,
                    chunk.start_paddr as int,
                    end_vaddr as int,
                ));
                assert(chunk.leaf == (level == 1 || chunk.huge));
                assert(chunk.table_end_vaddr as int
                    == chunk.start_vaddr as int + chunk.covered as int);
                assert(planned_chunk_valid(
                    page_size as int,
                    level as int,
                    level_size as int,
                    max_block_level as int,
                    allow_huge,
                    end_vaddr as int,
                    chunk,
                ));
                assert(!chunk.leaf);
            }
            let child = child_transition(level, vaddr, paddr, table_end_vaddr);
            let parent = match visitor.enter_table(level, chunk) {
                Ok(parent) => parent,
                Err(error) => {
                    *callback_error = Some(error);
                    #[cfg(verus_only)]
                    proof! {
                        assert(!chunk.huge);
                        assert(!chunk.leaf);
                        assert(level > 1);
                        let old_events = callback_events;
                        let old_visit_results = visit_results;
                        let event = callback_event(level as int, chunk, end_vaddr as int);
                        let child_callback_plan = recursive_callback_plan(
                            level as int - 1,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            table_end_vaddr as int,
                        );
                        let rest_callback_plan = recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            table_end_vaddr as int,
                            paddr as int + decision.covered as int,
                            end_vaddr as int,
                        );
                        assert(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        ) == (seq![event].add(child_callback_plan))
                            .add(rest_callback_plan));
                        callback_events = old_events.add(seq![event]);
                        visit_results = old_visit_results.add(seq![false]);
                        attempted_callback = Some((level as int, chunk, end_vaddr as int));
                        let plan_tail = recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        );
                        assert(leaves.add(plan_tail) == recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        lemma_leaf_plan_prefix_from_append(leaves, plan_tail);
                        assert(is_leaf_plan_prefix(leaves, recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        )));
                        assert(visit_results.len() > 0);
                        assert(visit_results.subrange(0, old_visit_results.len() as int)
                            == old_visit_results);
                        assert(callback_results_all_ok(
                            visit_results.subrange(0, visit_results.len() - 1),
                        ));
                        assert(!visit_results[visit_results.len() - 1]);
                        assert(callback_results_ends_with_failure(visit_results));
                        assert((chunk.start_vaddr as int) < (end_vaddr as int));
                        assert(chunk.start_paddr as int - start_paddr as int
                            == chunk.start_vaddr as int - start_vaddr as int);
                        assert(old_events.add(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        )) == recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        vstd::seq_lib::lemma_concat_associative(
                            seq![event],
                            child_callback_plan,
                            rest_callback_plan,
                        );
                        vstd::seq_lib::lemma_concat_associative(
                            old_events,
                            seq![event].add(child_callback_plan),
                            rest_callback_plan,
                        );
                        vstd::seq_lib::lemma_concat_associative(
                            old_events,
                            seq![event],
                            child_callback_plan.add(rest_callback_plan),
                        );
                        assert(old_events.add(
                            (seq![event].add(child_callback_plan))
                                .add(rest_callback_plan),
                        ) == recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        assert(callback_events.add(
                            child_callback_plan.add(rest_callback_plan),
                        ) == recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        lemma_callback_plan_prefix_from_append(
                            callback_events,
                            child_callback_plan.add(rest_callback_plan),
                        );
                        assert(is_callback_plan_prefix(
                            callback_events,
                            recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ),
                        ));
                        assert(old_events.len() == old_visit_results.len());
                        assert(callback_events.len() == visit_results.len());
                        lemma_callback_events_leaves_append(
                            old_events,
                            old_visit_results,
                            seq![event],
                            seq![false],
                        );
                        lemma_callback_events_leaves_singleton(event, false);
                        assert(callback_events_leaves(
                            seq![event],
                            seq![false],
                        ) == Seq::empty());
                        assert(callback_events_leaves(
                            callback_events,
                            visit_results,
                        ) == leaves);
                        assert(vaddr as int
                            == next_leaf_vaddr_after(leaves, start_vaddr as int));
                        assert(start_vaddr as int <= chunk.start_vaddr as int);
                        assert(callback_events.len() > 0);
                        assert(callback_event(level as int, chunk, end_vaddr as int)
                            == callback_events[callback_events.len() - 1]);
                        assert(recursive_leaf_coverage_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            LeafWalkOutcome::Callback,
                            (*callback_error) is Some,
                            leaves,
                        ));
                        assert(recursive_leaf_trace_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            LeafWalkOutcome::Callback,
                            (*callback_error) is Some,
                            leaves,
                            callback_events,
                            visit_results,
                            attempted_callback,
                        ));
                    }
                    return {
                        proof_with! {
                            leaves: Ghost(leaves),
                            callback_events: Ghost(callback_events),
                            visit_results: Ghost(visit_results),
                            attempted_callback: Ghost(attempted_callback)
                        }
                        LeafWalkResult {
                            outcome: LeafWalkOutcome::Callback,
                        }
                    };
                }
            };
            let child_result = for_each_recursive_leaf(
                child.level,
                page_size,
                level_bits,
                policy,
                WalkRange {
                    start_vaddr: child.start_vaddr,
                    start_paddr: child.start_paddr,
                    end_vaddr: child.end_vaddr,
                },
                callback_error,
                visitor,
            );
            visitor.leave_table(parent);
            match child_result.outcome {
                LeafWalkOutcome::Complete => {
                    #[cfg(verus_only)]
                    proof! {
                        let child_plan = recursive_leaf_plan(
                            child.level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            child.start_vaddr as int,
                            child.start_paddr as int,
                            child.end_vaddr as int,
                        );
                        assert(recursive_leaf_coverage_contract(
                            page_size as int,
                            child.level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            child.start_vaddr as int,
                            child.start_paddr as int,
                            child.end_vaddr as int,
                            LeafWalkOutcome::Complete,
                            (*callback_error) is Some,
                            child_result.leaves@,
                        ));
                        assert(recursive_leaf_trace_contract(
                            page_size as int,
                            child.level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            child.start_vaddr as int,
                            child.start_paddr as int,
                            child.end_vaddr as int,
                            LeafWalkOutcome::Complete,
                            (*callback_error) is Some,
                            child_result.leaves@,
                            child_result.callback_events@,
                            child_result.visit_results@,
                            child_result.attempted_callback@,
                        ));
                        assert(child_result.leaves@ == child_plan);
                        assert(callback_results_all_ok(child_result.visit_results@));
                        assert(child_result.attempted_callback@ is None);
                        let child_callback_plan = recursive_callback_plan(
                            child.level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            child.start_vaddr as int,
                            child.start_paddr as int,
                            child.end_vaddr as int,
                        );
                        assert(child_result.callback_events@ == child_callback_plan);
                        assert(child_result.callback_events@.len()
                            == child_result.visit_results@.len());
                        assert(child_result.leaves@ == callback_events_leaves(
                            child_result.callback_events@,
                            child_result.visit_results@,
                        ));
                        let rest_plan = recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            table_end_vaddr as int,
                            paddr as int + decision.covered as int,
                            end_vaddr as int,
                        );
                        let rest_callback_plan = recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            table_end_vaddr as int,
                            paddr as int + decision.covered as int,
                            end_vaddr as int,
                        );
                        let event = callback_event(level as int, chunk, end_vaddr as int);
                        assert(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        ) == (seq![event].add(child_callback_plan))
                            .add(rest_callback_plan));
                        assert(recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        ) == child_plan.add(rest_plan));
                        let old_leaves = leaves;
                        let old_events = callback_events;
                        let old_visit_results = visit_results;
                        leaves = old_leaves.add(child_result.leaves@);
                        callback_events = old_events.add(seq![event])
                            .add(child_result.callback_events@);
                        visit_results = old_visit_results.add(seq![true])
                            .add(child_result.visit_results@);
                        assert(callback_results_all_ok(seq![true]));
                        lemma_callback_results_all_ok_append(
                            old_visit_results,
                            seq![true],
                        );
                        lemma_callback_results_all_ok_append(
                            old_visit_results.add(seq![true]),
                            child_result.visit_results@,
                        );
                        assert(callback_results_all_ok(visit_results));
                        assert(old_visit_results.len() == old_events.len());
                        assert(visit_results.len() == callback_events.len());
                        assert(old_events.add(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        )) == recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        vstd::seq_lib::lemma_concat_associative(
                            seq![event],
                            child_callback_plan,
                            rest_callback_plan,
                        );
                        vstd::seq_lib::lemma_concat_associative(
                            old_events,
                            seq![event].add(child_callback_plan),
                            rest_callback_plan,
                        );
                        vstd::seq_lib::lemma_concat_associative(
                            old_events,
                            seq![event],
                            child_callback_plan.add(rest_callback_plan),
                        );
                        assert(callback_events.add(rest_callback_plan)
                            == recursive_callback_plan(
                                level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                start_vaddr as int,
                                start_paddr as int,
                                end_vaddr as int,
                            ));
                        assert(old_leaves == callback_events_leaves(
                            old_events,
                            old_visit_results,
                        ));
                        lemma_callback_events_leaves_append(
                            old_events,
                            old_visit_results,
                            seq![event],
                            seq![true],
                        );
                        assert(!event.6);
                        lemma_callback_events_leaves_singleton(event, true);
                        assert(callback_events_leaves(
                            seq![event],
                            seq![true],
                        ) == Seq::empty());
                        assert(callback_events_leaves(
                            old_events.add(seq![event]),
                            old_visit_results.add(seq![true]),
                        ) == old_leaves);
                        lemma_callback_events_leaves_append(
                            old_events.add(seq![event]),
                            old_visit_results.add(seq![true]),
                            child_result.callback_events@,
                            child_result.visit_results@,
                        );
                        assert(callback_events_leaves(
                            callback_events,
                            visit_results,
                        ) == leaves);
                        vstd::seq_lib::lemma_concat_associative(old_leaves, child_plan, rest_plan);
                        assert(leaves.add(rest_plan) == recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        if (table_end_vaddr as int) < (end_vaddr as int) {
                            lemma_chunk_covered_props(
                                level_size as int,
                                vaddr as int,
                                end_vaddr as int,
                            );
                            assert(decision.covered as int
                                == level_size as int - vaddr as int % level_size as int);
                            assert(table_end_vaddr as int
                                == entry_boundary(vaddr as int, level_size as int));
                            lemma_boundary_page_aligned(
                                vaddr as int,
                                level_size as int,
                                page_size as int,
                            );
                            assert(table_end_vaddr as int % page_size as int == 0);
                            lemma_align_up_page_divisible(
                                table_end_vaddr as int,
                                page_size as int,
                            );
                            assert(child.start_vaddr as int == vaddr as int);
                            assert(child.end_vaddr as int == table_end_vaddr as int);
                            assert(child.start_vaddr as int % page_size as int == 0);
                            lemma_recursive_leaf_plan_next_aligned(
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                child.level as int,
                                child.start_vaddr as int,
                                child.start_paddr as int,
                                child.end_vaddr as int,
                            );
                            assert(next_leaf_vaddr_after(
                                child_result.leaves@,
                                child.start_vaddr as int,
                            ) == table_end_vaddr as int);
                            lemma_recursive_leaf_plan_nonempty(
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                child.level as int,
                                child.start_vaddr as int,
                                child.start_paddr as int,
                                child.end_vaddr as int,
                            );
                            assert(child_result.leaves@.len() > 0);
                            lemma_next_leaf_vaddr_after_append(
                                old_leaves,
                                child_result.leaves@,
                                start_vaddr as int,
                            );
                            lemma_next_leaf_vaddr_after_nonempty_ignores_start(
                                child_result.leaves@,
                                start_vaddr as int,
                                child.start_vaddr as int,
                            );
                            assert(next_leaf_vaddr_after(
                                leaves,
                                start_vaddr as int,
                            ) == table_end_vaddr as int);
                        }
                    }
                    let next_paddr = match paddr.checked_add(decision.covered) {
                        Some(next) => next,
                        None => {
                            #[cfg(verus_only)]
                            proof! {
                                assert(paddr as int + decision.covered as int > usize::MAX as int);
                                let rest_plan = recursive_leaf_plan(
                                    level as int,
                                    page_size as int,
                                    level_bits@,
                                    max_block_level as int,
                                    allow_huge,
                                    table_end_vaddr as int,
                                    paddr as int + decision.covered as int,
                                    end_vaddr as int,
                                );
                                lemma_leaf_plan_prefix_from_append(leaves, rest_plan);
                                let rest_callback_plan = recursive_callback_plan(
                                    level as int,
                                    page_size as int,
                                    level_bits@,
                                    max_block_level as int,
                                    allow_huge,
                                    table_end_vaddr as int,
                                    paddr as int + decision.covered as int,
                                    end_vaddr as int,
                                );
                                assert(callback_events.add(rest_callback_plan)
                                    == recursive_callback_plan(
                                        level as int,
                                        page_size as int,
                                        level_bits@,
                                        max_block_level as int,
                                        allow_huge,
                                        start_vaddr as int,
                                        start_paddr as int,
                                        end_vaddr as int,
                                    ));
                                lemma_callback_plan_prefix_from_append(
                                    callback_events,
                                    rest_callback_plan,
                                );
                                assert(is_callback_plan_prefix(
                                    callback_events,
                                    recursive_callback_plan(
                                        level as int,
                                        page_size as int,
                                        level_bits@,
                                        max_block_level as int,
                                        allow_huge,
                                        start_vaddr as int,
                                        start_paddr as int,
                                        end_vaddr as int,
                                    ),
                                ));
                                assert(callback_events.len() == visit_results.len());
                                assert(callback_events_leaves(
                                    callback_events,
                                    visit_results,
                                ) == leaves);
                                assert(callback_results_all_ok(visit_results));
                                assert(attempted_callback is None);
                                assert(recursive_leaf_coverage_contract(
                                    page_size as int,
                                    level as int,
                                    level_bits@,
                                    max_block_level as int,
                                    allow_huge,
                                    start_vaddr as int,
                                    start_paddr as int,
                                    end_vaddr as int,
                                    LeafWalkOutcome::PhysicalAddressOverflow {
                                        base: paddr,
                                        advance: decision.covered,
                                    },
                                    (*callback_error) is Some,
                                    leaves,
                                ));
                                assert(recursive_leaf_trace_contract(
                                    page_size as int,
                                    level as int,
                                    level_bits@,
                                    max_block_level as int,
                                    allow_huge,
                                    start_vaddr as int,
                                    start_paddr as int,
                                    end_vaddr as int,
                                    LeafWalkOutcome::PhysicalAddressOverflow {
                                        base: paddr,
                                        advance: decision.covered,
                                    },
                                    (*callback_error) is Some,
                                    leaves,
                                    callback_events,
                                    visit_results,
                                    attempted_callback,
                                ));
                            }
                            return {
                                proof_with! {
                                    leaves: Ghost(leaves),
                                    callback_events: Ghost(callback_events),
                                    visit_results: Ghost(visit_results),
                                    attempted_callback: Ghost(attempted_callback)
                                }
                                LeafWalkResult {
                                    outcome: LeafWalkOutcome::PhysicalAddressOverflow {
                                        base: paddr,
                                        advance: decision.covered,
                                    },
                                }
                            };
                        }
                    };
                    vaddr = table_end_vaddr;
                    paddr = next_paddr;
                    #[cfg(verus_only)]
                    proof! {
                        assert(vaddr as int == chunk.start_vaddr as int + decision.covered as int);
                        assert(paddr as int == chunk.start_paddr as int + decision.covered as int);
                        let rest_plan = recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        );
                        assert(leaves.add(rest_plan) == recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        assert(callback_events.add(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        )) == recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        assert(callback_events.len() == visit_results.len());
                        assert(callback_events_leaves(callback_events, visit_results) == leaves);
                        assert(callback_results_all_ok(visit_results));
                        assert(attempted_callback is None);
                        assert(start_vaddr <= vaddr);
                        assert(vaddr <= end_vaddr);
                        assert(vaddr as int - start_vaddr as int == paddr as int - start_paddr as int);
                        if vaddr < end_vaddr {
                            assert(chunk.start_vaddr as int % page_size as int == 0);
                            lemma_chunk_covered_props(
                                level_size as int,
                                chunk.start_vaddr as int,
                                end_vaddr as int,
                            );
                            assert(decision.covered as int
                                == level_size as int - chunk.start_vaddr as int % level_size as int);
                            assert(vaddr as int
                                == entry_boundary(chunk.start_vaddr as int, level_size as int));
                            lemma_boundary_page_aligned(
                                chunk.start_vaddr as int,
                                level_size as int,
                                page_size as int,
                            );
                            assert(vaddr % page_size == 0);
                            assert(next_leaf_vaddr_after(
                                leaves,
                                start_vaddr as int,
                            ) == vaddr as int);
                        }
                    }
                }
                other => {
                    #[cfg(verus_only)]
                    proof! {
                        let child_plan = recursive_leaf_plan(
                            child.level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            child.start_vaddr as int,
                            child.start_paddr as int,
                            child.end_vaddr as int,
                        );
                        assert(recursive_leaf_coverage_contract(
                            page_size as int,
                            child.level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            child.start_vaddr as int,
                            child.start_paddr as int,
                            child.end_vaddr as int,
                            other,
                            (*callback_error) is Some,
                            child_result.leaves@,
                        ));
                        assert(recursive_leaf_trace_contract(
                            page_size as int,
                            child.level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            child.start_vaddr as int,
                            child.start_paddr as int,
                            child.end_vaddr as int,
                            other,
                            (*callback_error) is Some,
                            child_result.leaves@,
                            child_result.callback_events@,
                            child_result.visit_results@,
                            child_result.attempted_callback@,
                        ));
                        assert(is_leaf_plan_prefix(child_result.leaves@, child_plan));
                        assert(is_callback_plan_prefix(
                            child_result.callback_events@,
                            recursive_callback_plan(
                                child.level as int,
                                page_size as int,
                                level_bits@,
                                max_block_level as int,
                                allow_huge,
                                child.start_vaddr as int,
                                child.start_paddr as int,
                                child.end_vaddr as int,
                            ),
                        ));
                        assert(child_result.leaves@ == callback_events_leaves(
                            child_result.callback_events@,
                            child_result.visit_results@,
                        ));
                        assert(child_result.callback_events@.len()
                            == child_result.visit_results@.len());
                        let child_callback_plan = recursive_callback_plan(
                            child.level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            child.start_vaddr as int,
                            child.start_paddr as int,
                            child.end_vaddr as int,
                        );
                        let child_callback_tail = choose|tail: Seq<(
                            int,
                            int,
                            int,
                            int,
                            int,
                            bool,
                            bool,
                            int,
                            int,
                        )>| child_callback_plan
                            == child_result.callback_events@.add(tail);
                        let rest_callback_plan = recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            table_end_vaddr as int,
                            paddr as int + decision.covered as int,
                            end_vaddr as int,
                        );
                        let event = callback_event(level as int, chunk, end_vaddr as int);
                        assert(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        ) == (seq![event].add(child_callback_plan))
                            .add(rest_callback_plan));
                        let child_tail = choose|tail: Seq<(int, int, int, int, int, bool)>|
                            child_plan == child_result.leaves@.add(tail);
                        let rest_plan = recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            table_end_vaddr as int,
                            paddr as int + decision.covered as int,
                            end_vaddr as int,
                        );
                        assert(recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        ) == child_plan.add(rest_plan));
                        let old_leaves = leaves;
                        let old_events = callback_events;
                        let old_visit_results = visit_results;
                        leaves = old_leaves.add(child_result.leaves@);
                        callback_events = old_events.add(seq![event])
                            .add(child_result.callback_events@);
                        visit_results = old_visit_results.add(seq![true])
                            .add(child_result.visit_results@);
                        attempted_callback = child_result.attempted_callback@;
                        let full_tail = child_tail.add(rest_plan);
                        assert(old_leaves.add(recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        )) == recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        assert(child_plan == child_result.leaves@.add(child_tail));
                        vstd::seq_lib::lemma_concat_associative(old_leaves, child_plan, rest_plan);
                        vstd::seq_lib::lemma_concat_associative(
                            old_leaves,
                            child_result.leaves@,
                            child_tail,
                        );
                        vstd::seq_lib::lemma_concat_associative(
                            old_leaves.add(child_result.leaves@),
                            child_tail,
                            rest_plan,
                        );
                        assert(leaves.add(full_tail) == recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        ));
                        lemma_leaf_plan_prefix_from_append(leaves, full_tail);
                        assert(is_leaf_plan_prefix(leaves, recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        )));
                        let full_callback_plan = recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                        );
                        let callback_plan_tail = child_callback_tail.add(rest_callback_plan);
                        assert(child_callback_plan
                            == child_result.callback_events@.add(child_callback_tail));
                        vstd::seq_lib::lemma_concat_associative(
                            child_result.callback_events@,
                            child_callback_tail,
                            rest_callback_plan,
                        );
                        assert(child_callback_plan.add(rest_callback_plan)
                            == child_result.callback_events@.add(callback_plan_tail));
                        vstd::seq_lib::lemma_concat_associative(
                            seq![event],
                            child_callback_plan,
                            rest_callback_plan,
                        );
                        assert(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        ) == seq![event].add(
                            child_result.callback_events@.add(callback_plan_tail),
                        ));
                        assert(old_events.add(recursive_callback_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            vaddr as int,
                            paddr as int,
                            end_vaddr as int,
                        )) == full_callback_plan);
                        assert(full_callback_plan == old_events.add(
                            seq![event].add(
                                child_result.callback_events@.add(callback_plan_tail),
                            ),
                        ));
                        lemma_seq_concat4(
                            old_events,
                            seq![event],
                            child_result.callback_events@,
                            callback_plan_tail,
                        );
                        assert(callback_events.add(callback_plan_tail)
                            == full_callback_plan);
                        lemma_callback_plan_prefix_from_append(
                            callback_events,
                            callback_plan_tail,
                        );
                        assert(is_callback_plan_prefix(
                            callback_events,
                            full_callback_plan,
                        ));
                        assert(old_events.len() == old_visit_results.len());
                        assert(callback_events.len() == visit_results.len());
                        assert(old_leaves == callback_events_leaves(
                            old_events,
                            old_visit_results,
                        ));
                        assert(!chunk.leaf);
                        lemma_callback_events_leaves_append(
                            old_events,
                            old_visit_results,
                            seq![event],
                            seq![true],
                        );
                        assert(!event.6);
                        lemma_callback_events_leaves_singleton(event, true);
                        assert(callback_events_leaves(
                            seq![event],
                            seq![true],
                        ) == Seq::empty());
                        assert(callback_events_leaves(
                            old_events.add(seq![event]),
                            old_visit_results.add(seq![true]),
                        ) == old_leaves);
                        lemma_callback_events_leaves_append(
                            old_events.add(seq![event]),
                            old_visit_results.add(seq![true]),
                            child_result.callback_events@,
                            child_result.visit_results@,
                        );
                        assert(callback_events_leaves(
                            callback_events,
                            visit_results,
                        ) == leaves);
                        assert(callback_results_all_ok(old_visit_results));
                        assert(callback_results_all_ok(seq![true]));
                        lemma_callback_results_all_ok_append(
                            old_visit_results,
                            seq![true],
                        );
                        match other {
                            LeafWalkOutcome::Complete => {}
                            LeafWalkOutcome::Callback => {
                                assert((*callback_error) is Some);
                                assert(callback_results_ends_with_failure(
                                    child_result.visit_results@,
                                ));
                                lemma_callback_results_ends_with_failure_append(
                                    old_visit_results.add(seq![true]),
                                    child_result.visit_results@,
                                );
                                assert(callback_results_ends_with_failure(visit_results));
                                assert(attempted_callback is Some);
                                assert(child.level as int == level as int - 1);
                                assert(child_result.callback_events@.len() > 0);
                                assert(callback_events.len() > 0);
                                assert(callback_events[callback_events.len() - 1]
                                    == child_result.callback_events@[
                                        child_result.callback_events@.len() - 1
                                    ]);
                                match attempted_callback {
                                    Some((att_level, att_chunk, att_end)) => {
                                        assert(att_chunk.start_vaddr as int
                                            == next_leaf_vaddr_after(
                                                child_result.leaves@,
                                                child.start_vaddr as int,
                                            ));
                                        assert(child.start_vaddr as int
                                            <= att_chunk.start_vaddr as int);
                                        assert(start_vaddr as int
                                            <= att_chunk.start_vaddr as int);
                                        if child_result.leaves@.len() > 0 {
                                            lemma_next_leaf_vaddr_after_append(
                                                old_leaves,
                                                child_result.leaves@,
                                                start_vaddr as int,
                                            );
                                            lemma_next_leaf_vaddr_after_nonempty_ignores_start(
                                                child_result.leaves@,
                                                start_vaddr as int,
                                                child.start_vaddr as int,
                                            );
                                            assert(next_leaf_vaddr_after(
                                                leaves,
                                                start_vaddr as int,
                                            ) == att_chunk.start_vaddr as int);
                                        } else {
                                            lemma_next_leaf_vaddr_after_append(
                                                old_leaves,
                                                child_result.leaves@,
                                                start_vaddr as int,
                                            );
                                            assert(next_leaf_vaddr_after(
                                                leaves,
                                                start_vaddr as int,
                                            ) == next_leaf_vaddr_after(
                                                old_leaves,
                                                start_vaddr as int,
                                            ));
                                            assert(vaddr as int
                                                == next_leaf_vaddr_after(
                                                    old_leaves,
                                                    start_vaddr as int,
                                                ));
                                            assert(child.start_vaddr as int == vaddr as int);
                                            assert(next_leaf_vaddr_after(
                                                child_result.leaves@,
                                                child.start_vaddr as int,
                                            ) == child.start_vaddr as int);
                                            assert(att_chunk.start_vaddr as int
                                                == child.start_vaddr as int);
                                            assert(next_leaf_vaddr_after(
                                                leaves,
                                                start_vaddr as int,
                                            ) == att_chunk.start_vaddr as int);
                                        }
                                        assert(callback_event(att_level, att_chunk, att_end)
                                            == child_result.callback_events@[
                                                child_result.callback_events@.len() - 1
                                            ]);
                                        assert(callback_event(att_level, att_chunk, att_end)
                                            == callback_events[
                                                callback_events.len() - 1
                                            ]);
                                    }
                                    None => {
                                        assert(false);
                                    }
                                }
                            }
                            LeafWalkOutcome::VirtualAddressOverflow { base, advance } => {
                                assert((*callback_error) is None);
                                assert(base as int + advance as int > usize::MAX as int);
                                assert(callback_results_all_ok(child_result.visit_results@));
                                lemma_callback_results_all_ok_append(
                                    old_visit_results.add(seq![true]),
                                    child_result.visit_results@,
                                );
                                assert(callback_results_all_ok(visit_results));
                                assert(child_result.attempted_callback@ is None);
                                assert(attempted_callback is None);
                            }
                            LeafWalkOutcome::PhysicalAddressOverflow { base, advance } => {
                                assert((*callback_error) is None);
                                assert(base as int + advance as int > usize::MAX as int);
                                assert(callback_results_all_ok(child_result.visit_results@));
                                lemma_callback_results_all_ok_append(
                                    old_visit_results.add(seq![true]),
                                    child_result.visit_results@,
                                );
                                assert(callback_results_all_ok(visit_results));
                                assert(child_result.attempted_callback@ is None);
                                assert(attempted_callback is None);
                            }
                        }
                        assert(recursive_leaf_coverage_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            other,
                            (*callback_error) is Some,
                            leaves,
                        ));
                        assert(recursive_leaf_trace_contract(
                            page_size as int,
                            level as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            start_vaddr as int,
                            start_paddr as int,
                            end_vaddr as int,
                            other,
                            (*callback_error) is Some,
                            leaves,
                            callback_events,
                            visit_results,
                            attempted_callback,
                        ));
                    }
                    return {
                        proof_with! {
                            leaves: Ghost(leaves),
                            callback_events: Ghost(callback_events),
                            visit_results: Ghost(visit_results),
                            attempted_callback: Ghost(attempted_callback)
                        }
                        LeafWalkResult { outcome: other }
                    };
                }
            }
        }
    }
    #[cfg(verus_only)]
    proof! {
        assert(vaddr == end_vaddr);
        assert(recursive_leaf_plan(
            level as int,
            page_size as int,
            level_bits@,
            max_block_level as int,
            allow_huge,
            vaddr as int,
            paddr as int,
            end_vaddr as int,
        ) == Seq::empty());
        assert(leaves == recursive_leaf_plan(
            level as int,
            page_size as int,
            level_bits@,
            max_block_level as int,
            allow_huge,
            start_vaddr as int,
            start_paddr as int,
            end_vaddr as int,
        ));
        assert(recursive_callback_plan(
            level as int,
            page_size as int,
            level_bits@,
            max_block_level as int,
            allow_huge,
            vaddr as int,
            paddr as int,
            end_vaddr as int,
        ) == Seq::empty());
        assert(callback_events == recursive_callback_plan(
            level as int,
            page_size as int,
            level_bits@,
            max_block_level as int,
            allow_huge,
            start_vaddr as int,
            start_paddr as int,
            end_vaddr as int,
        ));
        assert(callback_events.len() == visit_results.len());
        assert(callback_events_leaves(callback_events, visit_results) == leaves);
        assert(callback_results_all_ok(visit_results));
        assert(attempted_callback is None);
        assert(recursive_leaf_coverage_contract(
            page_size as int,
            level as int,
            level_bits@,
            max_block_level as int,
            allow_huge,
            start_vaddr as int,
            start_paddr as int,
            end_vaddr as int,
            LeafWalkOutcome::Complete,
            (*callback_error) is Some,
            leaves,
        ));
        assert(recursive_leaf_trace_contract(
            page_size as int,
            level as int,
            level_bits@,
            max_block_level as int,
            allow_huge,
            start_vaddr as int,
            start_paddr as int,
            end_vaddr as int,
            LeafWalkOutcome::Complete,
            (*callback_error) is Some,
            leaves,
            callback_events,
            visit_results,
            attempted_callback,
        ));
    }
    {
        proof_with! {
            leaves: Ghost(leaves),
            callback_events: Ghost(callback_events),
            visit_results: Ghost(visit_results),
            attempted_callback: Ghost(attempted_callback)
        }
        LeafWalkResult {
            outcome: LeafWalkOutcome::Complete,
        }
    }
}

/// Counts one new child-table frame per descended chunk, including descendants.
#[cfg_attr(all(feature = "verus", verus_only), verifier::rlimit(50))]
#[cfg_attr(feature = "verus", verus_verify)]
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            approved_geometry(page_size as int, level_bits@),
            usize::BITS == 64,
            1 <= level && level <= level_bits@.len(),
            range.start_vaddr <= range.end_vaddr,
            range.start_vaddr % page_size == 0,
        ensures
            #[verifier::proof_note("table_frames_counts_child_edges")]
            table_frames_counts_contract(
                level as int,
                page_size as int,
                level_bits@,
                policy.max_block_level as int,
                policy.allow_huge,
                range.start_vaddr as int,
                range.start_paddr as int,
                range.end_vaddr as int,
                ret is Ok,
                if ret is Ok { ret->Ok_0 as int } else { 0int },
            ),
            table_frames_error_contract(ret),
        decreases
            level,
    )
)]
pub(crate) fn table_frames(
    level: usize,
    page_size: usize,
    level_bits: &[usize],
    policy: WalkPolicy,
    range: WalkRange,
) -> Result<usize, FrameCountError> {
    let WalkRange {
        start_vaddr,
        start_paddr,
        end_vaddr,
    } = range;
    let WalkPolicy {
        max_block_level,
        allow_huge,
    } = policy;
    #[cfg(verus_only)]
    proof_decl! {
        let ghost bits = level_bits@;
    }
    #[cfg(verus_only)]
    proof! {
        assert(start_vaddr == range.start_vaddr);
        assert(start_paddr == range.start_paddr);
        assert(end_vaddr == range.end_vaddr);
        assert(max_block_level == policy.max_block_level);
        assert(allow_huge == policy.allow_huge);
    }
    if level == 1 {
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_table_count_zero(
                level as int,
                page_size as int,
                bits,
                max_block_level as int,
                allow_huge,
                start_vaddr as int,
                start_paddr as int,
                end_vaddr as int,
            );
        }
        return Ok(0);
    }
    #[cfg(verus_only)]
    proof! {
        assert(level > 1);
        crate::verification::lemma_approved_level_span(
            page_size as int,
            bits,
            level as int,
        );
    }
    let level_size = level_size(page_size, level_bits, level);
    let mut frames = 0usize;
    let mut vaddr = start_vaddr;
    let mut paddr = start_paddr;

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            invariant
                bits == level_bits@,
                approved_geometry(page_size as int, bits),
                usize::BITS == 64,
                1 <= level && level <= bits.len(),
                start_vaddr == range.start_vaddr,
                start_paddr == range.start_paddr,
                end_vaddr == range.end_vaddr,
                max_block_level == policy.max_block_level,
                allow_huge == policy.allow_huge,
                page_size > 0,
                level > 1,
                level_size > 0,
                level_size as int == level_span(page_size as int, level as int),
                level_size as int % page_size as int == 0,
                vaddr <= end_vaddr,
                vaddr as int - start_vaddr as int == paddr as int - start_paddr as int,
                vaddr < end_vaddr ==> vaddr % page_size == 0,
                frames as int + table_count(
                    level as int,
                    page_size as int,
                    bits,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    end_vaddr as int,
                ) == table_count(
                    level as int,
                    page_size as int,
                    bits,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                ),
            decreases
                end_vaddr - vaddr,
        )
    )]
    while vaddr < end_vaddr {
        let decision = decide_chunk(
            level,
            level_size,
            max_block_level,
            allow_huge,
            vaddr,
            paddr,
            end_vaddr,
        );
        #[cfg(verus_only)]
        proof! {
            assert(level_size as int == level_span(page_size as int, level as int));
            assert(vaddr as int % page_size as int == 0);
            assert(decision.huge == chunk_huge(
                level as int,
                level_span(page_size as int, level as int),
                max_block_level as int,
                allow_huge,
                vaddr as int,
                paddr as int,
                end_vaddr as int,
            ));
            assert(decision.covered as int == chunk_covered(
                level_span(page_size as int, level as int),
                vaddr as int,
                end_vaddr as int,
            ));
            crate::verification::lemma_table_count_step(
                level as int,
                page_size as int,
                bits,
                max_block_level as int,
                allow_huge,
                vaddr as int,
                paddr as int,
                end_vaddr as int,
                decision.huge,
                decision.covered as int,
            );
            if decision.leaf {
                assert(decision.huge);
                assert(decision.covered == level_size);
                assert(chunk_huge(
                    level as int,
                    level_size as int,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    end_vaddr as int,
                ));
                assert(table_count(
                    level as int,
                    page_size as int,
                    bits,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    end_vaddr as int,
                ) == table_count(
                    level as int,
                    page_size as int,
                    bits,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int + level_size as int,
                    paddr as int + level_size as int,
                    end_vaddr as int,
                ));
            } else {
                assert(!decision.huge);
                assert(decision.covered as int == chunk_covered(
                    level_size as int,
                    vaddr as int,
                    end_vaddr as int,
                ));
                assert(table_count(
                    level as int,
                    page_size as int,
                    bits,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    end_vaddr as int,
                ) == 1 + table_count(
                    level as int - 1,
                    page_size as int,
                    bits,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    vaddr as int + decision.covered as int,
                ) + table_count(
                    level as int,
                    page_size as int,
                    bits,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int + decision.covered as int,
                    paddr as int + decision.covered as int,
                    end_vaddr as int,
                ));
            }
        }
        if decision.leaf {
            match vaddr.checked_add(level_size) {
                Some(next) => vaddr = next,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(vaddr as int + level_size as int > usize::MAX as int);
                    }
                    return Err(FrameCountError::VirtualAddress {
                        base: vaddr,
                        advance: level_size,
                    });
                }
            }
            match paddr.checked_add(level_size) {
                Some(next) => paddr = next,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(paddr as int + level_size as int > usize::MAX as int);
                    }
                    return Err(FrameCountError::PhysicalAddress {
                        base: paddr,
                        advance: level_size,
                    });
                }
            }
        } else {
            let child_end = match vaddr.checked_add(decision.covered) {
                Some(end) => end,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(vaddr as int + decision.covered as int
                            > usize::MAX as int);
                    }
                    return Err(FrameCountError::VirtualAddress {
                        base: vaddr,
                        advance: decision.covered,
                    });
                }
            };
            #[cfg(verus_only)]
            proof! {
                assert(level > 1);
                assert(level - 1 >= 1);
                assert(level - 1 <= bits.len());
                assert(level <= usize::BITS);
                assert(vaddr <= child_end);
                assert(child_end <= end_vaddr);
                assert(vaddr % page_size == 0);
            }
            let child = child_transition(level, vaddr, paddr, child_end);
            #[cfg(verus_only)]
            proof! {
                assert(child.level == level - 1);
                assert(child.start_vaddr == vaddr);
                assert(child.start_paddr == paddr);
                assert(child.end_vaddr == child_end);
            }
            let descendants = table_frames(
                child.level,
                page_size,
                level_bits,
                policy,
                WalkRange {
                    start_vaddr: child.start_vaddr,
                    start_paddr: child.start_paddr,
                    end_vaddr: child.end_vaddr,
                },
            )?;
            #[cfg(verus_only)]
            proof! {
                assert(descendants as int == table_count(
                    level as int - 1,
                    page_size as int,
                    bits,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    child_end as int,
                ));
            }
            frames = match frames.checked_add(1) {
                Some(frames) => frames,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(frames as int + 1 > usize::MAX as int);
                    }
                    return Err(FrameCountError::TooManyFrames {
                        frames,
                        additional: 1,
                    });
                }
            };
            frames = match frames.checked_add(descendants) {
                Some(frames) => frames,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(frames as int + descendants as int
                            > usize::MAX as int);
                    }
                    return Err(FrameCountError::TooManyFrames {
                        frames,
                        additional: descendants,
                    });
                }
            };
            #[cfg(verus_only)]
            proof! {
                if child_end < end_vaddr {
                    crate::verification::lemma_chunk_covered_props(
                        level_size as int,
                        vaddr as int,
                        end_vaddr as int,
                    );
                    assert(decision.covered as int
                        == level_size as int - vaddr as int % level_size as int);
                    assert(child_end as int
                        == entry_boundary(vaddr as int, level_size as int));
                    crate::verification::lemma_boundary_page_aligned(
                        vaddr as int,
                        level_size as int,
                        page_size as int,
                    );
                    assert(child_end % page_size == 0);
                }
            }
            vaddr = child_end;
            match paddr.checked_add(decision.covered) {
                Some(next) => paddr = next,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(paddr as int + decision.covered as int
                            > usize::MAX as int);
                    }
                    return Err(FrameCountError::PhysicalAddress {
                        base: paddr,
                        advance: decision.covered,
                    });
                }
            }
            #[cfg(verus_only)]
            proof! {
                assert(frames as int + table_count(
                    level as int,
                    page_size as int,
                    bits,
                    max_block_level as int,
                    allow_huge,
                    vaddr as int,
                    paddr as int,
                    end_vaddr as int,
                ) == table_count(
                    level as int,
                    page_size as int,
                    bits,
                    max_block_level as int,
                    allow_huge,
                    start_vaddr as int,
                    start_paddr as int,
                    end_vaddr as int,
                ));
            }
        }
    }
    #[cfg(verus_only)]
    proof! {
        assert(vaddr == end_vaddr);
        crate::verification::lemma_table_count_zero(
            level as int,
            page_size as int,
            bits,
            max_block_level as int,
            allow_huge,
            vaddr as int,
            paddr as int,
            end_vaddr as int,
        );
        assert(table_count(
            level as int,
            page_size as int,
            bits,
            max_block_level as int,
            allow_huge,
            vaddr as int,
            paddr as int,
            end_vaddr as int,
        ) == 0);
        assert(frames as int == table_count(
            level as int,
            page_size as int,
            bits,
            max_block_level as int,
            allow_huge,
            start_vaddr as int,
            start_paddr as int,
            end_vaddr as int,
        ));
    }
    Ok(frames)
}
