//! Module-private test hooks and observation helpers for kernel virtual
//! allocation retirement tests.
//!
//! Compiled only when the opt-in `fault-injection` feature is enabled. Default
//! production builds omit this module completely.

use alloc::vec::Vec;

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};
use ax_plat::mem::phys_to_virt;
use ax_sync::RawSpinLock;

use super::*;
use crate::backend::KernelVirtualAllocationState;

const PATTERN_BASE: u8 = 0x5a;

/// Returns the expected pattern byte for backing frame `index`.
pub(super) fn pattern_byte(index: usize) -> u8 {
    PATTERN_BASE.wrapping_add(index as u8)
}

// ---------------------------------------------------------------------------
// Post-mark observation
//
// One short state lock protects the post-mark observation. The hook transitions
// Armed -> Running, releases the lock for a real background retry, then records
// Done. The synchronous observer's guard returns the state to Idle on drop.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum PostMarkObservation {
    Idle,
    Armed(KernelVirtualRetireCandidate),
    Running,
    Done(KernelVirtualQuarantineRetry),
}

static POST_MARK_OBSERVATION: RawSpinLock<PostMarkObservation> =
    RawSpinLock::new(PostMarkObservation::Idle);

struct PostMarkObservationGuard;

impl Drop for PostMarkObservationGuard {
    fn drop(&mut self) {
        *POST_MARK_OBSERVATION.lock() = PostMarkObservation::Idle;
    }
}

/// Runs `release` while observing one matching post-mark retry, then returns its report.
pub(super) fn observe_release(
    allocation: KernelVirtualAllocation,
) -> (
    Result<(), KernelVirtualReleaseError>,
    Option<KernelVirtualQuarantineRetry>,
) {
    let candidate = allocation.candidate();
    {
        let mut state = POST_MARK_OBSERVATION.lock();
        assert!(matches!(*state, PostMarkObservation::Idle));
        *state = PostMarkObservation::Armed(candidate);
    }
    let _guard = PostMarkObservationGuard;
    let release = allocation.release();
    let report = match *POST_MARK_OBSERVATION.lock() {
        PostMarkObservation::Done(report) => Some(report),
        _ => None,
    };
    (release, report)
}

/// Only the observed token triggers a retry after publication. Neither the
/// address-space lock nor the observation lock may span the retry.
pub(super) fn run_after_mark_retiring_hook(candidate: KernelVirtualRetireCandidate) {
    {
        let mut state = POST_MARK_OBSERVATION.lock();
        if !matches!(*state, PostMarkObservation::Armed(target) if target == candidate) {
            return;
        }
        *state = PostMarkObservation::Running;
    }
    let report = retry_kernel_virtual_quarantines(16);
    *POST_MARK_OBSERVATION.lock() = PostMarkObservation::Done(report);
}

// ---------------------------------------------------------------------------
// Retire fault injection (one-shot, exact candidate match)
// ---------------------------------------------------------------------------

static RETIRE_FAULT: RawSpinLock<OneShot<(RetireFaultStage, KernelVirtualRetireCandidate)>> =
    RawSpinLock::new(OneShot::Idle);

/// Stage at which a scoped one-shot fault is injected into a target candidate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RetireFaultStage {
    /// Fails `prepare_kernel_virtual_release` before `Retiring -> Quarantined`.
    BeforePrepareTransition,
    /// Fails leaf detachment after `Retiring -> Quarantined` has committed.
    AfterQuarantineDetachLeaves,
    /// Returns `TlbShootdownError::Timeout` after leaf detachment completes.
    FlushTlbTimeout,
    /// Fails `retire_kernel_virtual_allocation` after TLB acknowledgement.
    BeforeRetireRemoval,
}

