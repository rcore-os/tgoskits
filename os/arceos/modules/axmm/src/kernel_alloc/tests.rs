use core::cell::{Cell, RefCell};
use std::sync::{Mutex, MutexGuard};

use super::*;
use crate::backend::{KernelVirtualAllocationState, alloc::test_frames};

static TEST_GUARD: Mutex<()> = Mutex::new(());

struct HostRetireOps {
    prepare_error: Option<MmError>,
    flush_tlb_error: Option<TlbShootdownError>,
    retire_error: Option<MmError>,
}

impl HostRetireOps {
    const fn ok() -> Self {
        Self {
            prepare_error: None,
            flush_tlb_error: None,
            retire_error: None,
        }
    }
}

impl KernelVirtualRetireOps for HostRetireOps {
    fn prepare_release(
        &self,
        id: KernelVirtualAllocationId,
        start: VirtAddr,
        size: usize,
    ) -> MmResult<VirtAddrRange> {
        if let Some(error) = self.prepare_error {
            return Err(error);
        }
        kernel_aspace()
            .lock()
            .prepare_kernel_virtual_release(id, start, size)
    }

    fn flush_tlb(&self, _start: VirtAddr, _size: usize) -> Result<(), TlbShootdownError> {
        if let Some(error) = self.flush_tlb_error {
            return Err(error);
        }
        Ok(())
    }

    fn retire_allocation(
        &self,
        id: KernelVirtualAllocationId,
        start: VirtAddr,
        size: usize,
    ) -> MmResult<MemoryArea<Backend>> {
        if let Some(error) = self.retire_error {
            return Err(error);
        }
        kernel_aspace()
            .lock()
            .retire_kernel_virtual_allocation(id, start, size)
    }
}

struct PreemptingHostRetireOps<'a> {
    observed_retry: &'a Cell<Option<KernelVirtualQuarantineRetry>>,
}

impl KernelVirtualRetireOps for PreemptingHostRetireOps<'_> {
    fn after_mark_retiring(&self) {
        let report = retry_kernel_virtual_quarantines_with_ops(16, &HostRetireOps::ok());
        self.observed_retry.set(Some(report));
    }

    fn flush_tlb(&self, _start: VirtAddr, _size: usize) -> Result<(), TlbShootdownError> {
        Ok(())
    }
}

struct KernelAspaceFixture {
    _guard: MutexGuard<'static, ()>,
    baseline_task_stack_bytes: usize,
}

impl KernelAspaceFixture {
    fn setup() -> Self {
        let guard = TEST_GUARD.lock().unwrap_or_else(|error| error.into_inner());
        let _ = retry_kernel_virtual_quarantines_with_ops(usize::MAX, &HostRetireOps::ok());
        let baseline_task_stack_bytes = test_frames::live_task_stack_bytes();
        Self {
            _guard: guard,
            baseline_task_stack_bytes,
        }
    }

    fn alloc_test_stack(&self, usable_pages: usize) -> KernelVirtualAllocation {
        let layout = KernelVirtualAllocationLayout::new(
            usable_pages * PAGE_SIZE_4K,
            MappingFlags::READ | MappingFlags::WRITE,
            UsageKind::TaskStack,
        )
        .unwrap()
        .with_leading_guard_pages(1)
        .unwrap();
        let allocation = KernelVirtualAllocation::allocate_with(layout, |_, _, _| Ok(()))
            .expect("real kernel virtual allocation must succeed on host fixture");
        assert!(allocation.active);
        assert_eq!(
            allocation.reservation.size(),
            (usable_pages + 1) * PAGE_SIZE_4K
        );
        assert_eq!(allocation.usable.size(), usable_pages * PAGE_SIZE_4K);
        assert_eq!(
            test_frames::live_task_stack_bytes(),
            self.baseline_task_stack_bytes + usable_pages * PAGE_SIZE_4K
        );
        self.assert_state(
            allocation.id,
            allocation.reservation.start,
            allocation.reservation.size(),
            Some(KernelVirtualAllocationState::Live),
        );
        allocation
    }

    fn assert_state(
        &self,
        id: KernelVirtualAllocationId,
        start: VirtAddr,
        size: usize,
        expected: Option<KernelVirtualAllocationState>,
    ) {
        let aspace = kernel_aspace().lock();
        match expected {
            Some(expected_state) => {
                let backend = aspace
                    .exact_kernel_virtual_allocation(id, start, size)
                    .expect("allocation must still exist in kernel_aspace");
                assert_eq!(backend.state(), expected_state);
            }
            None => {
                assert!(matches!(
                    aspace.exact_kernel_virtual_allocation(id, start, size),
                    Err(MmError::BadAddress)
                ));
                assert!(
                    !aspace
                        .next_kernel_virtual_retire_after(None)
                        .is_some_and(|(next_id, ..)| next_id == id),
                    "retired allocation must not remain in the retire queue"
                );
            }
        }
    }

    fn assert_va_reusable(&self, start: VirtAddr, size: usize) {
        let aspace = kernel_aspace().lock();
        let limit = VirtAddrRange::new(aspace.base(), aspace.end());
        assert_eq!(
            aspace.find_free_area_aligned(start, size, limit, PAGE_SIZE_4K),
            Some(start),
            "retired virtual address range must be returned to the kernel VA gap index"
        );
    }

