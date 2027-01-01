use core::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;

use dma_api::*;

use crate::{
    device,
    test_helpers::{DmaOperation, TrackingDmaOp},
};

#[test]
fn byte_ranges_check_bounds_and_allow_empty_at_end() {
    let range = ByteRange::new(3, 5, 8).unwrap();
    let offset: usize = range.offset();
    let len: usize = range.len();
    assert_eq!((offset, len), (3, 5));
    assert!(ByteRange::new(8, 0, 8).unwrap().is_empty());
    for (offset, len, limit) in [(9, 0, 8), (7, 2, 8), (1, usize::MAX, usize::MAX)] {
        assert!(matches!(
            ByteRange::new(offset, len, limit),
            Err(DmaAccessError::InvalidArgument(_))
        ));
    }
}

#[test]
fn transfer_layout_respects_both_segment_limits_and_exact_length() {
    let layout = [segment(0x4000, 4096), segment(0x1000, 512)];
    let (device, _) = translated_device(None, layout[0]);
    let bytes = nz(4608);
    device.validate_segments(&layout, bytes, nz(2)).unwrap();
    let restricted =
        device.with_constraints(DmaConstraints::new(u64::MAX).with_max_segments(nz(1)));
    for result in [
        device.validate_segments(&layout, bytes, nz(1)),
        restricted.validate_segments(&layout, bytes, nz(2)),
    ] {
        assert!(matches!(
            result,
            Err(DmaAccessError::TooManySegments { actual: 2, max: 1 })
        ));
    }
    for size in [4607, 4609] {
        assert!(matches!(
            device.validate_segments(&layout, nz(size), nz(2)),
            Err(DmaAccessError::InvalidArgument(_))
        ));
    }
}

#[test]
fn direct_binding_joins_device_neighbors_then_splits_at_descriptor_limits() {
    let windows =
        DirectWindows::new(vec![window(0x10000, 0x3000), window(0x20000, 0x4000)]).unwrap();
    let tracker = Box::leak(Box::new(TrackingDmaOp::new().with_direct_windows(windows)));
    let device = device(u32::MAX as u64, DmaCoherency::Coherent, tracker);
    let bind = |limits| {
        let pages = modeled_pages(
            &[run(0x10000), run(0x20000)],
            0x1810,
            Arc::new([0u8; 0x2000]),
            Arc::new(DmaMemoryAccess::default()),
        );
        device
            .with_constraints(limits)
            .bind_shared(pages, DmaDirection::ToDevice)
    };
    let limits = DmaConstraints::new(u64::MAX).with_align(0x100);
    let joined = bind(limits.with_max_segments(nz(1))).unwrap();
    assert_eq!(joined.segments(), &[segment(0x3000, 0x1810)]);
    drop(joined);
    let split = limits.with_max_segment_size(0x910).with_boundary(0x1000);
    assert_eq!(
        bind(split).unwrap().segments(),
        &[
            segment(0x3000, 0x900),
            segment(0x3900, 0x700),
            segment(0x4000, 0x810),
        ]
    );
    assert!(matches!(
        bind(split.with_max_segments(nz(2))),
        Err(DmaAccessError::TooManySegments { actual: 3, max: 2 })
    ));
    assert!(bind(limits.with_max_segment_size(0xff)).is_err());
}

#[test]
fn shared_direct_binding_walks_verified_windows_and_keeps_the_exporter() {
    let windows = DirectWindows::new(vec![
        window(0x1_0000_0000, 0x2000),
        window(0x1_0000_2000, 0x1000),
    ])
    .unwrap();
    let tracker = Box::leak(Box::new(TrackingDmaOp::new().with_direct_windows(windows)));
    let dev = device(u32::MAX as u64, DmaCoherency::Coherent, tracker);
    let owner = Arc::new([0u8; 0x2000]);
    let weak = Arc::downgrade(&owner);
    let runs = [run(0x1_0000_0000), run(0x1_0000_2000)];
    let logical = 0x1010;
    let access = Arc::new(DmaMemoryAccess::default());
    let pages = modeled_pages(&runs, logical, owner.clone(), access.clone());
    assert_eq!(pages.runs(), &runs);
    let len: usize = pages.len();
    assert_eq!(len, logical);
    assert_eq!(pages.memory_type(), CpuMemoryType::WriteBack);
    let binding = dev.bind_shared(pages, DmaDirection::ToDevice).unwrap();
    assert_eq!(
        binding.segments(),
        &[segment(0x2000, 0x1000), segment(0x1000, 0x10)]
    );

    // A descendant of the one-segment view cannot reacquire the base limit.
    let narrow = dev
        .with_constraints(DmaConstraints::new(u64::MAX).with_max_segments(nz(1)))
        .with_constraints(DmaConstraints::new(u64::MAX));
    assert!(matches!(
        narrow.bind_shared(
            modeled_pages(&runs, logical, owner.clone(), access.clone()),
            DmaDirection::ToDevice
        ),
        Err(DmaAccessError::TooManySegments { actual: 2, max: 1 })
    ));
    let no_windows = Box::leak(Box::new(TrackingDmaOp::new()));
    let unverified = device(u32::MAX as u64, DmaCoherency::Coherent, no_windows);
    assert!(matches!(
        unverified.bind_shared(
            modeled_pages(&runs, logical, owner.clone(), access.clone()),
            DmaDirection::ToDevice
        ),
        Err(DmaAccessError::Dma(DmaError::MappingFailed))
    ));

    drop(owner);
    assert!(weak.upgrade().is_some());
    drop(binding);
    assert!(weak.upgrade().is_none());
}

