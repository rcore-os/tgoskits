//! Module-private test hooks and observation helpers for kernel virtual
//! allocation retirement tests.
//!
//! Compiled only when the opt-in `fault-injection` feature is enabled. Default
//! production builds omit this module completely.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};

use super::*;
use crate::backend::KernelVirtualAllocationState;

static AFTER_MARK_RETIRING_HOOK: AtomicUsize = AtomicUsize::new(0);
static FAULT_STAGE: AtomicU8 = AtomicU8::new(0);
static FAULT_TARGET_ID: AtomicU64 = AtomicU64::new(0);
static FAULT_TARGET_START: AtomicUsize = AtomicUsize::new(0);
static FAULT_TARGET_SIZE: AtomicUsize = AtomicUsize::new(0);
static INSTALL_FAULT_ARMED: AtomicU8 = AtomicU8::new(0);
static INSTALL_FAULT_TARGET_ID: AtomicU64 = AtomicU64::new(0);
static INSTALL_FAIL_AT_INDEX: AtomicUsize = AtomicUsize::new(0);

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

/// Scoped hook invoked after `mark_retiring` releases the address-space lock
/// and before `retire_one` runs `prepare`.
pub(super) struct ScopedAfterMarkRetiringHook {
    _private: (),
}

/// Registers one post-mark observation hook until the returned guard drops.
pub(super) fn install_after_mark_retiring_hook(hook: fn()) -> ScopedAfterMarkRetiringHook {
    let addr = hook as usize;
    assert_ne!(addr, 0, "post-mark hook pointer must be non-zero");
    AFTER_MARK_RETIRING_HOOK
        .compare_exchange(0, addr, Ordering::AcqRel, Ordering::Acquire)
        .expect("a post-mark hook is already active");
    ScopedAfterMarkRetiringHook { _private: () }
}

impl Drop for ScopedAfterMarkRetiringHook {
    fn drop(&mut self) {
        AFTER_MARK_RETIRING_HOOK.store(0, Ordering::Release);
    }
}

pub(super) fn run_after_mark_retiring_hook() {
    let addr = AFTER_MARK_RETIRING_HOOK.load(Ordering::Acquire);
    if addr != 0 {
        // SAFETY: `install_after_mark_retiring_hook` only stores a valid
        // `fn()` address and `ScopedAfterMarkRetiringHook::drop` clears it.
        let hook = unsafe { core::mem::transmute::<usize, fn()>(addr) };
        hook();
    }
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

/// Scoped one-shot fault that fails page installation after `fail_after`
/// pages have been installed for the next entering allocation.
pub(super) struct ScopedPartialInstallFault {
    _private: (),
}

/// Arms a one-shot page-installation failure after `fail_after` installed pages.
pub(super) fn arm_partial_install_fault_after(fail_after: usize) -> ScopedPartialInstallFault {
    INSTALL_FAULT_ARMED
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .expect("another partial install fault is already armed");
    INSTALL_FAULT_TARGET_ID.store(0, Ordering::Release);
    INSTALL_FAIL_AT_INDEX.store(fail_after, Ordering::Release);
    ScopedPartialInstallFault { _private: () }
}

impl Drop for ScopedPartialInstallFault {
    fn drop(&mut self) {
        INSTALL_FAULT_ARMED.store(0, Ordering::Release);
        INSTALL_FAULT_TARGET_ID.store(0, Ordering::Release);
        INSTALL_FAIL_AT_INDEX.store(0, Ordering::Release);
    }
}

pub(super) fn should_fail_install_page(id: KernelVirtualAllocationId, index: usize) -> bool {
    if INSTALL_FAULT_ARMED.load(Ordering::Acquire) == 0 {
        return false;
    }
    let encoded = id
        .as_u64()
        .checked_add(1)
        .expect("kernel virtual allocation id overflow");
    let current = INSTALL_FAULT_TARGET_ID.load(Ordering::Acquire);
    if current == 0 {
        let _ = INSTALL_FAULT_TARGET_ID.compare_exchange(
            0,
            encoded,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
    if INSTALL_FAULT_TARGET_ID.load(Ordering::Acquire) != encoded {
        return false;
    }
    if index == INSTALL_FAIL_AT_INDEX.load(Ordering::Acquire) {
        return INSTALL_FAULT_ARMED
            .compare_exchange(1, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
    }
    false
}

/// RAII guard holding the global retire lease across a test scope.
pub(super) struct ScopedRetireLeaseGuard {
    lease: Option<KernelVirtualRetireLease>,
}

/// Acquires [`KernelVirtualRetireLease`] exclusively for a test scope.
pub(super) fn hold_retire_lease_for_test() -> ScopedRetireLeaseGuard {
    let lease = KernelVirtualRetireLease::try_acquire()
        .expect("kernel virtual retire lease must be free before test acquisition");
    ScopedRetireLeaseGuard { lease: Some(lease) }
}

impl ScopedRetireLeaseGuard {
    /// Releases the held lease before the guard leaves scope.
    pub(super) fn release(mut self) {
        self.lease.take();
    }
}

impl Drop for ScopedRetireLeaseGuard {
    fn drop(&mut self) {
        self.lease.take();
    }
}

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

/// Returns the backing physical frame list and `Arc` strong reference count
/// currently owned by `KERNEL_ASPACE` for `(id, start, size)`.
pub(super) fn inspect_allocation_frames(
    id: KernelVirtualAllocationId,
    start: VirtAddr,
    size: usize,
) -> Option<(Vec<PhysAddr>, usize)> {
    let aspace = kernel_aspace().lock();
    let backend = aspace
        .exact_kernel_virtual_allocation(id, start, size)
        .ok()?;
    let frames = (0..backend.frame_count())
        .map(|index| {
            backend
                .expected_frame(index)
                .expect("kernel virtual allocation must retain every owned frame")
        })
        .collect();
    Some((frames, backend.test_frame_set_strong_count()))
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
    kernel_aspace().lock().test_has_pending_kernel_retire()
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

/// Probes whether the current execution context is isolated from unrelated
/// concurrent `UsageKind::TaskStack` allocation and retirement churn, so tests
/// only assert global allocator byte counts under isolation.
pub(super) fn probe_isolated_global_count_environment() -> Option<usize> {
    if has_pending_kernel_virtual_retire() {
        return None;
    }
    let before = ax_alloc::global_allocator()
        .usages()
        .get(ax_alloc::UsageKind::TaskStack);
    for _ in 0..8 {
        if has_pending_kernel_virtual_retire() {
            return None;
        }
        let current = ax_alloc::global_allocator()
            .usages()
            .get(ax_alloc::UsageKind::TaskStack);
        if current != before {
            return None;
        }
        core::hint::spin_loop();
    }
    Some(before)
}
