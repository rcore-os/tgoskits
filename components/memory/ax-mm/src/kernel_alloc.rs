//! Typed ownership for virtually contiguous kernel allocations.

use core::sync::atomic::{AtomicBool, Ordering};

use ax_alloc::UsageKind;
use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr, VirtAddrRange};

use crate::{
    MmError, MmResult,
    backend::{KernelVirtualAllocationBackend, KernelVirtualAllocationId},
    cache::TlbShootdownError,
    kernel_aspace,
    paging::{MappingFlags, PagingError},
};

/// Validated layout of a virtually contiguous kernel allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KernelVirtualAllocationLayout {
    usable_size: usize,
    leading_guard_pages: usize,
    alignment: usize,
    flags: MappingFlags,
    usage: UsageKind,
}

impl KernelVirtualAllocationLayout {
    /// Creates a page-aligned layout with no guard pages.
    pub fn new(usable_size: usize, flags: MappingFlags, usage: UsageKind) -> MmResult<Self> {
        if usable_size == 0 || !usable_size.is_multiple_of(PAGE_SIZE_4K) {
            return Err(MmError::InvalidInput(
                "kernel virtual allocation size is not page aligned",
            ));
        }
        if flags.is_empty() || flags.contains(MappingFlags::USER) {
            return Err(MmError::InvalidInput(
                "kernel virtual allocation permissions are invalid",
            ));
        }
        Ok(Self {
            usable_size,
            leading_guard_pages: 0,
            alignment: PAGE_SIZE_4K,
            flags,
            usage,
        })
    }

    /// Reserves `pages` unmapped pages immediately before the usable range.
    pub fn with_leading_guard_pages(mut self, pages: usize) -> MmResult<Self> {
        pages
            .checked_mul(PAGE_SIZE_4K)
            .and_then(|guard_size| guard_size.checked_add(self.usable_size))
            .ok_or(MmError::InvalidInput(
                "kernel virtual allocation layout overflows",
            ))?;
        self.leading_guard_pages = pages;
        self.validate_alignment(self.alignment)?;
        Ok(self)
    }

    /// Aligns the reservation and usable range. Both the usable size and
    /// leading guard size must be multiples of this power-of-two alignment.
    pub fn with_alignment(mut self, alignment: usize) -> MmResult<Self> {
        self.validate_alignment(alignment)?;
        self.alignment = alignment;
        Ok(self)
    }

    fn validate_alignment(self, alignment: usize) -> MmResult {
        if alignment < PAGE_SIZE_4K
            || !alignment.is_power_of_two()
            || !self.usable_size.is_multiple_of(alignment)
            || !self
                .leading_guard_pages
                .is_multiple_of(alignment / PAGE_SIZE_4K)
        {
            return Err(MmError::InvalidInput(
                "kernel virtual allocation alignment is invalid",
            ));
        }
        Ok(())
    }

    fn total_size(self) -> MmResult<usize> {
        self.leading_guard_pages
            .checked_mul(PAGE_SIZE_4K)
            .and_then(|guard_size| guard_size.checked_add(self.usable_size))
            .ok_or(MmError::InvalidInput(
                "kernel virtual allocation layout overflows",
            ))
    }
}

