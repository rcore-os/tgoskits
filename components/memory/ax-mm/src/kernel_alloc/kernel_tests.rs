//! Real-kernel regression tests for `KernelVirtualAllocation` retirement.
//!
//! Invoked from the existing ArceOS `paging` kernel test entry when the
//! opt-in `fault-injection` feature is enabled.

use alloc::{format, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ax_alloc::{UsageKind, global_allocator};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};
use ax_plat::mem::phys_to_virt;

use super::{
    KernelVirtualAllocation, KernelVirtualAllocationId, KernelVirtualAllocationLayout,
    KernelVirtualQuarantineRetry, KernelVirtualReleaseError, kernel_aspace,
    retry_kernel_virtual_quarantines,
    test_support::{
        RetireFaultStage, allocation_for_bad_address_test, allocation_frame_addresses,
        arm_partial_install_fault_after, arm_retire_fault, has_pending_kernel_virtual_retire,
        hold_retire_lease_for_test, inspect_allocation_frames, inspect_allocation_state,
        install_after_mark_retiring_hook, is_va_range_occupied, is_va_reusable,
        probe_isolated_global_count_environment, retire_stale_candidate,
    },
};
use crate::{
    MmError,
    backend::{KernelVirtualAllocationState, alloc::kernel_virtual_mapped_range},
    cache::TlbShootdownError,
    paging::MappingFlags,
};

const GUARD_PAGES: usize = 1;
const PATTERN_BASE: u8 = 0x5a;

static HOOK_RAN: AtomicBool = AtomicBool::new(false);
static HOOK_ATTEMPTED: AtomicUsize = AtomicUsize::new(0);
static HOOK_RECLAIMED: AtomicUsize = AtomicUsize::new(0);
static HOOK_FAILED: AtomicUsize = AtomicUsize::new(0);
static HOOK_HAD_ERROR: AtomicBool = AtomicBool::new(false);

fn record_concurrent_retry_in_hook() {
    let report = retry_kernel_virtual_quarantines(16);
    HOOK_RAN.store(true, Ordering::Release);
    HOOK_ATTEMPTED.store(report.attempted(), Ordering::Release);
    HOOK_RECLAIMED.store(report.reclaimed(), Ordering::Release);
    HOOK_FAILED.store(report.failed(), Ordering::Release);
    HOOK_HAD_ERROR.store(report.first_error().is_some(), Ordering::Release);
}

struct TestCleanupGuard;

impl Drop for TestCleanupGuard {
    fn drop(&mut self) {
        let _ = retry_kernel_virtual_quarantines(usize::MAX);
        assert!(
            !has_pending_kernel_virtual_retire(),
            "kernel virtual allocation test must leave no pending retire records"
        );
    }
}

/// Records whether global `UsageKind::TaskStack` byte counters are isolated
/// from concurrent thread-stack allocation churn during this test run.
#[derive(Clone, Copy, Debug)]
struct GlobalCountIsolation {
    baseline_bytes: usize,
    isolated: bool,
}

impl GlobalCountIsolation {
    fn probe(allow_global_counts: bool) -> Self {
        if !allow_global_counts {
            return Self {
                baseline_bytes: 0,
                isolated: false,
            };
        }
        match probe_isolated_global_count_environment() {
            Some(baseline_bytes) => Self {
                baseline_bytes,
                isolated: true,
            },
            None => Self {
                baseline_bytes: 0,
                isolated: false,
            },
        }
    }

    fn current_bytes() -> usize {
        global_allocator().usages().get(UsageKind::TaskStack)
    }

    fn assert_delta(self, expected: usize, context: &str) {
        if self.isolated {
            assert_eq!(
                Self::current_bytes(),
                expected,
                "{context} (baseline={:#x})",
                self.baseline_bytes
            );
        }
    }
}

