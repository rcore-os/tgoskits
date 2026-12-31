//! Real-kernel regression tests for `KernelVirtualAllocation` retirement.
//!
//! Invoked from the existing ArceOS `paging` kernel test entry when the
//! opt-in `fault-injection` feature is enabled.

use alloc::vec::Vec;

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

/// Runs all real-kernel `KernelVirtualAllocation` retirement regressions.
///
/// The ArceOS `paging` batch guarantees exclusive test ownership: `vmap-task-stack`
/// is disabled and no concurrent user thread churn is active. Every global
/// assertion in this suite — `UsageKind::TaskStack` byte-count deltas, the
/// full-queue-empty cleanup check, and the whole-queue `attempted` counts —
/// assumes that exclusivity. Do not reuse these tests in an environment where
/// unrelated kernel virtual allocations can retire concurrently: such records
/// would be counted as failures of the running case.
pub fn run_kernel_virtual_paging_tests() {
    let baseline_bytes = global_allocator().usages().get(UsageKind::TaskStack);
    assert!(
        !has_pending_kernel_virtual_retire(),
        "paging suite requires an idle retire queue"
    );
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
    verify_partial_install_fault_isolation(baseline_bytes);

    assert_task_stack_bytes(baseline_bytes, "kernel_alloc_paging final state");
    assert!(
        !has_pending_kernel_virtual_retire(),
        "retire queue must be empty after paging checks"
    );
    info!("kernel_alloc_paging: all real kernel virtual allocation checks OK");
}

fn verify_post_mark_preemption_preserves_allocation(baseline_bytes: usize) {
    info!("kernel_alloc_paging: checking post-mark preemption regression");
    let allocation = KernelVirtualAllocation::allocate(stack_layout(2)).unwrap();
    let id = allocation.id;
    let reservation = allocation.reservation_range();
    let candidate = allocation.candidate();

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

    assert_retry_reclaims_candidate(
        id,
        reservation.start,
        reservation.size(),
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

    assert_retry_reclaims_candidate(
        id,
        reservation.start,
        reservation.size(),
        baseline_bytes,
        label,
    );
}

fn verify_fault_does_not_affect_unrelated_candidate(baseline_bytes: usize) {
    let first = KernelVirtualAllocation::allocate(stack_layout(2)).unwrap();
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

    assert_retry_reclaims_candidate(
        second_id,
        second_range.start,
        second_range.size(),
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

/// Deterministic interleaving: A reserves and arms a fault at page 2, B fully
/// installs and succeeds, then only A returns `NoMemory`. A's Drop queues it
/// for reclamation while B's mapping and content stay intact.
fn verify_partial_install_fault_isolation(baseline_bytes: usize) {
    let usable_pages = 4;
    let fail_after = 2;

    // A reserves first; its exact-id fault must not affect B's installation.
    let (token_a, allocation_a, usable_start_a) =
        KernelVirtualAllocation::prepare_allocation(stack_layout(usable_pages))
            .expect("prepare A must succeed");
    let id_a = token_a.id;
    let reservation_a = token_a.reservation_range();
    assert_eq!(
        reservation_a.size(),
        (usable_pages + GUARD_PAGES) * PAGE_SIZE_4K
    );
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

    assert_eq!(
        inspect_allocation_state(id_a, reservation_a.start, reservation_a.size()),
        Some(KernelVirtualAllocationState::Retiring),
        "A's failed partial install must remain queued for cleanup"
    );
    assert!(is_va_range_occupied(
        reservation_a.start,
        reservation_a.size()
    ));
    assert_prefix_ptes_installed_suffix_uninstalled(
        usable_start_a,
        usable_pages,
        fail_after,
        "partial install A",
    );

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
        "A and B own frames",
    );

    drop(allocation_a);
    assert_retry_reclaims_candidate(
        id_a,
        reservation_a.start,
        reservation_a.size(),
        baseline_bytes + usable_pages * PAGE_SIZE_4K,
        "partial install A",
    );
    {
        let aspace = kernel_aspace().lock();
        for (index, &frame) in frames_b.iter().enumerate() {
            assert_eq!(
                aspace.translate(token_b.usable_range().start + index * PAGE_SIZE_4K),
                Ok(frame),
                "reclaiming A must preserve B's mapping at page {index}"
            );
        }
    }
    assert_frames_and_patterns(
        id_b,
        reservation_b.start,
        reservation_b.size(),
        &frames_b,
        KernelVirtualAllocationState::Live,
    );
    assert_task_stack_bytes(
        baseline_bytes + usable_pages * PAGE_SIZE_4K,
        "A reclaimed, B retained",
    );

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
/// [`run_kernel_virtual_paging_tests`].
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
/// [`run_kernel_virtual_paging_tests`].
fn assert_retry_reclaims_candidate(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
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
}