/// Failure while retiring a kernel virtual allocation.
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum KernelVirtualReleaseError {
    /// Another sleepable worker owns the global retire pass.
    #[error("kernel virtual allocation retire pass is busy")]
    Busy,
    /// The mapping metadata or page table could not complete its transition.
    #[error(transparent)]
    Mapping(#[from] MmError),
    /// At least one CPU did not acknowledge the invalidated range.
    #[error(transparent)]
    Tlb(#[from] TlbShootdownError),
}

/// Unique owner of one virtually contiguous, page-backed kernel range.
///
/// Backing frames are allocated one page at a time, so physical fragmentation
/// cannot turn an otherwise satisfiable allocation into a high-order failure.
///
/// Explicit [`Self::release`] acquires `KernelVirtualRetireLease` before
/// publishing `Live -> Retiring`, protecting active reclamation from concurrent
/// background passes. Dropping the token only publishes `Live -> Retiring`
/// without acquiring the lease or performing TLB shootdowns. Reusing this
/// virtual address range is safe only after a lease-protected retire pass
/// detaches every leaf PTE, confirms shootdown on all CPUs, and removes the
/// metadata owner whose final reference releases the backing frames.
#[derive(Debug)]
pub struct KernelVirtualAllocation {
    id: KernelVirtualAllocationId,
    reservation: VirtAddrRange,
    usable: VirtAddrRange,
    active: bool,
}

impl KernelVirtualAllocation {
    /// Prepares the backend, reserves the VA range, and builds the token
    /// without installing any pages. The caller must run
    /// [`install_kernel_virtual_pages`] (or the production `allocate`) to
    /// publish the usable leaves. If installation fails the returned token's
    /// `Drop` still publishes `Retiring` so the reserved owner is queued.
    fn prepare_allocation(
        layout: KernelVirtualAllocationLayout,
    ) -> MmResult<(Self, KernelVirtualAllocationBackend, VirtAddr)> {
        let total_size = layout.total_size()?;
        let guard_size =
            layout
                .leading_guard_pages
                .checked_mul(PAGE_SIZE_4K)
                .ok_or(MmError::InvalidInput(
                    "kernel virtual allocation guard overflows",
                ))?;
        // All data frames and their Arc/Vec owner are prepared before taking
        // the kernel address-space lock. Allocation pressure can therefore
        // reclaim caches without reentering that lock.
        let allocation = KernelVirtualAllocationBackend::allocate(
            layout.usage,
            layout.leading_guard_pages,
            layout.usable_size / PAGE_SIZE_4K,
        )
        .ok_or(MmError::NoMemory)?;
        let reservation_start = {
            let mut aspace = kernel_aspace().lock();
            let limit = VirtAddrRange::new(aspace.base(), aspace.end());
            let start = aspace
                .find_free_area_aligned(aspace.base(), total_size, limit, layout.alignment)
                .ok_or(MmError::NoMemory)?;
            aspace.reserve_kernel_virtual_allocation(
                start,
                total_size,
                layout.flags,
                &allocation,
            )?;
            start
        };
        let usable_start = reservation_start + guard_size;
        let token = Self {
            id: allocation.id(),
            reservation: VirtAddrRange::from_start_size(reservation_start, total_size),
            usable: VirtAddrRange::from_start_size(usable_start, layout.usable_size),
            active: true,
        };
        Ok((token, allocation, usable_start))
    }

    /// Allocates and publishes a new kernel virtual range.
    pub fn allocate(layout: KernelVirtualAllocationLayout) -> MmResult<Self> {
        let (token, allocation, usable_start) = Self::prepare_allocation(layout)?;
        // From this point every error queues the reserved owner for retirement,
        // including a partially installed prefix. No mapped frame can escape
        // through the local builder's Drop.
        install_kernel_virtual_pages(&allocation, usable_start, layout.flags)?;
        Ok(token)
    }

    /// Visits actual physical backing, excluding guards, without allocation.
    /// The callback runs under the address-space lock and must not reenter it.
    pub fn visit_backing_frames<E>(
        &self,
        mut visit: impl FnMut(ax_memory_addr::PhysAddr, usize) -> Result<(), E>,
    ) -> Result<Result<(), E>, MmError> {
        let aspace = kernel_aspace().lock_irqsave();
        let allocation = aspace.exact_kernel_virtual_allocation(
            self.id,
            self.reservation.start,
            self.reservation.size(),
        )?;
        for index in 0..allocation.frame_count() {
            let frame = allocation
                .expected_frame(index)
                .ok_or(MmError::BadState("missing owned backing frame"))?;
            if let Err(error) = visit(frame, PAGE_SIZE_4K) {
                return Ok(Err(error));
            }
        }
        Ok(Ok(()))
    }

    /// Returns the usable range, excluding guard pages.
    pub const fn usable_range(&self) -> VirtAddrRange {
        self.usable
    }

    /// Returns the full reserved range, including guard pages.
    pub const fn reservation_range(&self) -> VirtAddrRange {
        self.reservation
    }

    /// Explicitly retires the mapping under the global retire lease and reports
    /// any quarantine condition.
    pub fn release(mut self) -> Result<(), KernelVirtualReleaseError> {
        if !self.active {
            return Ok(());
        }
        // Acquire the global retire lease before publishing `Retiring`, so a
        // concurrent `retry_kernel_virtual_quarantines` pass cannot steal and
        // retire this allocation between marking it and detaching its leaves.
        let lease =
            KernelVirtualRetireLease::try_acquire().ok_or(KernelVirtualReleaseError::Busy)?;
        self.mark_retiring()?;
        retire_one(&lease, self.candidate())
    }

    fn candidate(&self) -> KernelVirtualRetireCandidate {
        (self.id, self.reservation.start, self.reservation.size())
    }

    fn mark_retiring(&mut self) -> MmResult {
        let (id, start, size) = self.candidate();
        let mut aspace = kernel_aspace().lock();
        aspace.mark_kernel_virtual_retiring(id, start, size)?;
        // The address-space metadata now owns the frame set. Clear `active`
        // only after the exact match and `Retiring` publish succeed under lock.
        self.active = false;
        drop(aspace);

        // Observe publication itself, independent of when the caller takes the lease.
        #[cfg(all(feature = "fault-injection", not(doc)))]
        test_support::run_after_mark_retiring_hook((id, start, size));
        Ok(())
    }
}

impl Drop for KernelVirtualAllocation {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // Drop only publishes `Live -> Retiring` so the allocation enters the
        // retire queue without acquiring the retire lease or running cross-CPU
        // TLB shootdowns in an arbitrary destructor context. Reusing this
        // virtual address requires a lease-protected retire pass to detach leaf
        // PTEs, confirm shootdown on all CPUs, and remove the metadata owner.
        if let Err(error) = self.mark_retiring() {
            error!(
                "kernel virtual allocation {:?} [{:#x}..{:#x}) could not enter the retire queue: \
                 {error}",
                self.id,
                self.reservation.start.as_usize(),
                self.reservation.end.as_usize(),
            );
        }
    }
}

/// Result of one bounded kernel virtual allocation retire pass.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct KernelVirtualQuarantineRetry {
    attempted: usize,
    reclaimed: usize,
    first_error: Option<KernelVirtualReleaseError>,
}