fn stack_layout(usable_pages: usize) -> KernelVirtualAllocationLayout {
    KernelVirtualAllocationLayout::new(
        usable_pages * PAGE_SIZE_4K,
        MappingFlags::READ | MappingFlags::WRITE,
        UsageKind::TaskStack,
    )
    .unwrap()
    .with_leading_guard_pages(GUARD_PAGES)
    .unwrap()
}

fn pattern_byte(index: usize) -> u8 {
    PATTERN_BASE.wrapping_add(index as u8)
}

fn write_frame_patterns(frames: &[PhysAddr]) {
    for (index, &frame) in frames.iter().enumerate() {
        assert!(
            frame.as_usize().is_multiple_of(PAGE_SIZE_4K),
            "backing frame {frame:?} must be 4 KiB aligned"
        );
        // SAFETY: the live or quarantined allocation exclusively owns `frame`
        // and `phys_to_virt` provides its permanent direct-map alias.
        unsafe {
            phys_to_virt(frame)
                .as_mut_ptr()
                .write_volatile(pattern_byte(index));
        }
    }
}

fn assert_frame_patterns_intact(frames: &[PhysAddr]) {
    for (index, &frame) in frames.iter().enumerate() {
        // SAFETY: the caller verified `inspect_allocation_frames` still owns
        // `frame`, so its physical page has not been returned to the allocator.
        let observed = unsafe { phys_to_virt(frame).as_ptr().read_volatile() };
        assert_eq!(
            observed,
            pattern_byte(index),
            "backing frame {frame:?} was modified or freed while still owned"
        );
    }
}

fn alloc_stack_with_patterns(usable_pages: usize) -> (KernelVirtualAllocation, Vec<PhysAddr>) {
    let allocation = KernelVirtualAllocation::allocate(stack_layout(usable_pages))
        .expect("real kernel virtual allocation must succeed");
    let reservation = allocation.reservation_range();
    assert_eq!(
        reservation.size(),
        (usable_pages + GUARD_PAGES) * PAGE_SIZE_4K
    );
    assert_eq!(
        allocation.usable_range().size(),
        usable_pages * PAGE_SIZE_4K
    );
    let frames = allocation_frame_addresses(&allocation);
    assert_eq!(frames.len(), usable_pages);
    for (i, frame) in frames.iter().enumerate() {
        for other in &frames[i + 1..] {
            assert_ne!(
                frame, other,
                "distinct backing pages must own distinct frames"
            );
        }
    }
    write_frame_patterns(&frames);
    (allocation, frames)
}

fn assert_usable_ptes_detached(start: VirtAddr, size: usize, label: &str) {
    let (usable_start, usable_size) =
        kernel_virtual_mapped_range(start, size, GUARD_PAGES).unwrap();
    let pages = (usable_size / PAGE_SIZE_4K).max(1);
    let aspace = kernel_aspace().lock();
    for index in 0..pages {
        assert_eq!(
            aspace.translate(usable_start + index * PAGE_SIZE_4K),
            Err(MmError::BadAddress),
            "{label}: usable page {index} PTE must be detached after retirement"
        );
    }
}