/// Arms a one-shot failure for `stage` on the exact target candidate only.
pub(super) fn arm_retire_fault(
    stage: RetireFaultStage,
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> impl Drop {
    arm_one_shot(&RETIRE_FAULT, (stage, (id, start, size)))
}

pub(super) fn check_tlb_fault(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> Result<(), KernelVirtualReleaseError> {
    if should_fail_stage(RetireFaultStage::FlushTlbTimeout, id, start, size) {
        return Err(KernelVirtualReleaseError::Tlb(TlbShootdownError::Timeout));
    }
    Ok(())
}

pub(super) fn check_retire_removal_fault(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> Result<(), KernelVirtualReleaseError> {
    if should_fail_stage(RetireFaultStage::BeforeRetireRemoval, id, start, size) {
        return Err(KernelVirtualReleaseError::Mapping(MmError::BadState(
            "injected retire removal failure",
        )));
    }
    Ok(())
}

pub(crate) fn should_fail_stage(
    expected: RetireFaultStage,
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> bool {
    consume_one_shot(&RETIRE_FAULT, (expected, (id, start, size)))
}

// ---------------------------------------------------------------------------
// Install fault injection (ID-targeted, one-shot)
//
// The test arms the fault only after it knows the actual allocation identity
// (obtained from `prepare_allocation`), so no unrelated allocation can consume
// the fault.
// ---------------------------------------------------------------------------

static INSTALL_FAULT_TARGET: RawSpinLock<OneShot<(KernelVirtualAllocationId, usize)>> =
    RawSpinLock::new(OneShot::Idle);

/// Arms a one-shot page-installation failure at `fail_at` for the allocation
/// identified by `id`. The slot stays unavailable until the returned guard drops,
/// even after the one-shot fault has been consumed.
pub(super) fn arm_install_fault(id: KernelVirtualAllocationId, fail_at: usize) -> impl Drop {
    arm_one_shot(&INSTALL_FAULT_TARGET, (id, fail_at))
}

pub(super) fn should_fail_install_page(id: KernelVirtualAllocationId, index: usize) -> bool {
    consume_one_shot(&INSTALL_FAULT_TARGET, (id, index))
}

// A consumed fault stays reserved until its guard drops. Only that guard
// can return the slot to Idle, so it cannot clear a later registration.
#[derive(PartialEq)]
enum OneShot<T> {
    Idle,
    Armed(T),
    Consumed,
}

struct ScopedOneShot<T: 'static>(&'static RawSpinLock<OneShot<T>>);

fn arm_one_shot<T>(slot: &'static RawSpinLock<OneShot<T>>, target: T) -> ScopedOneShot<T> {
    let mut state = slot.lock();
    assert!(
        matches!(*state, OneShot::Idle),
        "another one-shot hook is active"
    );
    *state = OneShot::Armed(target);
    ScopedOneShot(slot)
}

fn consume_one_shot<T: PartialEq>(slot: &RawSpinLock<OneShot<T>>, target: T) -> bool {
    let mut state = slot.lock();
    if *state != OneShot::Armed(target) {
        return false;
    }
    *state = OneShot::Consumed;
    true
}

impl<T> Drop for ScopedOneShot<T> {
    fn drop(&mut self) {
        *self.0.lock() = OneShot::Idle;
    }
}

// ---------------------------------------------------------------------------
// Lease helper
// ---------------------------------------------------------------------------

/// Acquires the global retire lease for a test scope. Releases on drop.
pub(super) fn hold_retire_lease() -> KernelVirtualRetireLease {
    KernelVirtualRetireLease::try_acquire()
        .expect("kernel virtual retire lease must be free before test acquisition")
}

// ---------------------------------------------------------------------------
// Frame ownership and pattern check
// ---------------------------------------------------------------------------

/// Asserts that `(id, start, size)` remains owned by `KERNEL_ASPACE` with the
/// expected state and frame addresses, and that every frame's pattern byte is
/// intact. The backend clone is held for the duration of the check so the
/// frames cannot be reclaimed mid-read; it is dropped before returning.
pub(super) fn assert_frames_and_patterns(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
    expected_frames: &[PhysAddr],
    expected_state: KernelVirtualAllocationState,
) {
    let backend = {
        let aspace = kernel_aspace().lock();
        aspace
            .exact_kernel_virtual_allocation(id, start, size)
            .expect("allocation must remain owned by KERNEL_ASPACE")
    };
    assert_eq!(backend.state(), expected_state);
    assert_eq!(backend.frame_count(), expected_frames.len());
    for (index, &expected) in expected_frames.iter().enumerate() {
        let actual = backend.expected_frame(index).expect("frame must exist");
        assert_eq!(
            actual, expected,
            "frame {index} must match expected address"
        );
        // SAFETY: `backend` holds the `Arc<KernelVirtualFrameSet>` so the
        // frame is still owned and cannot be returned to the allocator while
        // this check runs.
        let observed = unsafe { phys_to_virt(actual).as_ptr().read_volatile() };
        assert_eq!(
            observed,
            pattern_byte(index),
            "frame {index} pattern must be intact"
        );
    }
}

// ---------------------------------------------------------------------------
// Other helpers
// ---------------------------------------------------------------------------

/// Returns the physical frame addresses backing `allocation`.
pub(super) fn allocation_frame_addresses(allocation: &KernelVirtualAllocation) -> Vec<PhysAddr> {
    let mut frames = Vec::with_capacity(allocation.usable.size() / PAGE_SIZE_4K);
    let result = allocation.visit_backing_frames(|frame, _| -> Result<(), ()> {
        frames.push(frame);
        Ok(())
    });
    assert_eq!(result, Ok(Ok(())));
    frames
}

/// Returns the current metadata state of `(id, start, size)` in `KERNEL_ASPACE`,
/// or `None` if no matching allocation exists.
pub(super) fn inspect_allocation_state(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> Option<KernelVirtualAllocationState> {
    let aspace = kernel_aspace().lock();
    aspace
        .exact_kernel_virtual_allocation(id, start, size)
        .ok()
        .map(|backend| backend.state())
}

/// Returns whether `start..start+size` can immediately satisfy a fresh
/// page-aligned kernel VA allocation.
pub(super) fn is_va_reusable(start: VirtAddr, size: usize) -> bool {
    let aspace = kernel_aspace().lock();
    let limit = VirtAddrRange::new(aspace.base(), aspace.end());
    aspace.find_free_area_aligned(start, size, limit, PAGE_SIZE_4K) == Some(start)
}

/// Returns whether any area in `KERNEL_ASPACE` overlaps `start..start+size`.
pub(super) fn is_va_range_occupied(start: VirtAddr, size: usize) -> bool {
    kernel_aspace().lock().test_va_range_occupied(start, size)
}

/// Returns whether `KERNEL_ASPACE` currently contains any pending retiring or
/// quarantined kernel virtual allocation.
pub(super) fn has_pending_kernel_virtual_retire() -> bool {
    kernel_aspace()
        .lock()
        .next_kernel_virtual_retire_after(None)
        .is_some()
}

/// Retires a caller-supplied candidate tuple through the real `retire_one`
/// path to verify exact `(id, start, size)` rejection without mutating a
/// different live allocation at the same VA.
pub(super) fn retire_stale_candidate(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> Result<(), KernelVirtualReleaseError> {
    let lease = KernelVirtualRetireLease::try_acquire().ok_or(KernelVirtualReleaseError::Busy)?;
    retire_one(&lease, (id, start, size))
}

/// Constructs a test token carrying `id` over `start..start+size` without
/// touching `KERNEL_ASPACE`, so tests can verify that `release()` propagates
/// `MmError::BadAddress` instead of swallowing it.
pub(super) fn allocation_for_bad_address_test(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> KernelVirtualAllocation {
    KernelVirtualAllocation {
        id,
        reservation: VirtAddrRange::from_start_size(start, size),
        usable: VirtAddrRange::from_start_size(start, size),
        active: true,
    }
}
