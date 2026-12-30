use super::*;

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