fn assert_retry_once_then_idle(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
    usable_pages: usize,
    reuse_slots_before_target: usize,
    isolation: GlobalCountIsolation,
    label: &str,
) {
    let first = retry_kernel_virtual_quarantines(16);
    assert_eq!(first.attempted(), 1, "{label}: retry must attempt once");
    assert_eq!(first.reclaimed(), 1, "{label}: retry must reclaim once");
    assert_eq!(first.failed(), 0, "{label}: retry must not fail");
    assert_eq!(
        first.first_error(),
        None,
        "{label}: retry must have no error"
    );
    assert_eq!(
        inspect_allocation_state(id, start, size),
        None,
        "{label}: retired record must disappear from KERNEL_ASPACE"
    );
    assert_usable_ptes_detached(start, size, label);
    assert!(
        !is_va_range_occupied(start, size) && is_va_reusable(start, size),
        "{label}: VA range must become reusable after retirement"
    );
    isolation.assert_delta(isolation.baseline_bytes, label);

    // Re-allocate across the returned lower slots plus `start` itself to prove
    // the retired VA gap is genuinely reusable by a fresh live mapping.
    let mut reused = Vec::with_capacity(reuse_slots_before_target + 1);
    for _ in 0..=reuse_slots_before_target {
        let (allocation, frames) = alloc_stack_with_patterns(usable_pages);
        assert_frame_patterns_intact(&frames);
        reused.push(allocation);
    }
    assert!(
        reused
            .iter()
            .any(|alloc| alloc.reservation_range().start == start),
        "{label}: fresh allocations must reuse the retired VA start {start:?}"
    );
    for allocation in reused {
        let range = allocation.reservation_range();
        assert_eq!(allocation.release(), Ok(()));
        assert_usable_ptes_detached(range.start, range.size(), &format!("{label}: reused"));
    }
    isolation.assert_delta(
        isolation.baseline_bytes,
        &format!("{label}: reused allocations release"),
    );

    let second = retry_kernel_virtual_quarantines(16);
    assert_eq!(
        second.attempted(),
        0,
        "{label}: second retry must attempt nothing"
    );
    assert_eq!(
        second.reclaimed(),
        0,
        "{label}: second retry must reclaim nothing"
    );
    assert_eq!(second.failed(), 0, "{label}: second retry must not fail");
    assert_eq!(
        second.first_error(),
        None,
        "{label}: second retry must have no error"
    );
    isolation.assert_delta(
        isolation.baseline_bytes,
        &format!("{label}: second retry must not double-free frames"),
    );
}

fn verify_post_mark_preemption_preserves_allocation(isolation: GlobalCountIsolation) {
    info!("kernel_alloc_paging: checking post-mark preemption regression");
    let (allocation, _) = alloc_stack_with_patterns(4);
    let id = allocation.id;
    let reservation = allocation.reservation_range();

    HOOK_RAN.store(false, Ordering::Release);
    HOOK_ATTEMPTED.store(usize::MAX, Ordering::Release);
    HOOK_RECLAIMED.store(usize::MAX, Ordering::Release);
    HOOK_FAILED.store(usize::MAX, Ordering::Release);
    HOOK_HAD_ERROR.store(true, Ordering::Release);

    // Preemption point sits after `mark_retiring` releases the address-space
    // lock and before `retire_one` runs `prepare`.
    let hook = install_after_mark_retiring_hook(record_concurrent_retry_in_hook);
    assert_eq!(
        allocation.release(),
        Ok(()),
        "release must succeed while holding the retire lease"
    );
    drop(hook);

    assert!(
        HOOK_RAN.load(Ordering::Acquire),
        "post-mark observation hook must run between mark_retiring and prepare"
    );
    assert_eq!(
        HOOK_ATTEMPTED.load(Ordering::Acquire),
        0,
        "concurrent background retry must observe attempted=0 while release holds lease"
    );
    assert_eq!(HOOK_RECLAIMED.load(Ordering::Acquire), 0);
    assert_eq!(HOOK_FAILED.load(Ordering::Acquire), 0);
    assert!(!HOOK_HAD_ERROR.load(Ordering::Acquire));

    assert_eq!(
        inspect_allocation_state(id, reservation.start, reservation.size()),
        None,
        "foreground release must remove the allocation from KERNEL_ASPACE"
    );
    assert_usable_ptes_detached(
        reservation.start,
        reservation.size(),
        "post-mark preemption",
    );
    assert!(!is_va_range_occupied(reservation.start, reservation.size()));
    assert!(is_va_reusable(reservation.start, reservation.size()));
    isolation.assert_delta(isolation.baseline_bytes, "post-mark preemption release");

    let retry_after = retry_kernel_virtual_quarantines(16);
    assert_eq!(
        retry_after,
        KernelVirtualQuarantineRetry {
            attempted: 0,
            reclaimed: 0,
            first_error: None,
        }
    );
    isolation.assert_delta(isolation.baseline_bytes, "post-mark preemption follow-up");
}