impl KernelVirtualQuarantineRetry {
    /// Number of retire candidates visited during this pass.
    pub const fn attempted(self) -> usize {
        self.attempted
    }

    /// Number of candidates fully retired after TLB acknowledgement.
    pub const fn reclaimed(self) -> usize {
        self.reclaimed
    }

    /// Number of candidates that remain queued for a later retry.
    pub const fn failed(self) -> usize {
        self.attempted - self.reclaimed
    }

    /// First structured failure observed while the pass continued scanning.
    pub const fn first_error(self) -> Option<KernelVirtualReleaseError> {
        self.first_error
    }
}

/// Retries a bounded number of retiring or quarantined kernel virtual ranges.
///
/// Acquires one `KernelVirtualRetireLease` for the whole pass so active
/// `release()` calls and background reclamation never race on the same range.
/// Each candidate is attempted at most once per pass. A broken or timed-out
/// range therefore cannot starve later independent ranges; failures remain
/// published in their current state for the next pass.
pub fn retry_kernel_virtual_quarantines(limit: usize) -> KernelVirtualQuarantineRetry {
    let Some(lease) = KernelVirtualRetireLease::try_acquire() else {
        return KernelVirtualQuarantineRetry {
            attempted: 0,
            reclaimed: 0,
            first_error: None,
        };
    };
    retry_kernel_virtual_quarantines_with(
        limit,
        |cursor| {
            kernel_aspace()
                .lock()
                .next_kernel_virtual_retire_after(cursor)
        },
        |candidate| retire_one(&lease, candidate),
    )
}

