//! Host tests for cache-line-aligned invalidation splitting shared by
//! AArch64 and RISC-V T-Head.

use ax_cpu::cache::{InvalidateAction, InvalidateRegion, plan_dcache_invalidate};

#[test]
fn partial_edges_clean_invalidate_while_full_lines_invalidate() {
    use InvalidateAction::{CleanInvalidate, Invalidate};

    assert_eq!(
        plan_dcache_invalidate(0x1003, 0xC5, 64),
        [
            region(CleanInvalidate, 0x1000, 64),
            region(Invalidate, 0x1040, 0x80),
            region(CleanInvalidate, 0x10C0, 64),
        ]
    );
    assert_eq!(
        plan_dcache_invalidate(0x1020, 0x40, 64),
        [
            region(CleanInvalidate, 0x1000, 64),
            None,
            region(CleanInvalidate, 0x1040, 64),
        ]
    );
}

#[test]
fn only_first_line_unaligned_protects_only_head_line() {
    use InvalidateAction::{CleanInvalidate, Invalidate};

    assert_eq!(
        plan_dcache_invalidate(0x1003, 0xBD, 64),
        [
            region(CleanInvalidate, 0x1000, 64),
            region(Invalidate, 0x1040, 0x80),
            None,
        ]
    );
    assert_eq!(
        plan_dcache_invalidate(0x1003, 0x7D, 64),
        [
            region(CleanInvalidate, 0x1000, 64),
            region(Invalidate, 0x1040, 64),
            None,
        ]
    );
}

#[test]
fn only_last_line_unaligned_protects_only_tail_line() {
    use InvalidateAction::{CleanInvalidate, Invalidate};

    assert_eq!(
        plan_dcache_invalidate(0x1000, 0x85, 64),
        [
            None,
            region(Invalidate, 0x1000, 0x80),
            region(CleanInvalidate, 0x1080, 64),
        ]
    );
    assert_eq!(
        plan_dcache_invalidate(0x1000, 0x45, 64),
        [
            None,
            region(Invalidate, 0x1000, 64),
            region(CleanInvalidate, 0x1040, 64),
        ]
    );
}

#[test]
fn subline_range_within_single_line_clean_invalidates_once() {
    use InvalidateAction::CleanInvalidate;

    for (start, len) in [(0x1003, 4), (0x1000, 4), (0x1030, 16)] {
        assert_eq!(
            plan_dcache_invalidate(start, len, 64),
            [region(CleanInvalidate, 0x1000, 64), None, None]
        );
    }
}

#[test]
fn aligned_full_lines_only_invalidate_without_overflow() {
    use InvalidateAction::Invalidate;

    assert_eq!(plan_dcache_invalidate(0x1003, 0, 64), [None, None, None]);
    assert_eq!(
        plan_dcache_invalidate(0x1000, 64, 64),
        [None, region(Invalidate, 0x1000, 64), None]
    );
    assert_eq!(
        plan_dcache_invalidate(0x1000, 0x80, 64),
        [None, region(Invalidate, 0x1000, 0x80), None]
    );
    assert_eq!(
        plan_dcache_invalidate(usize::MAX - 63, 64, 64),
        [None, region(Invalidate, usize::MAX - 63, 64), None]
    );
}

fn region(action: InvalidateAction, start: usize, len: usize) -> Option<InvalidateRegion> {
    Some(InvalidateRegion { action, start, len })
}