fn verify_busy_release_drops_into_retiring(isolation: GlobalCountIsolation) {
    let (allocation, frames) = alloc_stack_with_patterns(4);
    let id = allocation.id;
    let reservation = allocation.reservation_range();

    let held_lease = hold_retire_lease_for_test();
    assert_eq!(
        allocation.release(),
        Err(KernelVirtualReleaseError::Busy),
        "consuming release(self) must return Busy when lease is already held"
    );

    assert_eq!(
        inspect_allocation_state(id, reservation.start, reservation.size()),
        Some(KernelVirtualAllocationState::Retiring),
        "Drop after Busy must publish Retiring in KERNEL_ASPACE"
    );
    assert!(
        is_va_range_occupied(reservation.start, reservation.size())
            && !is_va_reusable(reservation.start, reservation.size()),
        "VA must stay non-reusable while queued in Retiring"
    );
    let (owned_frames, strong_refs) =
        inspect_allocation_frames(id, reservation.start, reservation.size())
            .expect("Retiring allocation must remain owned by KERNEL_ASPACE");
    assert_eq!(owned_frames, frames);
    assert!(strong_refs >= 1);
    assert_frame_patterns_intact(&frames);
    isolation.assert_delta(
        isolation.baseline_bytes + 4 * PAGE_SIZE_4K,
        "Busy Drop must retain backing frames",
    );

    held_lease.release();

    assert_retry_once_then_idle(
        id,
        reservation.start,
        reservation.size(),
        4,
        0,
        isolation,
        "Busy Drop background reclamation",
    );
}

fn verify_single_fault_stage(
    stage: RetireFaultStage,
    usable_pages: usize,
    expected_error: KernelVirtualReleaseError,
    expected_state_after_failure: KernelVirtualAllocationState,
    isolation: GlobalCountIsolation,
    label: &str,
) {
    let (allocation, frames) = alloc_stack_with_patterns(usable_pages);
    let id = allocation.id;
    let reservation = allocation.reservation_range();

    let fault = arm_retire_fault(stage, id, reservation.start, reservation.size());
    assert_eq!(
        allocation.release(),
        Err(expected_error),
        "{label}: release must return the injected stage error"
    );
    drop(fault);

    assert_eq!(
        inspect_allocation_state(id, reservation.start, reservation.size()),
        Some(expected_state_after_failure),
        "{label}: allocation must preserve exact quarantine state after failure"
    );
    assert!(
        is_va_range_occupied(reservation.start, reservation.size())
            && !is_va_reusable(reservation.start, reservation.size()),
        "{label}: VA must not become reusable during failure"
    );
    let (owned_frames, strong_refs) =
        inspect_allocation_frames(id, reservation.start, reservation.size())
            .expect("failed allocation must remain owned by KERNEL_ASPACE");
    assert_eq!(
        owned_frames, frames,
        "{label}: backing frames must remain owned while quarantined/retiring"
    );
    assert!(strong_refs >= 1);
    assert_frame_patterns_intact(&frames);
    isolation.assert_delta(
        isolation.baseline_bytes + usable_pages * PAGE_SIZE_4K,
        label,
    );

    assert_retry_once_then_idle(
        id,
        reservation.start,
        reservation.size(),
        usable_pages,
        0,
        isolation,
        label,
    );
}