fn retry_kernel_virtual_quarantines_with(
    limit: usize,
    mut next: impl FnMut(Option<VirtAddr>) -> Option<KernelVirtualRetireCandidate>,
    mut retry: impl FnMut(KernelVirtualRetireCandidate) -> Result<(), KernelVirtualReleaseError>,
) -> KernelVirtualQuarantineRetry {
    let mut report = KernelVirtualQuarantineRetry {
        attempted: 0,
        reclaimed: 0,
        first_error: None,
    };
    let mut cursor = None;
    while report.attempted < limit {
        let Some(candidate @ (_, start, _)) = next(cursor) else {
            break;
        };
        cursor = Some(start);
        report.attempted += 1;
        match retry(candidate) {
            Ok(()) => report.reclaimed += 1,
            Err(error) => {
                report.first_error.get_or_insert(error);
            }
        }
    }
    report
}

fn retire_one(
    _lease: &KernelVirtualRetireLease,
    (id, start, size): KernelVirtualRetireCandidate,
) -> Result<(), KernelVirtualReleaseError> {
    // The borrowed lease enforces exclusion across the whole multi-step
    // retirement. Drop the address-space spinlock before the cross-CPU TLB
    // shootdown and before dropping the retired area so neither IPI
    // acknowledgement nor frame destruction runs under a raw spinlock. Virtual
    // address reuse becomes safe only after the shootdown confirms on all CPUs
    // and `retire_kernel_virtual_allocation` removes the metadata owner.
    let mapped = kernel_aspace()
        .lock()
        .prepare_kernel_virtual_release(id, start, size)?;
    #[cfg(all(feature = "fault-injection", not(doc)))]
    test_support::check_tlb_fault(id, start, size)?;
    crate::cache::flush_tlb_range_all_cpus(mapped.start, mapped.size())?;
    #[cfg(all(feature = "fault-injection", not(doc)))]
    test_support::check_retire_removal_fault(id, start, size)?;
    let retired = {
        kernel_aspace()
            .lock()
            .retire_kernel_virtual_allocation(id, start, size)?
    };
    drop(retired);
    Ok(())
}

fn install_kernel_virtual_pages(
    allocation: &KernelVirtualAllocationBackend,
    usable_start: VirtAddr,
    flags: MappingFlags,
) -> MmResult {
    for index in 0..allocation.frame_count() {
        #[cfg(all(feature = "fault-injection", not(doc)))]
        if test_support::should_fail_install_page(allocation.id(), index) {
            return Err(MmError::NoMemory);
        }
        let frame = allocation.expected_frame(index).ok_or(MmError::BadState(
            "kernel virtual allocation lost a reserved frame",
        ))?;
        install_kernel_virtual_page(usable_start + index * PAGE_SIZE_4K, frame, flags)?;
    }
    Ok(())
}

fn install_kernel_virtual_page(
    address: VirtAddr,
    frame: ax_memory_addr::PhysAddr,
    flags: MappingFlags,
) -> MmResult {
    // Concurrent disjoint allocations may fill a shared directory after the
    // snapshot. Each retry prepares a new suffix outside the lock, and a
    // bounded failure leaves the caller's retire token owning the full range.
    for _ in 0..8 {
        let plan = kernel_aspace()
            .lock()
            .page_table_mut()
            .plan_map_page(address, PAGE_SIZE_4K)
            .map_err(kernel_virtual_paging_error)?;
        let deposit = plan
            .prepare(frame, flags)
            .map_err(kernel_virtual_paging_error)?;
        let applied = {
            kernel_aspace()
                .lock()
                .page_table_mut()
                .try_map_page_with(deposit)
        };
        match applied {
            Ok(()) => return Ok(()),
            Err(error) => {
                let stale = matches!(error.error(), PagingError::StaleMapDeposit { .. });
                let cause = kernel_virtual_paging_error(error.error().clone());
                // Failed deposits own unpublished page-table pages. Release
                // those pages only after the page-table guard has gone away.
                drop(error);
                if !stale {
                    return Err(cause);
                }
            }
        }
    }
    Err(MmError::BadState(
        "kernel virtual page-table plan remained contended",
    ))
}

