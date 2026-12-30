//! Module-private test hooks and observation helpers for kernel virtual
//! allocation retirement tests.
//!
//! Compiled only when the opt-in `fault-injection` feature is enabled. Default
//! production builds omit this module completely.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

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
// A short lock guards the target candidate and the one-shot result. The
// observation function claims the target, releases the lock, runs a real
// background retry, then records the report. No lock is held across the
// actual retirement.
// ---------------------------------------------------------------------------

static OBSERVE_TARGET: RawSpinLock<Option<KernelVirtualRetireCandidate>> = RawSpinLock::new(None);
static OBSERVE_RESULT: RawSpinLock<Option<KernelVirtualQuarantineRetry>> = RawSpinLock::new(None);

/// Arms the post-mark observation for exactly one candidate. The observation
/// fires once when [`run_after_mark_retiring_hook`] is called with a matching
/// candidate after `mark_retiring` releases the address-space lock.
pub(super) fn arm_post_mark_observation(candidate: KernelVirtualRetireCandidate) {
    *OBSERVE_TARGET.lock() = Some(candidate);
}

/// Clears any armed post-mark observation without consuming it.
pub(super) fn clear_post_mark_observation() {
    *OBSERVE_TARGET.lock() = None;
}

/// Called from `release()` after `mark_retiring` unlocks and before
/// `retire_one`. If `candidate` matches the armed target, claims it (one-shot),
/// runs `retry_kernel_virtual_quarantines(16)` outside the observation lock,
/// and records the resulting report.
pub(super) fn run_after_mark_retiring_hook(candidate: KernelVirtualRetireCandidate) {
    let claimed = {
        let mut target = OBSERVE_TARGET.lock();
        if *target == Some(candidate) {
            *target = None;
            true
        } else {
            false
        }
    };
    if claimed {
        let report = retry_kernel_virtual_quarantines(16);
        *OBSERVE_RESULT.lock() = Some(report);
    }
}

/// Takes the recorded observation result, if any.
pub(super) fn take_observation_result() -> Option<KernelVirtualQuarantineRetry> {
    OBSERVE_RESULT.lock().take()
}

// ---------------------------------------------------------------------------
// Retire fault injection (one-shot, exact candidate match)
// ---------------------------------------------------------------------------

static FAULT_STAGE: AtomicU8 = AtomicU8::new(0);
static FAULT_TARGET_ID: AtomicU64 = AtomicU64::new(0);
static FAULT_TARGET_START: AtomicUsize = AtomicUsize::new(0);
static FAULT_TARGET_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Stage at which a scoped one-shot fault is injected into a target candidate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum RetireFaultStage {
    /// Fails `prepare_kernel_virtual_release` before `Retiring -> Quarantined`.
    BeforePrepareTransition = 1,
    /// Fails leaf detachment after `Retiring -> Quarantined` has committed.
    AfterQuarantineDetachLeaves = 2,
    /// Returns `TlbShootdownError::Timeout` after leaf detachment completes.
    FlushTlbTimeout     = 3,
    /// Fails `retire_kernel_virtual_allocation` after TLB acknowledgement.
    BeforeRetireRemoval = 4,
}

/// Scoped one-shot fault restricted to a single candidate `(id, start, size)`.
pub(super) struct ScopedRetireFault {
    _private: (),
}

/// Arms a one-shot failure for `stage` on the exact target candidate only.
pub(super) fn arm_retire_fault(
    stage: RetireFaultStage,
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> ScopedRetireFault {
    FAULT_TARGET_ID
        .compare_exchange(
            0,
            id.as_u64()
                .checked_add(1)
                .expect("kernel virtual allocation id overflow"),
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .expect("another retire fault is already armed");
    FAULT_TARGET_START.store(start.as_usize(), Ordering::Release);
    FAULT_TARGET_SIZE.store(size, Ordering::Release);
    FAULT_STAGE
        .compare_exchange(0, stage as u8, Ordering::AcqRel, Ordering::Acquire)
        .expect("another retire fault stage is already armed");
    ScopedRetireFault { _private: () }
}

impl Drop for ScopedRetireFault {
    fn drop(&mut self) {
        FAULT_STAGE.store(0, Ordering::Release);
        FAULT_TARGET_SIZE.store(0, Ordering::Release);
        FAULT_TARGET_START.store(0, Ordering::Release);
        FAULT_TARGET_ID.store(0, Ordering::Release);
    }
}

fn consume_fault(
    expected: RetireFaultStage,
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> bool {
    if FAULT_STAGE.load(Ordering::Acquire) != expected as u8 {
        return false;
    }
    if FAULT_TARGET_ID.load(Ordering::Acquire)
        != id
            .as_u64()
            .checked_add(1)
            .expect("kernel virtual allocation id overflow")
        || FAULT_TARGET_START.load(Ordering::Acquire) != start.as_usize()
        || FAULT_TARGET_SIZE.load(Ordering::Acquire) != size
    {
        return false;
    }
    FAULT_STAGE
        .compare_exchange(expected as u8, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

pub(crate) fn should_fail_stage(
    stage: RetireFaultStage,
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> bool {
    consume_fault(stage, id, start, size)
}

pub(super) fn check_tlb_fault(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> Result<(), KernelVirtualReleaseError> {
    if consume_fault(RetireFaultStage::FlushTlbTimeout, id, start, size) {
        return Err(KernelVirtualReleaseError::Tlb(TlbShootdownError::Timeout));
    }
    Ok(())
}

pub(super) fn check_retire_removal_fault(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> Result<(), KernelVirtualReleaseError> {
    if consume_fault(RetireFaultStage::BeforeRetireRemoval, id, start, size) {
        return Err(KernelVirtualReleaseError::Mapping(MmError::BadState(
            "injected retire removal failure",
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Install fault injection (ID-targeted, one-shot)
//
// The test arms the fault only after it knows the actual allocation identity
// (obtained from `prepare_allocation`), so no unrelated allocation can consume
// the fault.
// ---------------------------------------------------------------------------

static INSTALL_FAULT_TARGET: RawSpinLock<Option<(KernelVirtualAllocationId, usize)>> =
    RawSpinLock::new(None);

/// Arms a one-shot page-installation failure at `fail_at` for the allocation
/// identified by `id`. Rejects double arming so a forgotten `clear_install_fault`
/// cannot silently retarget an earlier fault.
pub(super) fn arm_install_fault(id: KernelVirtualAllocationId, fail_at: usize) {
    let mut target = INSTALL_FAULT_TARGET.lock();
    assert!(target.is_none(), "another install fault is already armed");
    *target = Some((id, fail_at));
}

/// Clears any armed install fault without consuming it.
pub(super) fn clear_install_fault() {
    *INSTALL_FAULT_TARGET.lock() = None;
}

pub(super) fn should_fail_install_page(id: KernelVirtualAllocationId, index: usize) -> bool {
    let mut target = INSTALL_FAULT_TARGET.lock();
    if let Some((target_id, fail_at)) = *target
        && target_id == id
        && fail_at == index
    {
        *target = None;
        return true;
    }
    false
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