fn verify_fault_does_not_affect_unrelated_candidate(isolation: GlobalCountIsolation) {
    let (first, first_frames) = alloc_stack_with_patterns(2);
    let first_id = first.id;
    let first_range = first.reservation_range();

    let (second, second_frames) = alloc_stack_with_patterns(2);
    let second_id = second.id;
    let second_range = second.reservation_range();

    // Dropping an unused scoped fault guard must clear the fault point so
    // subsequent retirement runs the normal production path cleanly.
    {
        let unused_fault = arm_retire_fault(
            RetireFaultStage::BeforePrepareTransition,
            first_id,
            first_range.start,
            first_range.size(),
        );
        drop(unused_fault);
    }

    // Queue `second` into Retiring via Busy Drop while lease is held, and arm a
    // one-shot fault strictly for `second`. Retiring `first` must succeed without
    // consuming `second`'s scoped fault.
    let held = hold_retire_lease_for_test();
    assert_eq!(second.release(), Err(KernelVirtualReleaseError::Busy));
    drop(held);

    let fault = arm_retire_fault(
        RetireFaultStage::BeforePrepareTransition,
        second_id,
        second_range.start,
        second_range.size(),
    );
    assert_eq!(first.release(), Ok(()));
    assert_eq!(
        inspect_allocation_state(first_id, first_range.start, first_range.size()),
        None
    );
    assert!(is_va_reusable(first_range.start, first_range.size()));
    assert_frame_patterns_intact(&second_frames);
    let _ = first_frames;

    // Background retry now visits `second` and hits its one-shot fault once.
    let report = retry_kernel_virtual_quarantines(16);
    assert_eq!(report.attempted(), 1);
    assert_eq!(report.reclaimed(), 0);
    assert_eq!(report.failed(), 1);
    assert_eq!(
        report.first_error(),
        Some(KernelVirtualReleaseError::Mapping(MmError::BadState(
            "injected prepare before transition failure"
        )))
    );
    drop(fault);

    assert_frame_patterns_intact(&second_frames);
    isolation.assert_delta(
        isolation.baseline_bytes + 2 * PAGE_SIZE_4K,
        "unrelated candidate isolation",
    );

    // `first` was released at a lower VA than `second`, so one lower gap sits
    // ahead of `second_range.start` in first-fit allocation order.
    assert_retry_once_then_idle(
        second_id,
        second_range.start,
        second_range.size(),
        2,
        1,
        isolation,
        "unrelated candidate isolation recovery",
    );
}

fn verify_same_va_new_id_rejects_stale_candidate_and_preserves_bad_address(
    isolation: GlobalCountIsolation,
) {
    let usable_pages = 3;
    let total_size = (usable_pages + GUARD_PAGES) * PAGE_SIZE_4K;

    let (old_alloc, _) = alloc_stack_with_patterns(usable_pages);
    let old_id = old_alloc.id;
    let old_reservation = old_alloc.reservation_range();
    assert_eq!(old_alloc.release(), Ok(()));
    assert!(is_va_reusable(
        old_reservation.start,
        old_reservation.size()
    ));

    // Reuse the exact same VA range for a brand-new allocation with a new id.
    let (new_alloc, new_frames) = alloc_stack_with_patterns(usable_pages);
    let new_id = new_alloc.id;
    let new_reservation = new_alloc.reservation_range();
    assert_ne!(new_id, old_id, "new allocation must receive a distinct id");
    assert_eq!(
        new_reservation.start, old_reservation.start,
        "retired VA start must be reused cleanly by the next identical allocation"
    );
    assert_eq!(new_reservation.size(), total_size);

    // Stale candidate with old_id at the same VA must be rejected with BadAddress
    // and must leave `new_alloc` untouched.
    assert_eq!(
        retire_stale_candidate(old_id, new_reservation.start, new_reservation.size()),
        Err(KernelVirtualReleaseError::Mapping(MmError::BadAddress)),
        "stale candidate with mismatched id at the same VA must return BadAddress"
    );
    assert_eq!(
        inspect_allocation_state(new_id, new_reservation.start, new_reservation.size()),
        Some(KernelVirtualAllocationState::Live),
        "stale candidate rejection must not disturb the live allocation at the same VA"
    );
    assert_frame_patterns_intact(&new_frames);

    // Consuming `release()` on an active token whose backing identity does not
    // exist must propagate BadAddress instead of swallowing it.
    let phantom =
        allocation_for_bad_address_test(old_id, new_reservation.start, new_reservation.size());
    info!(
        "kernel_alloc_paging: verifying release() propagates BadAddress and Drop logs the \
         original error"
    );
    assert_eq!(
        phantom.release(),
        Err(KernelVirtualReleaseError::Mapping(MmError::BadAddress)),
        "release() must not swallow MmError::BadAddress"
    );
    assert_eq!(
        inspect_allocation_state(new_id, new_reservation.start, new_reservation.size()),
        Some(KernelVirtualAllocationState::Live),
        "BadAddress on a stale token must leave the live allocation untouched"
    );
    assert_frame_patterns_intact(&new_frames);

    // Even if `new_alloc` is already queued in `Retiring`, a stale candidate
    // carrying `old_id` at the same VA must still be rejected without removing
    // `new_alloc` once the lease is available.
    let held = hold_retire_lease_for_test();
    assert_eq!(new_alloc.release(), Err(KernelVirtualReleaseError::Busy));
    held.release();
    assert_eq!(
        inspect_allocation_state(new_id, new_reservation.start, new_reservation.size()),
        Some(KernelVirtualAllocationState::Retiring),
        "Busy release must queue new_alloc into Retiring"
    );
    assert_eq!(
        retire_stale_candidate(old_id, new_reservation.start, new_reservation.size()),
        Err(KernelVirtualReleaseError::Mapping(MmError::BadAddress)),
        "stale candidate must also be rejected when the same VA is Retiring under a new id"
    );
    assert_eq!(
        inspect_allocation_state(new_id, new_reservation.start, new_reservation.size()),
        Some(KernelVirtualAllocationState::Retiring),
        "stale candidate must not remove a Retiring allocation carrying a new id"
    );

    let report = retry_kernel_virtual_quarantines(16);
    assert_eq!(report.attempted(), 1);
    assert_eq!(report.reclaimed(), 1);
    assert_eq!(report.first_error(), None);
    assert_usable_ptes_detached(
        new_reservation.start,
        new_reservation.size(),
        "same VA new id",
    );
    assert!(is_va_reusable(
        new_reservation.start,
        new_reservation.size()
    ));
    isolation.assert_delta(isolation.baseline_bytes, "same VA new id boundary");
}

