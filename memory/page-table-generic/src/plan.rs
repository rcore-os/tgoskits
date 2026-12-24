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
    align_up_page, approved_geometry, bits_sum, chunk_advance, chunk_covered,
    chunk_decision_contract, chunk_huge, chunk_next_paddr, chunk_next_vaddr, entry_boundary,
    geometry_level_span_contract, leaf_view, leaf_views, level_span,
    mapping_request_acceptance_contract, mapping_request_valid, planned_chunk_valid,
    recursive_leaf_coverage_contract, recursive_leaf_plan, rounded_page_size, table_count,
    table_frames_counts_contract, table_frames_error_contract, trace_end_paddr, trace_end_vaddr,
    trace_ordered, traced_child_ranges_compose, walk_complete_log_contract,
    walk_error_trace_contract, walk_ordered_coverage_contract, walk_outcome_is_callback,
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
}

/// Recursive leaf walker result together with the proof-only emitted leaf log.
#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) struct LeafWalkResult {
    pub outcome: LeafWalkOutcome,
    #[cfg(verus_keep_ghost_body)]
    pub leaves: Ghost<Seq<(int, int, int, int, int, bool)>>,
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
                        ));
                    }
                    return {
                        proof_with! { log: Ghost(log) }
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
            Ok(()) => {}
            Err(error) => {
                #[cfg(verus_only)]
                proof! {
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
                        && chunk.start_vaddr as int
                            == trace_end_vaddr(trace, start_vaddr as int)
                        && chunk.start_paddr as int
                            == trace_end_paddr(trace, start_paddr as int)
                        && chunk.start_paddr as int - start_paddr as int
                            == chunk.start_vaddr as int - start_vaddr as int
                    ));
                }
                *callback_error = Some(error);
                return {
                    proof_with! { log: Ghost(log) }
                    PlannedWalkResult {
                        outcome: WalkOutcome::Callback {
                            completed,
                            attempted: chunk,
                        },
                    }
                };
            }
        }
        #[cfg(verus_only)]
        proof! {
            log = log.push(chunk);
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
        completed += 1;
        #[cfg(verus_only)]
        proof! {
            assert(completed as int == log.len());
        }

        if decision.leaf {
            match vaddr.checked_add(level_size) {
                Some(next) => vaddr = next,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(vaddr as int + level_size as int > usize::MAX as int);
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
                        ));
                    }
                    return {
                        proof_with! { log: Ghost(log) }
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
                        ));
                    }
                    return {
                        proof_with! { log: Ghost(log) }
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
                        ));
                    }
                    return {
                        proof_with! { log: Ghost(log) }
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
    }
    {
        proof_with! { log: Ghost(log) }
        PlannedWalkResult {
            outcome: WalkOutcome::Complete,
        }
    }
}

/// Walks the complete recursive mapping plan and reports its leaf sequence.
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
            } else {
                match planned.outcome {
                    WalkOutcome::Complete => {}
                    WalkOutcome::Callback { .. } => {
                        assert((*callback_error) is Some);
                    }
                    WalkOutcome::VirtualAddressOverflow { base, advance, .. } => {
                        assert((*callback_error) is None);
                        assert(base as int + advance as int > usize::MAX as int);
                    }
                    WalkOutcome::PhysicalAddressOverflow { base, advance, .. } => {
                        assert((*callback_error) is None);
                        assert(base as int + advance as int > usize::MAX as int);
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
        }
        return {
            proof_with! { leaves: Ghost(level1_leaves) }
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
                vaddr <= end_vaddr,
                vaddr as int - start_vaddr as int == paddr as int - start_paddr as int,
                vaddr < end_vaddr ==> vaddr % page_size == 0,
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
            if let Err(error) = visitor.visit_leaf(level, chunk) {
                *callback_error = Some(error);
                #[cfg(verus_only)]
                proof! {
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
                }
                return {
                    proof_with! { leaves: Ghost(leaves) }
                    LeafWalkResult {
                        outcome: LeafWalkOutcome::Callback,
                    }
                };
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
                    }
                    return {
                        proof_with! { leaves: Ghost(leaves) }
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
                    }
                    return {
                        proof_with! { leaves: Ghost(leaves) }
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
                let head = seq![leaf_view(level as int, chunk)];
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
                assert(recursive_leaf_plan(
                    level as int,
                    page_size as int,
                    level_bits@,
                    max_block_level as int,
                    allow_huge,
                    chunk.start_vaddr as int,
                    chunk.start_paddr as int,
                    end_vaddr as int,
                ) == head.add(plan_next));
                let old_leaves = leaves;
                leaves = leaves.add(head);
                vstd::seq_lib::lemma_concat_associative(old_leaves, head, plan_next);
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
                assert(vaddr as int - start_vaddr as int == paddr as int - start_paddr as int);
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
                    }
                    return {
                        proof_with! { leaves: Ghost(leaves) }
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
            let child = child_transition(level, vaddr, paddr, table_end_vaddr);
            let parent = match visitor.enter_table(level, chunk) {
                Ok(parent) => parent,
                Err(error) => {
                    *callback_error = Some(error);
                    #[cfg(verus_only)]
                    proof! {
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
                    }
                    return {
                        proof_with! { leaves: Ghost(leaves) }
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
                    let next_paddr = match paddr.checked_add(decision.covered) {
                        Some(next) => next,
                        None => {
                            #[cfg(verus_only)]
                            proof! {
                                assert(paddr as int + decision.covered as int > usize::MAX as int);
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
                            }
                            return {
                                proof_with! { leaves: Ghost(leaves) }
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
                        assert(child_result.leaves@ == child_plan);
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
                        assert(vaddr as int == chunk.start_vaddr as int + decision.covered as int);
                        assert(paddr as int == chunk.start_paddr as int + decision.covered as int);
                        assert(recursive_leaf_plan(
                            level as int,
                            page_size as int,
                            level_bits@,
                            max_block_level as int,
                            allow_huge,
                            chunk.start_vaddr as int,
                            chunk.start_paddr as int,
                            end_vaddr as int,
                        ) == child_plan.add(rest_plan));
                        let old_leaves = leaves;
                        leaves = leaves.add(child_result.leaves@);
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
                        }
                    }
                }
                other => {
                    #[cfg(verus_only)]
                    proof! {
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
                    }
                    return {
                        proof_with! { leaves: Ghost(leaves) }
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
    }
    {
        proof_with! { leaves: Ghost(leaves) }
        LeafWalkResult {
            outcome: LeafWalkOutcome::Complete,
        }
    }
}

/// Counts one new child-table frame per descended chunk, including descendants.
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
