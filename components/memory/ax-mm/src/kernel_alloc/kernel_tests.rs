//! Real-kernel regression tests for `KernelVirtualAllocation` retirement.
//!
//! Invoked from the existing ArceOS `paging` kernel test entry when the
//! opt-in `fault-injection` feature is enabled.

use alloc::{format, vec::Vec};

use ax_alloc::{UsageKind, global_allocator};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};
use ax_plat::mem::phys_to_virt;

use super::{
    KernelVirtualAllocation, KernelVirtualAllocationId, KernelVirtualAllocationLayout,
    KernelVirtualQuarantineRetry, KernelVirtualReleaseError, kernel_aspace,
    retry_kernel_virtual_quarantines,
    test_support::{
        RetireFaultStage, allocation_for_bad_address_test, allocation_frame_addresses,
        arm_install_fault, arm_post_mark_observation, arm_retire_fault, assert_frames_and_patterns,
        clear_install_fault, clear_post_mark_observation, has_pending_kernel_virtual_retire,
        hold_retire_lease, inspect_allocation_state, is_va_range_occupied, is_va_reusable,
        pattern_byte, retire_stale_candidate, take_observation_result,
    },
};
use crate::{
    MmError,
    backend::{KernelVirtualAllocationState, alloc::kernel_virtual_mapped_range},
    cache::TlbShootdownError,
    paging::MappingFlags,
};

const GUARD_PAGES: usize = 1;

/// Drains the global retire queue and asserts it is empty on scope exit. The
/// queue-empty check reads global state and therefore requires the exclusive
/// test environment; see [`run_kernel_virtual_paging_tests_exclusive`].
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