fn verify_partial_mapping_install_failure_is_cleanable(isolation: GlobalCountIsolation) {
    let usable_pages = 4;
    let fail_after = 2;
    let total_size = (usable_pages + GUARD_PAGES) * PAGE_SIZE_4K;

    let expected_start = {
        let aspace = kernel_aspace().lock();
        let limit = VirtAddrRange::new(aspace.base(), aspace.end());
        aspace
            .find_free_area_aligned(aspace.base(), total_size, limit, PAGE_SIZE_4K)
            .expect("kernel address space must have room for partial-install test")
    };
    let (usable_start, _) =
        kernel_virtual_mapped_range(expected_start, total_size, GUARD_PAGES).unwrap();

    let fault = arm_partial_install_fault_after(fail_after);
    assert_eq!(
        KernelVirtualAllocation::allocate(stack_layout(usable_pages)).err(),
        Some(MmError::NoMemory),
        "injected partial install failure must return NoMemory"
    );
    drop(fault);

    // Drop of the partially constructed token must have queued the reservation
    // into Retiring without losing the installed prefix or leaking frames.
    assert!(
        is_va_range_occupied(expected_start, total_size)
            && !is_va_reusable(expected_start, total_size),
        "partially installed VA range must remain reserved until retired"
    );
    {
        let aspace = kernel_aspace().lock();
        for index in 0..fail_after {
            assert!(
                aspace
                    .translate(usable_start + index * PAGE_SIZE_4K)
                    .is_ok(),
                "installed prefix page {index} must be mapped in the live page table before retire"
            );
        }
        for index in fail_after..usable_pages {
            assert_eq!(
                aspace.translate(usable_start + index * PAGE_SIZE_4K),
                Err(MmError::BadAddress),
                "uninstalled suffix page {index} must remain unmapped"
            );
        }
    }
    isolation.assert_delta(
        isolation.baseline_bytes + usable_pages * PAGE_SIZE_4K,
        "partial install failure must keep all backing frames owned before retire",
    );

    let report = retry_kernel_virtual_quarantines(16);
    assert_eq!(report.attempted(), 1);
    assert_eq!(report.reclaimed(), 1);
    assert_eq!(report.failed(), 0);
    assert_eq!(report.first_error(), None);
    assert_usable_ptes_detached(expected_start, total_size, "partial install retire");
    assert!(
        !is_va_range_occupied(expected_start, total_size)
            && is_va_reusable(expected_start, total_size),
        "partially installed VA range must return to the free gap index after retire"
    );
    isolation.assert_delta(
        isolation.baseline_bytes,
        "partial install failure cleanup must release every backing frame",
    );

    let second = retry_kernel_virtual_quarantines(16);
    assert_eq!(second.attempted(), 0);
    assert_eq!(second.reclaimed(), 0);
    isolation.assert_delta(
        isolation.baseline_bytes,
        "partial install follow-up retry must not double-free frames",
    );
}