fn kernel_virtual_paging_error(error: PagingError) -> MmError {
    match error {
        PagingError::NoMemory => MmError::NoMemory,
        PagingError::MappingConflict { .. } => MmError::AlreadyExists,
        PagingError::NotMapped => MmError::BadAddress,
        _ => MmError::BadState("kernel virtual page-table operation failed"),
    }
}

type KernelVirtualRetireCandidate = (KernelVirtualAllocationId, VirtAddr, usize);

/// Non-blocking single-owner lease serializing active and background retire
/// passes across multi-lock leaf detachment, cross-CPU TLB shootdown, and
/// metadata removal.
struct KernelVirtualRetireLease;

impl KernelVirtualRetireLease {
    fn try_acquire() -> Option<Self> {
        KERNEL_VIRTUAL_RETIRE_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for KernelVirtualRetireLease {
    fn drop(&mut self) {
        KERNEL_VIRTUAL_RETIRE_ACTIVE.store(false, Ordering::Release);
    }
}

static KERNEL_VIRTUAL_RETIRE_ACTIVE: AtomicBool = AtomicBool::new(false);

#[cfg(all(feature = "fault-injection", not(doc)))]
pub(crate) mod kernel_tests;
#[cfg(all(feature = "fault-injection", not(doc)))]
pub(crate) mod test_support;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_rejects_empty_unaligned_and_user_ranges() {
        let kernel_flags = MappingFlags::READ | MappingFlags::WRITE;
        assert!(matches!(
            KernelVirtualAllocationLayout::new(0, kernel_flags, UsageKind::TaskStack),
            Err(MmError::InvalidInput(_))
        ));
        assert!(matches!(
            KernelVirtualAllocationLayout::new(
                PAGE_SIZE_4K + 1,
                kernel_flags,
                UsageKind::TaskStack
            ),
            Err(MmError::InvalidInput(_))
        ));
        assert!(matches!(
            KernelVirtualAllocationLayout::new(
                PAGE_SIZE_4K,
                MappingFlags::READ | MappingFlags::USER,
                UsageKind::TaskStack
            ),
            Err(MmError::InvalidInput(_))
        ));
    }

    #[test]
    fn guard_pages_extend_reservation_without_reducing_usable_size() {
        let layout = KernelVirtualAllocationLayout::new(
            64 * PAGE_SIZE_4K,
            MappingFlags::READ | MappingFlags::WRITE,
            UsageKind::TaskStack,
        )
        .unwrap()
        .with_leading_guard_pages(1)
        .unwrap();
        assert_eq!(layout.usable_size, 64 * PAGE_SIZE_4K);
        assert_eq!(layout.total_size().unwrap(), 65 * PAGE_SIZE_4K);
    }

    #[test]
    fn quarantine_retry_preserves_first_error_and_counts_failed_attempts() {
        let candidates = [1usize, 2, 3, 4].map(|page| {
            (
                KernelVirtualAllocationId::for_test(page as u64),
                VirtAddr::from(page * PAGE_SIZE_4K),
                PAGE_SIZE_4K,
            )
        });
        let timeout = KernelVirtualReleaseError::Tlb(TlbShootdownError::Timeout);
        let mut expected = candidates[..3].iter();
        let report = retry_kernel_virtual_quarantines_with(
            3,
            |cursor| {
                candidates
                    .iter()
                    .copied()
                    .find(|(_, start, _)| cursor.is_none_or(|previous| *start > previous))
            },
            |candidate| {
                assert_eq!(Some(&candidate), expected.next());
                if candidate == candidates[0] {
                    Err(timeout)
                } else if candidate == candidates[2] {
                    Err(KernelVirtualReleaseError::Tlb(
                        TlbShootdownError::Unsupported,
                    ))
                } else {
                    Ok(())
                }
            },
        );

        assert_eq!(expected.next(), None);
        assert_eq!(report.attempted(), 3);
        assert_eq!(report.reclaimed(), 1);
        assert_eq!(report.failed(), 2);
        assert_eq!(report.first_error(), Some(timeout));
    }
}