    fn assert_frames_released(&self) {
        assert_eq!(
            test_frames::live_task_stack_bytes(),
            self.baseline_task_stack_bytes,
            "backing frames must return only after retirement completes"
        );
    }
}

impl Drop for KernelAspaceFixture {
    fn drop(&mut self) {
        let _ = retry_kernel_virtual_quarantines_with_ops(usize::MAX, &HostRetireOps::ok());
    }
}

#[test]
fn layout_rejects_empty_unaligned_and_user_ranges() {
    let kernel_flags = MappingFlags::READ | MappingFlags::WRITE;
    assert!(matches!(
        KernelVirtualAllocationLayout::new(0, kernel_flags, UsageKind::TaskStack),
        Err(MmError::InvalidInput(_))
    ));
    assert!(matches!(
        KernelVirtualAllocationLayout::new(PAGE_SIZE_4K + 1, kernel_flags, UsageKind::TaskStack),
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
fn quarantine_retry_continues_after_an_independent_failure() {
    let candidates = [
        (
            KernelVirtualAllocationId::for_test(1),
            VirtAddr::from(0x1000),
            PAGE_SIZE_4K,
        ),
        (
            KernelVirtualAllocationId::for_test(2),
            VirtAddr::from(0x2000),
            PAGE_SIZE_4K,
        ),
        (
            KernelVirtualAllocationId::for_test(3),
            VirtAddr::from(0x3000),
            PAGE_SIZE_4K,
        ),
    ];

    let report = retry_kernel_virtual_quarantines_with(
        usize::MAX,
        |cursor| {
            candidates
                .iter()
                .copied()
                .find(|(_, start, _)| cursor.is_none_or(|previous| *start > previous))
        },
        |(_, start, _)| {
            if start == VirtAddr::from(0x1000) {
                Err(KernelVirtualReleaseError::Tlb(TlbShootdownError::Timeout))
            } else {
                Ok(())
            }
        },
    );

    assert_eq!(report.attempted(), 3);
    assert_eq!(report.reclaimed(), 2);
    assert_eq!(report.failed(), 1);
    assert_eq!(
        report.first_error(),
        Some(KernelVirtualReleaseError::Tlb(TlbShootdownError::Timeout))
    );
}

#[test]
fn quarantine_retry_limit_counts_attempts_instead_of_successes() {
    let candidates = [
        (
            KernelVirtualAllocationId::for_test(4),
            VirtAddr::from(0x4000),
            PAGE_SIZE_4K,
        ),
        (
            KernelVirtualAllocationId::for_test(5),
            VirtAddr::from(0x5000),
            PAGE_SIZE_4K,
        ),
        (
            KernelVirtualAllocationId::for_test(6),
            VirtAddr::from(0x6000),
            PAGE_SIZE_4K,
        ),
    ];

    let report =
        retry_kernel_virtual_quarantines_with(
            2,
            |cursor| {
                candidates
                    .iter()
                    .copied()
                    .find(|(_, start, _)| cursor.is_none_or(|previous| *start > previous))
            },
            |(_, start, _)| {
                (start != VirtAddr::from(0x4000)).then_some(()).ok_or(
                    KernelVirtualReleaseError::Tlb(TlbShootdownError::Unsupported),
                )
            },
        );

    assert_eq!(report.attempted(), 2);
    assert_eq!(report.reclaimed(), 1);
    assert_eq!(report.failed(), 1);
}

#[test]
fn release_does_not_lose_allocation_to_concurrent_quarantine_reclaimer() {
    let fixture = KernelAspaceFixture::setup();
    let allocation = fixture.alloc_test_stack(4);
    let id = allocation.id;
    let reservation = allocation.reservation;

    let observed_retry = Cell::new(None);
    let ops = PreemptingHostRetireOps {
        observed_retry: &observed_retry,
    };

    assert_eq!(allocation.release_with(&ops), Ok(()));
    let concurrent_report = observed_retry
        .take()
        .expect("post-mark hook must run during release");
    assert_eq!(
        concurrent_report.attempted(),
        0,
        "concurrent quarantine reclaimer must not acquire the lease while release is in flight"
    );
    assert_eq!(concurrent_report.reclaimed(), 0);
    fixture.assert_state(id, reservation.start, reservation.size(), None);
    fixture.assert_va_reusable(reservation.start, reservation.size());
    fixture.assert_frames_released();
}

#[test]
fn busy_release_drops_into_retiring_and_background_reclaimer_retires_it() {
    let fixture = KernelAspaceFixture::setup();
    let allocation = fixture.alloc_test_stack(4);
    let id = allocation.id;
    let reservation = allocation.reservation;

    let held_lease =
        KernelVirtualRetireLease::try_acquire().expect("test lease must be free before acquiring");
    assert_eq!(allocation.release(), Err(KernelVirtualReleaseError::Busy));

    // Consuming `release(self)` returned `Busy` while `self.active` remained `true`, so
    // `Drop` must have marked the range `Retiring` in `KERNEL_ASPACE` without freeing frames.
    fixture.assert_state(
        id,
        reservation.start,
        reservation.size(),
        Some(KernelVirtualAllocationState::Retiring),
    );
    assert_eq!(
        test_frames::live_task_stack_bytes(),
        fixture.baseline_task_stack_bytes + 4 * PAGE_SIZE_4K
    );

    drop(held_lease);

    let report = retry_kernel_virtual_quarantines_with_ops(16, &HostRetireOps::ok());
    assert_eq!(report.attempted(), 1);
    assert_eq!(report.reclaimed(), 1);
    assert_eq!(report.failed(), 0);
    assert_eq!(report.first_error(), None);
    fixture.assert_state(id, reservation.start, reservation.size(), None);
    fixture.assert_va_reusable(reservation.start, reservation.size());
    fixture.assert_frames_released();
}

#[test]
fn post_mark_errors_preserve_quarantine_state_until_retry_releases() {
    let fixture = KernelAspaceFixture::setup();
    let observed_frames = RefCell::new(0usize);

    // 1. `prepare` fails after `mark`: range remains `Retiring` with frames owned, then
    //    background retry completes retirement and releases frames.
    {
        let allocation = fixture.alloc_test_stack(2);
        let id = allocation.id;
        let reservation = allocation.reservation;
        observed_frames.replace(test_frames::live_task_stack_bytes());
        let ops = HostRetireOps {
            prepare_error: Some(MmError::BadState("injected prepare error")),
            ..HostRetireOps::ok()
        };

        assert_eq!(
            allocation.release_with(&ops),
            Err(KernelVirtualReleaseError::Mapping(MmError::BadState(
                "injected prepare error"
            )))
        );
        fixture.assert_state(
            id,
            reservation.start,
            reservation.size(),
            Some(KernelVirtualAllocationState::Retiring),
        );
        assert_eq!(
            test_frames::live_task_stack_bytes(),
            *observed_frames.borrow()
        );

        let report = retry_kernel_virtual_quarantines_with_ops(16, &HostRetireOps::ok());
        assert_eq!(report.attempted(), 1);
        assert_eq!(report.reclaimed(), 1);
        assert_eq!(report.first_error(), None);
        fixture.assert_state(id, reservation.start, reservation.size(), None);
        fixture.assert_va_reusable(reservation.start, reservation.size());
        fixture.assert_frames_released();
    }

    // 2. `flush_tlb` fails after `mark` and `prepare`: range is `Quarantined` while frames
    //    remain owned until a later retry confirms shootdown and retires the area.
    {
        let allocation = fixture.alloc_test_stack(3);
        let id = allocation.id;
        let reservation = allocation.reservation;
        observed_frames.replace(test_frames::live_task_stack_bytes());
        let ops = HostRetireOps {
            flush_tlb_error: Some(TlbShootdownError::Timeout),
            ..HostRetireOps::ok()
        };

        assert_eq!(
            allocation.release_with(&ops),
            Err(KernelVirtualReleaseError::Tlb(TlbShootdownError::Timeout))
        );
        fixture.assert_state(
            id,
            reservation.start,
            reservation.size(),
            Some(KernelVirtualAllocationState::Quarantined),
        );
        assert_eq!(
            test_frames::live_task_stack_bytes(),
            *observed_frames.borrow()
        );

        let report = retry_kernel_virtual_quarantines_with_ops(16, &HostRetireOps::ok());
        assert_eq!(report.attempted(), 1);
        assert_eq!(report.reclaimed(), 1);
        assert_eq!(report.first_error(), None);
        fixture.assert_state(id, reservation.start, reservation.size(), None);
        fixture.assert_va_reusable(reservation.start, reservation.size());
        fixture.assert_frames_released();
    }

    // 3. `retire` fails after `mark`, `prepare`, and `flush_tlb`: range stays `Quarantined`
    //    with frames owned, then background retry completes retirement and releases frames.
    {
        let allocation = fixture.alloc_test_stack(2);
        let id = allocation.id;
        let reservation = allocation.reservation;
        observed_frames.replace(test_frames::live_task_stack_bytes());
        let ops = HostRetireOps {
            retire_error: Some(MmError::BadState("injected retire error")),
            ..HostRetireOps::ok()
        };

        assert_eq!(
            allocation.release_with(&ops),
            Err(KernelVirtualReleaseError::Mapping(MmError::BadState(
                "injected retire error"
            )))
        );
        fixture.assert_state(
            id,
            reservation.start,
            reservation.size(),
            Some(KernelVirtualAllocationState::Quarantined),
        );
        assert_eq!(
            test_frames::live_task_stack_bytes(),
            *observed_frames.borrow()
        );

        let report = retry_kernel_virtual_quarantines_with_ops(16, &HostRetireOps::ok());
        assert_eq!(report.attempted(), 1);
        assert_eq!(report.reclaimed(), 1);
        assert_eq!(report.first_error(), None);
        fixture.assert_state(id, reservation.start, reservation.size(), None);
        fixture.assert_va_reusable(reservation.start, reservation.size());
        fixture.assert_frames_released();
    }
}