#[test]
fn shared_translation_checks_physical_tail_and_validates_backend_output() {
    let physical = 0x1_0000_0000;
    let owner = Arc::new([0u8; 0x1000]);
    let runs = [run(physical)];
    let access = Arc::new(DmaMemoryAccess::default());
    let pages = || modeled_pages(&runs, 64, owner.clone(), access.clone());
    let (dev, tracker) = translated_device(Some(physical + 0xfff), segment(0x2ff0, 64));
    assert_eq!(dev.shared_phys_limit(), Some(physical + 0xfff));
    let binding = dev.bind_shared(pages(), DmaDirection::FromDevice).unwrap();
    assert_eq!(binding.segments(), &[segment(0x2ff0, 64)]);
    assert_eq!(
        tracker.operations(),
        vec![DmaOperation::MapShared {
            size: 64,
            direction: DmaDirection::FromDevice,
            constraints: dev.info().constraints(),
        }]
    );

    let (short_limit, short_tracker) =
        translated_device(Some(physical + 0xffe), segment(0x2ff0, 64));
    assert!(matches!(
        short_limit.bind_shared(pages(), DmaDirection::ToDevice),
        Err(DmaAccessError::InvalidArgument(_))
    ));
    assert!(short_tracker.operations().is_empty());

    let bind_narrow = |constraints| {
        dev.with_constraints(constraints)
            .bind_shared(pages(), DmaDirection::ToDevice)
    };
    let wide = DmaConstraints::new(u64::MAX);
    assert!(matches!(
        bind_narrow(DmaConstraints::new(0x3000)),
        Err(DmaAccessError::Dma(DmaError::AddressOutOfRange { .. }))
    ));
    assert!(matches!(
        bind_narrow(wide.with_align(64)),
        Err(DmaAccessError::Dma(DmaError::AlignMismatch { .. }))
    ));
    assert!(matches!(
        bind_narrow(wide.with_max_segment_size(32)),
        Err(DmaAccessError::Dma(DmaError::SegmentTooLarge { .. }))
    ));
    assert!(matches!(
        bind_narrow(wide.with_boundary(0x1000)),
        Err(DmaAccessError::Dma(DmaError::BoundaryCross { .. }))
    ));

    let (generic, generic_tracker) = translated_device(None, segment(0x2ff0, 64));
    assert_eq!(generic.shared_phys_limit(), None);
    assert!(matches!(
        generic.bind_shared(pages(), DmaDirection::ToDevice),
        Err(DmaAccessError::Unsupported(_))
    ));
    assert!(generic_tracker.operations().is_empty());

    let (wrong_size, _) = translated_device(Some(physical + 0xfff), segment(0x2ff0, 63));
    let failed_owner = Arc::new([0u8; 0x1000]);
    let weak = Arc::downgrade(&failed_owner);
    assert!(matches!(
        wrong_size.bind_shared(
            modeled_pages(&runs, 64, failed_owner, access.clone()),
            DmaDirection::ToDevice
        ),
        Err(DmaAccessError::InvalidArgument(_))
    ));
    assert!(
        weak.upgrade().is_none(),
        "rejected bindings drop the backend's release token"
    );
}