/// Runs all real-kernel `KernelVirtualAllocation` retirement regressions.
///
/// Global `UsageKind::TaskStack` byte-count assertions execute only when
/// `global_counts_isolated` is true and the runtime environment is verified to
/// be free of concurrent virtual-stack churn; candidate identity, VA reuse,
/// page-table detachment, and backing-frame ownership assertions always run.
fn run_kernel_virtual_paging_tests_with_isolation(global_counts_isolated: bool) {
    let _ = retry_kernel_virtual_quarantines(usize::MAX);
    let _cleanup = TestCleanupGuard;
    let isolation = GlobalCountIsolation::probe(global_counts_isolated);
    info!(
        "kernel_alloc_paging: starting real kernel virtual allocation checks \
         (isolated_global_counts={}, baseline_task_stack_bytes={:#x})",
        isolation.isolated, isolation.baseline_bytes
    );

    verify_post_mark_preemption_preserves_allocation(isolation);
    verify_busy_release_drops_into_retiring(isolation);

    verify_single_fault_stage(
        RetireFaultStage::BeforePrepareTransition,
        2,
        KernelVirtualReleaseError::Mapping(MmError::BadState(
            "injected prepare before transition failure",
        )),
        KernelVirtualAllocationState::Retiring,
        isolation,
        "prepare before transition failure",
    );
    verify_single_fault_stage(
        RetireFaultStage::AfterQuarantineDetachLeaves,
        3,
        KernelVirtualReleaseError::Mapping(MmError::BadState(
            "failed to detach kernel virtual leaves",
        )),
        KernelVirtualAllocationState::Quarantined,
        isolation,
        "post-quarantine leaf detach failure",
    );
    verify_single_fault_stage(
        RetireFaultStage::FlushTlbTimeout,
        3,
        KernelVirtualReleaseError::Tlb(TlbShootdownError::Timeout),
        KernelVirtualAllocationState::Quarantined,
        isolation,
        "TLB shootdown timeout",
    );
    verify_single_fault_stage(
        RetireFaultStage::BeforeRetireRemoval,
        2,
        KernelVirtualReleaseError::Mapping(MmError::BadState("injected retire removal failure")),
        KernelVirtualAllocationState::Quarantined,
        isolation,
        "final retire removal failure",
    );

    verify_fault_does_not_affect_unrelated_candidate(isolation);
    verify_same_va_new_id_rejects_stale_candidate_and_preserves_bad_address(isolation);
    verify_partial_mapping_install_failure_is_cleanable(isolation);

    isolation.assert_delta(isolation.baseline_bytes, "kernel_alloc_paging final state");
    info!("kernel_alloc_paging: all real kernel virtual allocation checks OK");
}

/// Entry invoked by the ArceOS `paging` kernel test batch.
///
/// In the ArceOS `paging` test batch, `vmap-task-stack` is disabled and no
/// concurrent user thread churn is active, so the environment is isolated and
/// global `UsageKind::TaskStack` byte-count assertions run to completion.
pub fn run_kernel_virtual_paging_tests() {
    run_kernel_virtual_paging_tests_with_isolation(true);
}