/// Writes one pattern byte per backing frame through the allocation's owned
/// frame set, so the ownership precondition is enforced by the exact lookup
/// instead of a caller promise.
fn write_frame_patterns(allocation: &KernelVirtualAllocation) {
    let mut index = 0;
    let result = allocation.visit_backing_frames(|frame, _| -> Result<(), ()> {
        assert!(
            frame.as_usize().is_multiple_of(PAGE_SIZE_4K),
            "backing frame {frame:?} must be 4 KiB aligned"
        );
        // SAFETY: `visit_backing_frames` resolved `frame` from the owned
        // `KernelVirtualFrameSet` under an exact identity match and holds both
        // that owner and the address-space lock across this callback, so the
        // frame cannot be reclaimed or reused while its pattern byte is
        // written. `phys_to_virt` provides its permanent direct-map alias.
        unsafe {
            phys_to_virt(frame)
                .as_mut_ptr()
                .write_volatile(pattern_byte(index));
        }
        index += 1;
        Ok(())
    });
    assert_eq!(result, Ok(Ok(())));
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
    write_frame_patterns(&allocation);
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

fn assert_prefix_ptes_installed_suffix_uninstalled(
    usable_start: VirtAddr,
    usable_pages: usize,
    fail_after: usize,
    label: &str,
) {
    let aspace = kernel_aspace().lock();
    for index in 0..fail_after {
        assert!(
            aspace
                .translate(usable_start + index * PAGE_SIZE_4K)
                .is_ok(),
            "{label}: installed prefix page {index} must be mapped before retire"
        );
    }
    for index in fail_after..usable_pages {
        assert_eq!(
            aspace.translate(usable_start + index * PAGE_SIZE_4K),
            Err(MmError::BadAddress),
            "{label}: uninstalled suffix page {index} must remain unmapped"
        );
    }
}

/// Asserts that the global `UsageKind::TaskStack` byte counter equals
/// `expected`. Valid only under the exclusive test environment; see
/// [`run_kernel_virtual_paging_tests_exclusive`].
fn assert_task_stack_bytes(expected: usize, context: &str) {
    assert_eq!(
        global_allocator().usages().get(UsageKind::TaskStack),
        expected,
        "{context}"
    );
}

/// Runs one real retire retry pass and asserts exactly this suite's candidate
/// was reclaimed. The `attempted` counts read the global retire queue and
/// therefore require the exclusive test environment; see
/// [`run_kernel_virtual_paging_tests_exclusive`].
fn assert_retry_once_then_idle(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
    usable_pages: usize,
    reuse_slots_before_target: usize,
    baseline_bytes: usize,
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
    assert_task_stack_bytes(baseline_bytes, label);

    // Re-allocate across the returned lower slots plus `start` itself to prove
    // the retired VA gap is genuinely reusable by a fresh live mapping.
    let mut reused = Vec::with_capacity(reuse_slots_before_target + 1);
    for _ in 0..=reuse_slots_before_target {
        let (allocation, frames) = alloc_stack_with_patterns(usable_pages);
        let reused_id = allocation.id;
        let reused_range = allocation.reservation_range();
        assert_frames_and_patterns(
            reused_id,
            reused_range.start,
            reused_range.size(),
            &frames,
            KernelVirtualAllocationState::Live,
        );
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
    assert_task_stack_bytes(
        baseline_bytes,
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
    assert_task_stack_bytes(
        baseline_bytes,
        &format!("{label}: second retry must not double-free frames"),
    );
}

fn verify_post_mark_preemption_preserves_allocation(baseline_bytes: usize) {
    info!("kernel_alloc_paging: checking post-mark preemption regression");
    let (allocation, _) = alloc_stack_with_patterns(4);
    let id = allocation.id;
    let reservation = allocation.reservation_range();
    let candidate = (id, reservation.start, reservation.size());

    arm_post_mark_observation(candidate);
    assert_eq!(
        allocation.release(),
        Ok(()),
        "release must succeed while holding the retire lease"
    );

    let report = take_observation_result()
        .expect("post-mark observation must fire between mark_retiring and prepare");
    assert_eq!(
        report.attempted(),
        0,
        "concurrent background retry must observe attempted=0 while release holds lease"
    );
    assert_eq!(report.reclaimed(), 0);
    assert_eq!(report.failed(), 0);
    assert_eq!(report.first_error(), None);
    clear_post_mark_observation();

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
    assert_task_stack_bytes(baseline_bytes, "post-mark preemption release");

    let retry_after = retry_kernel_virtual_quarantines(16);
    assert_eq!(
        retry_after,
        KernelVirtualQuarantineRetry {
            attempted: 0,
            reclaimed: 0,
            first_error: None,
        }
    );
    assert_task_stack_bytes(baseline_bytes, "post-mark preemption follow-up");
}

fn verify_busy_release_drops_into_retiring(baseline_bytes: usize) {
    let (allocation, frames) = alloc_stack_with_patterns(4);
    let id = allocation.id;
    let reservation = allocation.reservation_range();

    let held_lease = hold_retire_lease();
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
    assert_frames_and_patterns(
        id,
        reservation.start,
        reservation.size(),
        &frames,
        KernelVirtualAllocationState::Retiring,
    );
    assert_task_stack_bytes(
        baseline_bytes + 4 * PAGE_SIZE_4K,
        "Busy Drop must retain backing frames",
    );

    drop(held_lease);

    assert_retry_once_then_idle(
        id,
        reservation.start,
        reservation.size(),
        4,
        0,
        baseline_bytes,
        "Busy Drop background reclamation",
    );
}

fn verify_single_fault_stage(
    stage: RetireFaultStage,
    usable_pages: usize,
    expected_error: KernelVirtualReleaseError,
    expected_state_after_failure: KernelVirtualAllocationState,
    baseline_bytes: usize,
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
    assert_frames_and_patterns(
        id,
        reservation.start,
        reservation.size(),
        &frames,
        expected_state_after_failure,
    );
    assert_task_stack_bytes(baseline_bytes + usable_pages * PAGE_SIZE_4K, label);

    assert_retry_once_then_idle(
        id,
        reservation.start,
        reservation.size(),
        usable_pages,
        0,
        baseline_bytes,
        label,
    );
}

fn verify_fault_does_not_affect_unrelated_candidate(baseline_bytes: usize) {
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
    let held = hold_retire_lease();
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
    assert_frames_and_patterns(
        second_id,
        second_range.start,
        second_range.size(),
        &second_frames,
        KernelVirtualAllocationState::Retiring,
    );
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

    assert_frames_and_patterns(
        second_id,
        second_range.start,
        second_range.size(),
        &second_frames,
        KernelVirtualAllocationState::Retiring,
    );
    assert_task_stack_bytes(
        baseline_bytes + 2 * PAGE_SIZE_4K,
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
        baseline_bytes,
        "unrelated candidate isolation recovery",
    );
}

fn verify_same_va_new_id_rejects_stale_candidate_and_preserves_bad_address(baseline_bytes: usize) {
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
        inspect_allocation_state(old_id, new_reservation.start, new_reservation.size()),
        None,
        "old id must not observe the new mapping at the same VA"
    );
    assert_eq!(
        inspect_allocation_state(new_id, new_reservation.start, new_reservation.size()),
        Some(KernelVirtualAllocationState::Live),
        "stale candidate rejection must not disturb the live allocation at the same VA"
    );
    assert_frames_and_patterns(
        new_id,
        new_reservation.start,
        new_reservation.size(),
        &new_frames,
        KernelVirtualAllocationState::Live,
    );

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
    assert_frames_and_patterns(
        new_id,
        new_reservation.start,
        new_reservation.size(),
        &new_frames,
        KernelVirtualAllocationState::Live,
    );

    // Even if `new_alloc` is already queued in `Retiring`, a stale candidate
    // carrying `old_id` at the same VA must still be rejected without removing
    // `new_alloc` once the lease is available.
    let held = hold_retire_lease();
    assert_eq!(new_alloc.release(), Err(KernelVirtualReleaseError::Busy));
    drop(held);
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
    assert_task_stack_bytes(baseline_bytes, "same VA new id boundary");
}

fn verify_partial_mapping_install_failure_is_cleanable(baseline_bytes: usize) {
    let usable_pages = 4;
    let fail_after = 2;
    let total_size = (usable_pages + GUARD_PAGES) * PAGE_SIZE_4K;

    // Prepare the allocation first so the test knows the real identity before
    // arming the install fault. This avoids predicting the VA and avoids the
    // old "global armed + first caller claims" race.
    let (token, allocation, usable_start) =
        KernelVirtualAllocation::prepare_allocation(stack_layout(usable_pages))
            .expect("prepare must succeed");
    let id = token.id;
    let reservation = token.reservation_range();
    assert_eq!(reservation.size(), total_size);

    arm_install_fault(id, fail_after);
    assert_eq!(
        super::install_kernel_virtual_pages(
            &allocation,
            usable_start,
            MappingFlags::READ | MappingFlags::WRITE
        ),
        Err(MmError::NoMemory),
        "injected partial install failure must return NoMemory"
    );
    clear_install_fault();

    // Drop of the partially constructed token queues the reservation into
    // Retiring without losing the installed prefix or leaking frames.
    drop(token);
    assert_eq!(
        inspect_allocation_state(id, reservation.start, reservation.size()),
        Some(KernelVirtualAllocationState::Retiring),
        "partial install failure must queue the reservation into Retiring"
    );
    assert!(
        is_va_range_occupied(reservation.start, reservation.size())
            && !is_va_reusable(reservation.start, reservation.size()),
        "partially installed VA range must remain reserved until retired"
    );
    assert_prefix_ptes_installed_suffix_uninstalled(
        usable_start,
        usable_pages,
        fail_after,
        "partial install",
    );
    assert_task_stack_bytes(
        baseline_bytes + usable_pages * PAGE_SIZE_4K,
        "partial install failure must keep all backing frames owned before retire",
    );

    // Drop the backend clone before retry so the frames are released when the
    // metadata owner is removed, not held alive by this test.
    drop(allocation);

    let report = retry_kernel_virtual_quarantines(16);
    assert_eq!(report.attempted(), 1);
    assert_eq!(report.reclaimed(), 1);
    assert_eq!(report.failed(), 0);
    assert_eq!(report.first_error(), None);
    assert_usable_ptes_detached(
        reservation.start,
        reservation.size(),
        "partial install retire",
    );
    assert!(
        !is_va_range_occupied(reservation.start, reservation.size())
            && is_va_reusable(reservation.start, reservation.size()),
        "partially installed VA range must return to the free gap index after retire"
    );
    assert_task_stack_bytes(
        baseline_bytes,
        "partial install failure cleanup must release every backing frame",
    );

    let second = retry_kernel_virtual_quarantines(16);
    assert_eq!(second.attempted(), 0);
    assert_eq!(second.reclaimed(), 0);
    assert_task_stack_bytes(
        baseline_bytes,
        "partial install follow-up retry must not double-free frames",
    );
}

/// Deterministic interleaving: A reserves and arms a fault at page 2, B fully
/// installs and succeeds, then only A returns `NoMemory`. A's Drop queues it
/// for reclamation while B's mapping and content stay intact.
fn verify_partial_install_fault_targets_only_armed_allocation(baseline_bytes: usize) {
    let usable_pages = 4;
    let fail_after = 2;

    // A prepares its allocation and arms the install fault for its own id.
    let (token_a, allocation_a, usable_start_a) =
        KernelVirtualAllocation::prepare_allocation(stack_layout(usable_pages))
            .expect("prepare A must succeed");
    let id_a = token_a.id;
    let reservation_a = token_a.reservation_range();
    arm_install_fault(id_a, fail_after);

    // B installs fully while A's fault is armed. B must not consume A's fault.
    let (token_b, frames_b) = alloc_stack_with_patterns(usable_pages);
    let id_b = token_b.id;
    let reservation_b = token_b.reservation_range();

    // A now attempts installation and fails at the armed page.
    assert_eq!(
        super::install_kernel_virtual_pages(
            &allocation_a,
            usable_start_a,
            MappingFlags::READ | MappingFlags::WRITE
        ),
        Err(MmError::NoMemory),
        "only allocation A must receive the injected NoMemory"
    );
    clear_install_fault();
    drop(token_a);

    // B's mapping and content must remain intact.
    assert_eq!(
        inspect_allocation_state(id_b, reservation_b.start, reservation_b.size()),
        Some(KernelVirtualAllocationState::Live),
        "allocation B must remain Live after A's install failure"
    );
    assert_frames_and_patterns(
        id_b,
        reservation_b.start,
        reservation_b.size(),
        &frames_b,
        KernelVirtualAllocationState::Live,
    );
    assert_task_stack_bytes(
        baseline_bytes + 2 * usable_pages * PAGE_SIZE_4K,
        "A install failure must not disturb B's frames",
    );

    // A is queued into Retiring and can be reclaimed.
    assert_eq!(
        inspect_allocation_state(id_a, reservation_a.start, reservation_a.size()),
        Some(KernelVirtualAllocationState::Retiring),
        "allocation A must be queued into Retiring after Drop"
    );
    drop(allocation_a);
    let report = retry_kernel_virtual_quarantines(16);
    assert_eq!(report.attempted(), 1);
    assert_eq!(report.reclaimed(), 1);
    assert_eq!(report.first_error(), None);
    assert_eq!(
        inspect_allocation_state(id_a, reservation_a.start, reservation_a.size()),
        None,
        "allocation A must be reclaimed"
    );

    // B's usable PTEs must still be mapped after A's reclaim.
    {
        let aspace = kernel_aspace().lock();
        let (usable_start_b, usable_size_b) =
            kernel_virtual_mapped_range(reservation_b.start, reservation_b.size(), GUARD_PAGES)
                .unwrap();
        let pages_b = usable_size_b / PAGE_SIZE_4K;
        for index in 0..pages_b {
            assert!(
                aspace
                    .translate(usable_start_b + index * PAGE_SIZE_4K)
                    .is_ok(),
                "B usable page {index} PTE must remain mapped after A's reclaim"
            );
        }
    }

    // Release B and verify clean state.
    assert_eq!(token_b.release(), Ok(()));
    assert_usable_ptes_detached(
        reservation_b.start,
        reservation_b.size(),
        "interleaving B release",
    );
    assert_task_stack_bytes(
        baseline_bytes,
        "interleaving test must leave no frames behind",
    );
}

/// Runs all real-kernel `KernelVirtualAllocation` retirement regressions.
///
/// The ArceOS `paging` batch guarantees exclusive test ownership: `vmap-task-stack`
/// is disabled and no concurrent user thread churn is active. Every global
/// assertion in this suite — `UsageKind::TaskStack` byte-count deltas, the
/// full-queue-empty cleanup check, and the whole-queue `attempted` counts —
/// assumes that exclusivity. Do not reuse these tests in an environment where
/// unrelated kernel virtual allocations can retire concurrently: such records
/// would be counted as failures of the running case.
fn run_kernel_virtual_paging_tests_exclusive() {
    let baseline_bytes = global_allocator().usages().get(UsageKind::TaskStack);
    let _ = retry_kernel_virtual_quarantines(usize::MAX);
    let _cleanup = TestCleanupGuard;
    info!(
        "kernel_alloc_paging: starting real kernel virtual allocation checks \
         (baseline_task_stack_bytes={:#x})",
        baseline_bytes
    );

    verify_post_mark_preemption_preserves_allocation(baseline_bytes);
    verify_busy_release_drops_into_retiring(baseline_bytes);

    verify_single_fault_stage(
        RetireFaultStage::BeforePrepareTransition,
        2,
        KernelVirtualReleaseError::Mapping(MmError::BadState(
            "injected prepare before transition failure",
        )),
        KernelVirtualAllocationState::Retiring,
        baseline_bytes,
        "prepare before transition failure",
    );
    verify_single_fault_stage(
        RetireFaultStage::AfterQuarantineDetachLeaves,
        3,
        KernelVirtualReleaseError::Mapping(MmError::BadState(
            "failed to detach kernel virtual leaves",
        )),
        KernelVirtualAllocationState::Quarantined,
        baseline_bytes,
        "post-quarantine leaf detach failure",
    );
    verify_single_fault_stage(
        RetireFaultStage::FlushTlbTimeout,
        3,
        KernelVirtualReleaseError::Tlb(TlbShootdownError::Timeout),
        KernelVirtualAllocationState::Quarantined,
        baseline_bytes,
        "TLB shootdown timeout",
    );
    verify_single_fault_stage(
        RetireFaultStage::BeforeRetireRemoval,
        2,
        KernelVirtualReleaseError::Mapping(MmError::BadState("injected retire removal failure")),
        KernelVirtualAllocationState::Quarantined,
        baseline_bytes,
        "final retire removal failure",
    );

    verify_fault_does_not_affect_unrelated_candidate(baseline_bytes);
    verify_same_va_new_id_rejects_stale_candidate_and_preserves_bad_address(baseline_bytes);
    verify_partial_mapping_install_failure_is_cleanable(baseline_bytes);
    verify_partial_install_fault_targets_only_armed_allocation(baseline_bytes);

    assert_task_stack_bytes(baseline_bytes, "kernel_alloc_paging final state");
    info!("kernel_alloc_paging: all real kernel virtual allocation checks OK");
}

/// Entry invoked by the ArceOS `paging` kernel test batch.
///
/// In the ArceOS `paging` test batch, `vmap-task-stack` is disabled and no
/// concurrent user thread churn is active, so the environment is exclusive and
/// global `UsageKind::TaskStack` byte-count assertions run to completion.
pub fn run_kernel_virtual_paging_tests() {
    run_kernel_virtual_paging_tests_exclusive();
}