#[test]
fn failed_shared_release_quarantines_gate_without_clearing_live_leases() {
    let physical = 0x1_0000_0000;
    let runs = [run(physical)];
    let owner = Arc::new([0u8; 0x1000]);
    let access = Arc::new(DmaMemoryAccess::default());

    // Successful release must never quarantine the shared gate.
    let (ok_dev, ok_tracker) = translated_device(Some(physical + 0xfff), segment(0x2000, 64));
    let ok_binding = ok_dev
        .bind_shared(
            modeled_pages(&runs, 64, owner.clone(), access.clone()),
            DmaDirection::ToDevice,
        )
        .unwrap();
    drop(ok_binding);
    assert_eq!(ok_tracker.quarantined_shared_count(), 0);
    assert!(access.try_cpu_access().is_ok());

    // Failed release while shared readers are active must reject new CPU and
    // device acquisitions without clearing the already-held pool leases, and
    // dropping those readers must preserve terminal quarantine.
    let (fail_dev, fail_tracker) = translated_device(Some(physical + 0xfff), segment(0x3000, 64));
    let fail_binding = fail_dev
        .bind_shared(
            modeled_pages(&runs, 64, owner.clone(), access.clone()),
            DmaDirection::ToDevice,
        )
        .unwrap();
    let (view_dev, _) = translated_device(Some(physical + 0xfff), segment(0x4000, 64));
    let view = shared_gate_view(&view_dev, access.clone(), segment(0x4000, 64));
    let mut pool_a = DmaAccessPool::new(view_dev.clone(), nz(4)).unwrap();
    let mut pool_b = DmaAccessPool::new(view_dev, nz(4)).unwrap();
    let live_a = pool_a.begin_access(&view, DmaDirection::ToDevice).unwrap();
    let live_b = pool_b.begin_access(&view, DmaDirection::ToDevice).unwrap();

    fail_tracker.fail_shared_release();
    drop(fail_binding);
    assert_eq!(fail_tracker.quarantined_shared_count(), 1);
    assert!(matches!(
        access.try_cpu_access(),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(
        pool_a.begin_access(&view, DmaDirection::ToDevice),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(
        pool_a.validate_mapping(&view, DmaDirection::ToDevice),
        Err(DmaAccessError::Quarantined)
    ));
    // SAFETY: test validates refusal before any address can be registered.
    assert!(matches!(
        unsafe { pool_a.registration_segments(&view, DmaDirection::ToDevice) },
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(
        pool_b.begin_access(&view, DmaDirection::FromDevice),
        Err(DmaAccessError::Quarantined)
    ));
    assert_eq!(pool_a.stats().active_leases, 1);
    assert_eq!(pool_b.stats().active_leases, 1);
    assert!(matches!(
        pool_a.segments(&live_a),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(
        pool_b.segments(&live_b),
        Err(DmaAccessError::Quarantined)
    ));

    // SAFETY: the model performs no hardware DMA.
    unsafe { pool_a.retire_after_stop(&live_a) }.unwrap();
    // SAFETY: the model performs no hardware DMA.
    unsafe { pool_b.retire_after_stop(&live_b) }.unwrap();
    assert!(matches!(
        access.try_cpu_access(),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(
        pool_a.begin_access(&view, DmaDirection::ToDevice),
        Err(DmaAccessError::Quarantined)
    ));

    // New bindings and imports over the quarantined gate must be refused
    // without installing a new translation on either translated or direct views.
    let (rebind_dev, rebind_tracker) =
        translated_device(Some(physical + 0xfff), segment(0x6000, 64));
    assert!(matches!(
        rebind_dev.bind_shared(
            modeled_pages(&runs, 64, owner.clone(), access.clone()),
            DmaDirection::ToDevice,
        ),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(rebind_tracker.operations().is_empty());

    let direct_windows = DirectWindows::new(vec![window(physical, 0x2000)]).unwrap();
    let direct_tracker = Box::leak(Box::new(
        TrackingDmaOp::new().with_direct_windows(direct_windows),
    ));
    let direct_dev = device(u32::MAX as u64, DmaCoherency::Coherent, direct_tracker);
    assert!(matches!(
        direct_dev.bind_shared(
            modeled_pages(&runs, 64, owner.clone(), access.clone()),
            DmaDirection::ToDevice,
        ),
        Err(DmaAccessError::Quarantined)
    ));

    assert!(matches!(
        try_shared_gate_view(&rebind_dev, access.clone(), segment(0x6000, 64)),
        Err(DmaAccessError::Quarantined)
    ));

    // A concurrent quarantine occurring while the backend installs a binding
    // must reject publication and drop the unpublished binding normally without
    // turning a successful backend release into a quarantine error.
    let race_access = Arc::new(DmaMemoryAccess::default());
    let (race_dev, race_tracker) = translated_device(Some(physical + 0xfff), segment(0x7000, 64));
    race_tracker.quarantine_on_map_shared();
    assert!(matches!(
        race_dev.bind_shared(
            modeled_pages(&runs, 64, owner.clone(), race_access.clone()),
            DmaDirection::ToDevice,
        ),
        Err(DmaAccessError::Quarantined)
    ));
    assert_eq!(race_tracker.quarantined_shared_count(), 0);
    assert!(race_access.try_cpu_access().is_err());

    // Dropping an exclusive reservation after quarantine must also keep the
    // gate quarantined.
    let exclusive_access = Arc::new(DmaMemoryAccess::default());
    let (excl_dev, excl_tracker) = translated_device(Some(physical + 0xfff), segment(0x5000, 64));
    let excl_binding = excl_dev
        .bind_shared(
            modeled_pages(&runs, 64, owner, exclusive_access.clone()),
            DmaDirection::Bidirectional,
        )
        .unwrap();
    let cpu_guard = exclusive_access.try_cpu_access().unwrap();
    excl_tracker.fail_shared_release();
    drop(excl_binding);
    drop(cpu_guard);
    assert!(matches!(
        exclusive_access.try_cpu_access(),
        Err(DmaAccessError::Quarantined)
    ));
}

#[test]
fn translated_bind_rejects_replayed_binding_from_another_request() {
    let physical = 0x1_0000_0000;
    let runs = [run(physical)];
    let owner_a = Arc::new([0u8; 0x1000]);
    let weak_a = Arc::downgrade(&owner_a);
    let access_a = Arc::new(DmaMemoryAccess::default());
    let (dev_a, tracker_a) = translated_device(Some(physical + 0xfff), segment(0x2000, 64));
    let binding_a = dev_a
        .bind_shared(
            modeled_pages(&runs, 64, owner_a, access_a.clone()),
            DmaDirection::ToDevice,
        )
        .unwrap();

    let owner_b = Arc::new([0u8; 0x1000]);
    let weak_b = Arc::downgrade(&owner_b);
    let access_b = Arc::new(DmaMemoryAccess::default());
    let (dev_b, tracker_b) = translated_device(Some(physical + 0xfff), segment(0x2000, 64));
    tracker_b.replay_shared_binding(binding_a);
    assert!(matches!(
        dev_b.bind_shared(
            modeled_pages(&runs, 64, owner_b, access_b.clone()),
            DmaDirection::ToDevice,
        ),
        Err(DmaAccessError::WrongOwner)
    ));
    assert!(weak_a.upgrade().is_none(), "binding A released once");
    assert!(weak_b.upgrade().is_none(), "binding B was not published");
    assert_eq!(tracker_a.quarantined_shared_count(), 0);
    assert_eq!(tracker_b.quarantined_shared_count(), 0);
    assert!(access_a.try_cpu_access().is_ok());
    assert!(access_b.try_cpu_access().is_ok());

    // Same gate, different direction or request ID must also be rejected.
    let same_gate = Arc::new(DmaMemoryAccess::default());
    let shared_owner = Arc::new([0u8; 0x1000]);
    let (dev_c, tracker_c) = translated_device(Some(physical + 0xfff), segment(0x3000, 64));
    let cached = dev_c
        .bind_shared(
            modeled_pages(&runs, 64, shared_owner.clone(), same_gate.clone()),
            DmaDirection::ToDevice,
        )
        .unwrap();
    tracker_c.replay_shared_binding(cached);
    assert!(matches!(
        dev_c.bind_shared(
            modeled_pages(&runs, 64, shared_owner.clone(), same_gate.clone()),
            DmaDirection::FromDevice,
        ),
        Err(DmaAccessError::WrongOwner)
    ));
    assert!(same_gate.try_cpu_access().is_ok());
}

#[test]
fn quarantine_backings_terminally_blocks_other_devices_and_cpu() {
    let physical = 0x1_0000_0000;
    let gate = Arc::new(DmaMemoryAccess::default());
    let (dev_a, _) = translated_device(Some(physical + 0xfff), segment(0x2000, 64));
    let (dev_b, _) = translated_device(Some(physical + 0xfff), segment(0x3000, 64));
    let view_a = shared_gate_view(&dev_a, gate.clone(), segment(0x2000, 64));
    let view_b = shared_gate_view(&dev_b, gate.clone(), segment(0x3000, 64));
    let mut pool_a = DmaAccessPool::new(dev_a, nz(1)).unwrap();
    let mut pool_b = DmaAccessPool::new(dev_b, nz(1)).unwrap();

    let lease_a = pool_a
        .begin_access(&view_a, DmaDirection::ToDevice)
        .unwrap();
    pool_a.quarantine_backings();
    // Idempotent second call must keep the terminal state intact.
    pool_a.quarantine_backings();

    assert!(matches!(
        pool_b.begin_access(&view_b, DmaDirection::ToDevice),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(
        gate.try_cpu_access(),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(!view_a.is_unique(), "in-flight pool lease retains a clone");
    let q_handle = view_a.quarantine_handle();
    assert!(q_handle.is_quarantined());

    // Retiring the original lease after terminal quarantine must never clear the gate.
    // SAFETY: test model has no real hardware.
    unsafe { pool_a.retire_after_stop(&lease_a) }.unwrap();
    assert!(view_a.is_unique());
    assert!(matches!(
        pool_b.begin_access(&view_b, DmaDirection::ToDevice),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(
        gate.try_cpu_access(),
        Err(DmaAccessError::Quarantined)
    ));
}

fn window(phys: u64, dma: u64) -> DirectWindow {
    DirectWindow::new(
        DmaPhysAddr::new(phys),
        DmaAddr::from(dma),
        NonZeroU64::new(0x1000).unwrap(),
    )
    .unwrap()
}

fn run(phys: u64) -> DmaPhysRun {
    DmaPhysRun {
        start: DmaPhysAddr::new(phys),
        len: nz(0x1000),
    }
}

fn nz(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap()
}

fn modeled_pages(
    runs: &[DmaPhysRun],
    len: usize,
    owner: Arc<dyn Send + Sync>,
    access: Arc<DmaMemoryAccess>,
) -> SharedPages {
    // SAFETY: In this model physical addresses identify spans of initialized,
    // immutable storage retained by the owner. Each run has distinct backing,
    // including padding, and no real hardware sees the addresses.
    unsafe {
        SharedPages::new(
            runs.into(),
            nz(len),
            CpuMemoryType::WriteBack,
            owner,
            access,
        )
    }
    .unwrap()
}

fn shared_gate_view(
    device: &DeviceDma,
    gate: Arc<DmaMemoryAccess>,
    segment: DmaSegment,
) -> DmaMapping {
    try_shared_gate_view(device, gate, segment).unwrap()
}

fn try_shared_gate_view(
    device: &DeviceDma,
    gate: Arc<DmaMemoryAccess>,
    segment: DmaSegment,
) -> Result<DmaMapping, DmaAccessError> {
    struct Backing {
        device: DeviceDma,
        gate: Arc<DmaMemoryAccess>,
        segments: [DmaSegment; 1],
    }

    // SAFETY: The test model has no real hardware and shares `gate` across all
    // views of the modeled backing.
    unsafe impl DmaMappingBacking for Backing {
        fn device(&self) -> &DeviceDma {
            &self.device
        }
        fn cpu_memory_type(&self) -> CpuMemoryType {
            CpuMemoryType::WriteBack
        }
        fn access_model(&self) -> CpuAccessModel {
            CpuAccessModel::SharedBytes
        }
        fn direction(&self) -> DmaDirection {
            DmaDirection::Bidirectional
        }
        fn segments(&self) -> &[DmaSegment] {
            &self.segments
        }
        fn access_gate(&self) -> &Arc<DmaMemoryAccess> {
            &self.gate
        }
        unsafe fn sync_for_device(&self, _direction: DmaDirection) {}
        unsafe fn sync_for_cpu(&self, _direction: DmaDirection) {}
    }

    // SAFETY: The backing belongs to `device` and exposes no Rust bytes.
    unsafe {
        DmaMapping::from_backing(
            device,
            Box::new(Backing {
                device: device.clone(),
                gate,
                segments: [segment],
            }),
        )
    }
}

fn segment(addr: u64, len: usize) -> DmaSegment {
    DmaSegment::new(DmaAddr::from(addr), nz(len))
}

fn translated_device(limit: Option<u64>, segment: DmaSegment) -> (DeviceDma, Arc<TrackingDmaOp>) {
    let domain = DmaDomainId::Translated(NonZeroU64::new(1).unwrap());
    let tracker = Arc::new(
        TrackingDmaOp::new()
            .with_domain(domain)
            .with_shared_translation(limit, segment),
    );
    let info = DmaDeviceInfo::new(
        domain,
        DmaCoherency::Coherent,
        DmaConstraints::new(u32::MAX as u64),
    );
    let device = DeviceDma::new_shared(info, tracker.clone()).unwrap();
    (device, tracker)
}
