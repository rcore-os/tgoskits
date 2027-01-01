#![cfg(all(test, any(unix, windows)))]

mod test_helpers;

#[path = "support/host_sync.rs"]
mod host_sync;
#[path = "support/shared_binding.rs"]
mod shared_binding;

use core::num::NonZeroUsize;

use dma_api::*;
use test_helpers::{
    DmaOperation, RecordingSharedStorage, SharedCacheOp, TrackingDmaOp, exclusive_backing,
    shared_backing, shared_backing_segments,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct Descriptor {
    addr: u64,
    len: u32,
    flags: u32,
}

const _: () = {
    use core::mem::{align_of, offset_of, size_of};
    assert!(size_of::<Descriptor>() == 16);
    assert!(align_of::<Descriptor>() == align_of::<u64>());
    assert!(offset_of!(Descriptor, addr) == 0);
    assert!(offset_of!(Descriptor, len) == 8);
    assert!(offset_of!(Descriptor, flags) == 12);
};

const _: () = {
    assert_dma_pod::<Descriptor>();
    assert_dma_pod::<[u8; 3]>();
    assert_dma_pod::<[u8; 48]>();
    assert_dma_pod::<[Descriptor; 3]>();
};

const fn assert_dma_pod<T: dma_api::DmaPod>() {}

fn device(dma_mask: u64, coherency: DmaCoherency, op: &'static dyn DmaOp) -> DeviceDma {
    DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            coherency,
            DmaConstraints::new(dma_mask),
        ),
        op,
    )
}

fn new_tracking_device() -> (DeviceDma, &'static TrackingDmaOp) {
    let tracker = Box::new(TrackingDmaOp::new());
    let tracker = Box::leak(tracker);
    (
        device(u64::MAX, DmaCoherency::NonCoherent, tracker),
        tracker,
    )
}

#[test]
fn coherent_device_uses_direct_allocator_mapping() {
    let tracker = Box::leak(Box::new(TrackingDmaOp::new()));
    let dev = device(u64::MAX, DmaCoherency::Coherent, tracker);

    let buffer = dev.coherent_array_zero::<u8>(64).unwrap();
    assert!(
        tracker
            .operations()
            .iter()
            .any(|op| matches!(op, DmaOperation::AllocContiguous { .. }))
    );
    assert!(
        !tracker
            .operations()
            .iter()
            .any(|op| matches!(op, DmaOperation::AllocCoherent { .. }))
    );

    tracker.clear();
    drop(buffer);
    assert!(
        tracker
            .operations()
            .iter()
            .any(|op| matches!(op, DmaOperation::DeallocContiguous { .. }))
    );
}

#[test]
fn coherent_array_access_does_not_sync_cache() {
    let (dev, tracker) = new_tracking_device();
    let mut ring = dev
        .coherent_array_zero_with_align::<Descriptor>(8, 64)
        .unwrap();

    tracker.clear();
    ring.set_cpu(
        0,
        Descriptor {
            addr: 0x1000,
            len: 16,
            flags: 1,
        },
    );
    assert_eq!(ring.read_cpu(0).unwrap().addr, 0x1000);

    assert_eq!(tracker.count_sync_alloc_for_device(), 0);
    assert_eq!(tracker.count_sync_alloc_for_cpu(), 0);
}

#[test]
fn contiguous_array_cpu_accessors_do_not_sync_cache() {
    let (dev, tracker) = new_tracking_device();
    let mut buff = dev
        .contiguous_array_zero_with_align::<u32>(16, 64, DmaDirection::ToDevice)
        .unwrap();

    tracker.clear();
    buff.set_cpu(3, 0xA5A5_A5A5);
    assert_eq!(tracker.count_sync_alloc_for_device(), 0);
    assert_eq!(tracker.count_sync_alloc_for_cpu(), 0);

    buff.prepare_for_device(3 * size_of::<u32>()..4 * size_of::<u32>());
    assert_eq!(tracker.count_sync_alloc_for_device(), 1);
    assert_eq!(tracker.count_sync_alloc_for_cpu(), 0);

    let ops = tracker.operations();
    assert!(ops.iter().any(|op| matches!(
        op,
        DmaOperation::SyncAllocForDevice {
            size: 4,
            direction: DmaDirection::ToDevice,
            ..
        }
    )));
}

#[test]
fn contiguous_box_supports_cpu_sync() {
    let (dev, tracker) = new_tracking_device();
    let mut status = dev
        .contiguous_box_zero_with_align::<Descriptor>(64, DmaDirection::FromDevice)
        .unwrap();

    tracker.clear();
    status.write_cpu(Descriptor {
        addr: 0,
        len: 0,
        flags: 0,
    });
    status.complete_for_cpu();

    assert_eq!(tracker.count_sync_alloc_for_device(), 0);
    assert_eq!(tracker.count_sync_alloc_for_cpu(), 1);
}

#[test]
fn streaming_map_has_explicit_device_and_cpu_sync() {
    let tracker = Box::new(TrackingDmaOp::new().with_next_dma_addr(0x4000));
    let tracker = Box::leak(tracker);
    let dev = device(u64::MAX, DmaCoherency::NonCoherent, tracker);
    let mut backing = [0u8; 128];
    let map = dev
        .map_streaming_slice(&mut backing, 64, DmaDirection::Bidirectional)
        .unwrap();

    tracker.clear();
    map.prepare_for_device(0..map.bytes_len());
    map.complete_for_cpu(0..map.bytes_len());
    drop(map);

    assert_eq!(tracker.count_sync_map_for_device(), 1);
    assert_eq!(tracker.count_sync_map_for_cpu(), 1);
    assert!(
        tracker
            .operations()
            .iter()
            .any(|op| matches!(op, DmaOperation::UnmapStreaming { size: 128 }))
    );
}

#[test]
fn streaming_map_for_device_syncs_after_mapping() {
    let tracker = Box::new(TrackingDmaOp::new().with_next_dma_addr(0x4000));
    let tracker = Box::leak(tracker);
    let dev = device(u64::MAX, DmaCoherency::NonCoherent, tracker);
    let mut backing = [0u8; 128];

    tracker.clear();
    let map = dev
        .map_streaming_slice_for_device(&mut backing, 64, DmaDirection::FromDevice)
        .unwrap();

    assert_eq!(tracker.count_sync_map_for_device(), 1);
    assert_eq!(tracker.count_sync_map_for_cpu(), 0);
    assert!(tracker.operations().iter().any(|op| matches!(
        op,
        DmaOperation::SyncMapForDevice {
            size: 128,
            direction: DmaDirection::FromDevice,
            ..
        }
    )));
    drop(map);
}

#[test]
fn streaming_write_for_device_syncs_after_cpu_write() {
    let tracker = Box::new(TrackingDmaOp::new().with_next_dma_addr(0x4000));
    let tracker = Box::leak(tracker);
    let dev = device(u64::MAX, DmaCoherency::NonCoherent, tracker);
    let mut backing = [0u8; 16];
    let mut map = dev
        .map_streaming_slice(&mut backing, 4, DmaDirection::ToDevice)
        .unwrap();

    tracker.clear();
    map.write_for_device(4, |data| data.copy_from_slice(&[1, 2, 3, 4]));

    assert_eq!(map.read_cpu(0), Some(1));
    assert_eq!(tracker.count_sync_map_for_device(), 1);
    assert!(tracker.operations().iter().any(|op| matches!(
        op,
        DmaOperation::SyncMapForDevice {
            size: 4,
            direction: DmaDirection::ToDevice,
            ..
        }
    )));
}

#[test]
fn streaming_read_from_device_syncs_before_cpu_read_and_copies_bounce_buffer() {
    let tracker = Box::new(TrackingDmaOp::new().with_next_dma_addr(0x80));
    let tracker = Box::leak(tracker);
    let dev = device(0xff, DmaCoherency::NonCoherent, tracker);
    let mut backing = [1u8; 16];
    let len = backing.len();
    let map = dev
        .map_streaming_slice(&mut backing, 16, DmaDirection::FromDevice)
        .unwrap();

    assert!(map.bounce_ptr().is_some());
    unsafe {
        map.bounce_ptr().unwrap().as_ptr().write_bytes(0x5a, len);
    }

    tracker.clear();
    let first = map.read_from_device(4, |data| data[0]);

    assert_eq!(first, 0x5a);
    assert_eq!(map.read_cpu(0), Some(0x5a));
    assert_eq!(tracker.count_sync_map_for_cpu(), 1);
    assert!(tracker.operations().iter().any(|op| matches!(
        op,
        DmaOperation::SyncMapForCpu {
            size: 4,
            direction: DmaDirection::FromDevice,
            ..
        }
    )));
}

#[test]
fn streaming_bounce_buffer_copies_back_on_cpu_sync() {
    let tracker = Box::new(TrackingDmaOp::new().with_next_dma_addr(0x80));
    let tracker = Box::leak(tracker);
    let dev = device(0xff, DmaCoherency::NonCoherent, tracker);
    let mut backing = [1u8; 16];
    let len = backing.len();
    let map = dev
        .map_streaming_slice(&mut backing, 16, DmaDirection::FromDevice)
        .unwrap();

    assert!(map.bounce_ptr().is_some());
    unsafe {
        map.bounce_ptr().unwrap().as_ptr().write_bytes(0x5a, len);
    }
    map.complete_for_cpu(0..map.bytes_len());
    drop(map);

    assert_eq!(backing, [0x5a; 16]);
}

#[test]
fn contiguous_array_high_level_accessors_sync_expected_ranges() {
    let (dev, tracker) = new_tracking_device();
    let mut tx = dev
        .contiguous_array_zero_with_align::<u8>(16, 64, DmaDirection::ToDevice)
        .unwrap();

    tracker.clear();
    tx.write_for_device(4, |data| data.copy_from_slice(&[1, 2, 3, 4]));
    assert_eq!(tracker.count_sync_alloc_for_device(), 1);
    assert!(tracker.operations().iter().any(|op| matches!(
        op,
        DmaOperation::SyncAllocForDevice {
            size: 4,
            direction: DmaDirection::ToDevice,
            ..
        }
    )));

    let mut rx = dev
        .contiguous_array_zero_with_align::<u8>(16, 64, DmaDirection::FromDevice)
        .unwrap();
    rx.copy_from_slice_cpu(&[5, 6, 7, 8]);
    tracker.clear();
    let mut out = [0u8; 4];
    rx.copy_from_device_to_slice(&mut out);
    assert_eq!(out, [5, 6, 7, 8]);
    assert_eq!(tracker.count_sync_alloc_for_cpu(), 1);
    assert!(tracker.operations().iter().any(|op| matches!(
        op,
        DmaOperation::SyncAllocForCpu {
            size: 4,
            direction: DmaDirection::FromDevice,
            ..
        }
    )));
}

#[test]
fn contiguous_box_high_level_accessors_sync_for_device_and_cpu() {
    let (dev, tracker) = new_tracking_device();
    let mut tx = dev
        .contiguous_box_zero_with_align::<Descriptor>(64, DmaDirection::ToDevice)
        .unwrap();

    tracker.clear();
    tx.write_for_device(Descriptor {
        addr: 0x1000,
        len: 64,
        flags: 1,
    });
    assert_eq!(tracker.count_sync_alloc_for_device(), 1);

    let mut rx = dev
        .contiguous_box_zero_with_align::<Descriptor>(64, DmaDirection::FromDevice)
        .unwrap();
    rx.write_cpu(Descriptor {
        addr: 0x2000,
        len: 128,
        flags: 2,
    });

    tracker.clear();
    let value = rx.read_from_device();
    assert_eq!(value.addr, 0x2000);
    assert_eq!(tracker.count_sync_alloc_for_cpu(), 1);
}

#[test]
fn allocation_rejects_backend_address_outside_mask() {
    let (dev, tracker) = new_tracking_device();
    tracker.force_next_dma_addr(0x1_0000_0000);
    let result = dev
        .with_constraints(DmaConstraints::new(u32::MAX as u64))
        .coherent_array_zero_with_align::<u8>(4096, 4096);

    assert_eq!(
        result.err(),
        Some(DmaError::AddressOutOfRange {
            addr: DmaAddr::from(0x1_0000_0000),
            max_dma_addr: u32::MAX as u64,
        })
    );
    assert_eq!(
        tracker
            .operations()
            .iter()
            .filter(|op| matches!(op, DmaOperation::DeallocCoherent { .. }))
            .count(),
        1
    );

    tracker.clear();
    tracker.fail_coherent_release();
    tracker.force_next_dma_addr(0x1_0000_0000);
    let result = dev
        .with_constraints(DmaConstraints::new(u32::MAX as u64))
        .coherent_array_zero_with_align::<u8>(4096, 4096);

    assert_eq!(result.err(), Some(DmaError::CoherentReleaseFailed));
    assert_eq!(
        tracker
            .operations()
            .iter()
            .filter(|op| matches!(op, DmaOperation::DeallocCoherent { .. }))
            .count(),
        1
    );
}

#[test]
fn coherent_try_release_reports_failure_without_retrying() {
    let (dev, tracker) = new_tracking_device();
    let buffer = dev.coherent_array_zero::<u8>(64).unwrap();
    tracker.clear();
    tracker.fail_coherent_release();

    let result = buffer.try_release();

    assert_eq!(result, Err(DmaError::CoherentReleaseFailed));
    assert_eq!(
        tracker
            .operations()
            .iter()
            .filter(|op| matches!(op, DmaOperation::DeallocCoherent { .. }))
            .count(),
        1
    );
}

#[test]
fn coherent_drop_failure_attempts_release_only_once() {
    let (dev, tracker) = new_tracking_device();
    let buffer = dev.coherent_array_zero::<u8>(64).unwrap();
    tracker.clear();
    tracker.fail_coherent_release();

    drop(buffer);

    assert_eq!(
        tracker
            .operations()
            .iter()
            .filter(|op| matches!(op, DmaOperation::DeallocCoherent { .. }))
            .count(),
        1
    );
}

#[test]
fn explicit_dma_domain_survives_constraint_updates() {
    let domain = DmaDomainId::Translated(core::num::NonZeroU64::new(0x42).unwrap());
    let tracker = std::sync::Arc::new(TrackingDmaOp::new().with_domain(domain));
    let dev = DeviceDma::new_shared(
        DmaDeviceInfo::new(
            domain,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX),
        ),
        tracker,
    )
    .unwrap();

    assert_eq!(dev.info().domain(), domain);
    assert_eq!(
        dev.with_constraints(DmaConstraints::new(u32::MAX as u64))
            .info()
            .domain(),
        domain
    );
}

#[test]
fn translated_metadata_requires_matching_backend() {
    let domain = DmaDomainId::Translated(core::num::NonZeroU64::new(0x43).unwrap());
    let info = DmaDeviceInfo::new(
        domain,
        DmaCoherency::Coherent,
        DmaConstraints::new(u64::MAX),
    );
    let direct = std::sync::Arc::new(TrackingDmaOp::new());
    assert!(matches!(
        DeviceDma::new_shared(info, direct),
        Err(DmaError::DomainMismatch {
            requested,
            backend: DmaDomainId::Direct,
        }) if requested == domain
    ));
}

#[test]
fn low_32bit_allocations_are_validated() {
    let tracker = Box::new(TrackingDmaOp::new().with_next_dma_addr(0xffff_f000));
    let tracker = Box::leak(tracker);
    let dev = device(u32::MAX as u64, DmaCoherency::NonCoherent, tracker);
    let buff = dev
        .contiguous_array_zero_with_align::<u8>(0x1000, 0x1000, DmaDirection::ToDevice)
        .unwrap();

    assert!(buff.dma_addr().as_u64() <= u32::MAX as u64);
    assert!(tracker.operations().iter().any(|op| matches!(
        op,
        DmaOperation::AllocContiguous {
            mask,
            ..
        } if *mask == u32::MAX as u64
    )));
}

#[test]
fn allocation_preserves_stricter_device_alignment() {
    let tracker = Box::leak(Box::new(TrackingDmaOp::new().with_next_dma_addr(0x1001)));
    let dev = DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX).with_align(0x1000),
        ),
        tracker,
    );

    let buffer = dev
        .contiguous_array_zero::<u8>(1, DmaDirection::ToDevice)
        .unwrap();

    assert_eq!(buffer.dma_addr().as_u64(), 0x2000);

    tracker.clear();
    let invalid = dev.with_constraints(DmaConstraints::new(u64::MAX).with_align(3));
    assert!(matches!(
        invalid.contiguous_array_zero_with_align::<u8>(1, 64, DmaDirection::ToDevice),
        Err(DmaError::LayoutError(_))
    ));
    assert!(matches!(
        invalid.coherent_array_zero_with_align::<u8>(1, 64),
        Err(DmaError::LayoutError(_))
    ));
    let mut source = [0u8; 4];
    assert!(matches!(
        dev.map_streaming_slice(&mut source, 3, DmaDirection::ToDevice),
        Err(DmaError::LayoutError(_))
    ));
    assert!(tracker.operations().is_empty());
}

#[test]
fn owned_buffer_syncs_only_at_ownership_transitions() {
    let (dev, tracker) = new_tracking_device();
    let mut tx = CpuDmaBuffer::new_zero(
        &dev,
        core::num::NonZeroUsize::new(4).unwrap(),
        1,
        DmaDirection::ToDevice,
    )
    .unwrap();
    tracker.clear();

    tx.copy_from_slice_cpu(&[1, 2, 3, 4]);
    assert_eq!(tracker.count_sync_alloc_for_device(), 0);
    let _prepared = tx.prepare_for_device();
    assert_eq!(tracker.count_sync_alloc_for_device(), 1);

    let rx = CpuDmaBuffer::new_zero(
        &dev,
        core::num::NonZeroUsize::new(4).unwrap(),
        1,
        DmaDirection::FromDevice,
    )
    .unwrap();
    let prepared = rx.prepare_for_device();
    let in_flight = unsafe { prepared.into_in_flight() };
    tracker.clear();
    let completed = unsafe { in_flight.complete_after_quiesce() };
    assert_eq!(tracker.count_sync_alloc_for_cpu(), 1);
    let mut output = [0; 4];
    completed.copy_to_slice_cpu(&mut output);
    assert_eq!(tracker.count_sync_alloc_for_cpu(), 1);
}

#[test]
fn device_scope_distinguishes_capabilities_with_identical_metadata() {
    let tracker: &'static TrackingDmaOp = Box::leak(Box::new(TrackingDmaOp::new()));
    // Both capabilities share one backend and declare the same device.
    let first = device(u64::MAX, DmaCoherency::NonCoherent, tracker);
    let second = device(u64::MAX, DmaCoherency::NonCoherent, tracker);
    assert_eq!(first.info(), second.info());

    assert!(first.same_scope(&first.clone()));
    // The fixture hands out 0x1000-based addresses, far below this mask, so the
    // narrowed capability still allocates from the same backend.
    let narrowed = first.with_constraints(DmaConstraints::new(u32::MAX as u64));
    assert!(first.same_scope(&narrowed));
    assert!(!first.same_scope(&second));

    let first_array = first
        .contiguous_array_zero::<u8>(64, DmaDirection::ToDevice)
        .unwrap();
    let second_array = second
        .contiguous_array_zero::<u8>(64, DmaDirection::ToDevice)
        .unwrap();
    assert!(first_array.belongs_to(&first));
    assert!(first_array.belongs_to(&narrowed));
    assert!(!first_array.belongs_to(&second));
    assert!(!second_array.belongs_to(&first));

    // The prepared request keeps the owner of its real backing, so a capability
    // rebuilt from identical request metadata cannot claim it.
    let prepared = CpuDmaBuffer::new_zero(
        &narrowed,
        core::num::NonZeroUsize::new(32).unwrap(),
        64,
        DmaDirection::ToDevice,
    )
    .unwrap()
    .prepare_for_device();
    assert!(prepared.belongs_to(&narrowed));
    assert!(prepared.belongs_to(&first));
    assert!(!prepared.belongs_to(&second));
}

#[test]
fn streaming_map_rejects_backend_address_outside_mask() {
    let (dev, tracker) = new_tracking_device();
    let mut backing = [0u8; 128];
    tracker.force_next_dma_addr(0x1_0000_0000);

    let result = dev
        .with_constraints(DmaConstraints::new(u32::MAX as u64))
        .map_streaming_slice(&mut backing, 64, DmaDirection::FromDevice);

    assert_eq!(
        result.err(),
        Some(DmaError::AddressOutOfRange {
            addr: DmaAddr::from(0x1_0000_0000),
            max_dma_addr: u32::MAX as u64,
        })
    );
    assert_eq!(
        tracker
            .operations()
            .iter()
            .filter(|op| matches!(op, DmaOperation::UnmapStreaming { .. }))
            .count(),
        1
    );
}

#[test]
fn pool_reuses_contiguous_buffers_without_implicit_zeroing() {
    let (dev, tracker) = new_tracking_device();
    let pool = dma_api::ContiguousBufferPool::new_fixed(
        dev.clone(),
        core::alloc::Layout::from_size_align(64, 64).unwrap(),
        DmaDirection::ToDevice,
        1,
    )
    .unwrap();

    {
        let mut buff = pool.alloc().unwrap();
        unsafe {
            buff.as_mut_slice_cpu()[0] = 0x7e;
        }
    }

    tracker.clear();
    let buff = pool.alloc().unwrap();
    assert_eq!(buff.as_slice_cpu()[0], 0x7e);
    assert_eq!(tracker.count_sync_alloc_for_device(), 0);
    assert_eq!(tracker.count_sync_alloc_for_cpu(), 0);
}

fn shared_pool(dev: &DeviceDma) -> DmaAccessPool {
    DmaAccessPool::new(dev.clone(), core::num::NonZeroUsize::new(4).unwrap()).unwrap()
}

#[test]
fn shared_device_reads_share_the_storage_while_writes_keep_it_alone() {
    let (dev, _) = new_tracking_device();
    let storage = RecordingSharedStorage::new(4096, CpuMemoryType::WriteBack);
    let mut first_pool = shared_pool(&dev);
    let mut second_pool = shared_pool(&dev);
    let mut write_pool = shared_pool(&dev);

    let first = unsafe {
        first_pool.import_mapping(shared_backing(&dev, &storage, DmaDirection::ToDevice))
    }
    .unwrap();
    let second = unsafe {
        second_pool.import_mapping(shared_backing(&dev, &storage, DmaDirection::ToDevice))
    }
    .unwrap();
    let write = unsafe {
        write_pool.import_mapping(shared_backing(&dev, &storage, DmaDirection::FromDevice))
    }
    .unwrap();

    let first_id = first_pool
        .begin_access(&first, DmaDirection::ToDevice)
        .unwrap();
    let first_repeat = first_pool
        .begin_access(&first, DmaDirection::ToDevice)
        .unwrap();
    assert_eq!(
        storage.cache_ops(),
        vec![SharedCacheOp::ForDevice(DmaDirection::ToDevice); 2],
        "a second read of one mapping reuses the reservation but still cleans the writes a live \
         userspace alias may make"
    );
    let second_id = second_pool
        .begin_access(&second, DmaDirection::ToDevice)
        .unwrap();
    assert_eq!(
        storage.cache_ops(),
        vec![SharedCacheOp::ForDevice(DmaDirection::ToDevice); 3],
        "every new shared device read cleans before its address is published"
    );

    // A write of the same real storage conflicts with both readers, even
    // through another pool and another mapping.
    assert!(matches!(
        write_pool.begin_access(&write, DmaDirection::FromDevice),
        Err(DmaAccessError::Busy)
    ));

    // Readers stop independently: one stop must not release the other, and a
    // device read runs no read-back maintenance.
    unsafe { first_pool.retire_after_stop(&first_id) }.unwrap();
    assert!(matches!(
        write_pool.begin_access(&write, DmaDirection::FromDevice),
        Err(DmaAccessError::Busy)
    ));
    unsafe { first_pool.retire_after_stop(&first_repeat) }.unwrap();
    assert!(matches!(
        write_pool.begin_access(&write, DmaDirection::FromDevice),
        Err(DmaAccessError::Busy)
    ));
    assert_eq!(storage.cache_ops().len(), 3);
    unsafe { second_pool.retire_after_stop(&second_id) }.unwrap();

    // The write epoch runs only after the last reader stopped, and ending it
    // hands the bytes back to the CPU.
    let write_id = write_pool
        .begin_access(&write, DmaDirection::FromDevice)
        .unwrap();
    assert_eq!(
        storage.cache_ops().last(),
        Some(&SharedCacheOp::ForDevice(DmaDirection::FromDevice))
    );
    unsafe { write_pool.retire_after_stop(&write_id) }.unwrap();
    assert_eq!(
        storage.cache_ops().last(),
        Some(&SharedCacheOp::ForCpu(DmaDirection::FromDevice))
    );

    // The storage accepts a later access again instead of staying busy.
    let next_id = first_pool
        .begin_access(&first, DmaDirection::ToDevice)
        .unwrap();
    unsafe { first_pool.retire_after_stop(&next_id) }.unwrap();
}

#[test]
fn exclusive_cpu_access_model_does_not_share_device_readers() {
    let (dev, _) = new_tracking_device();
    let storage = RecordingSharedStorage::new(256, CpuMemoryType::WriteBack);
    let mut first_pool = shared_pool(&dev);
    let mut second_pool = shared_pool(&dev);
    let first = unsafe {
        first_pool.import_mapping(exclusive_backing(&dev, &storage, DmaDirection::ToDevice))
    }
    .unwrap();
    let second = unsafe {
        second_pool.import_mapping(exclusive_backing(&dev, &storage, DmaDirection::ToDevice))
    }
    .unwrap();

    let first_id = first_pool
        .begin_access(&first, DmaDirection::ToDevice)
        .unwrap();
    assert!(matches!(
        second_pool.begin_access(&second, DmaDirection::ToDevice),
        Err(DmaAccessError::Busy)
    ));
    unsafe { first_pool.retire_after_stop(&first_id).unwrap() };
}

#[test]
fn shared_maintenance_runs_only_for_write_back_bytes_on_a_non_coherent_device() {
    for (coherency, cpu_memory_type) in [
        (DmaCoherency::Coherent, CpuMemoryType::WriteBack),
        (DmaCoherency::Coherent, CpuMemoryType::NonCacheable),
        (DmaCoherency::NonCoherent, CpuMemoryType::NonCacheable),
    ] {
        let tracker = Box::leak(Box::new(TrackingDmaOp::new()));
        let dev = device(u64::MAX, coherency, tracker);
        let storage = RecordingSharedStorage::new(256, cpu_memory_type);
        let mut pool =
            DmaAccessPool::new(dev.clone(), core::num::NonZeroUsize::new(2).unwrap()).unwrap();
        let mapping = unsafe {
            pool.import_mapping(shared_backing(&dev, &storage, DmaDirection::Bidirectional))
        }
        .unwrap();

        let id = pool
            .begin_access(&mapping, DmaDirection::FromDevice)
            .unwrap();
        unsafe { pool.retire_after_stop(&id) }.unwrap();

        assert!(
            storage.cache_ops().is_empty(),
            "{coherency:?} memory of type {cpu_memory_type:?} needs no streaming maintenance"
        );
    }
}

#[test]
fn imported_mapping_respects_the_device_segment_limit() {
    let (dev, _) = new_tracking_device();
    let storage = RecordingSharedStorage::new(256, CpuMemoryType::NonCacheable);
    // One mapping of the same real bytes, split into two device segments.
    let segments = storage.split_segments();

    let one_segment = dev.with_constraints(
        dev.info()
            .constraints()
            .with_max_segments(core::num::NonZeroUsize::new(1).unwrap()),
    );
    let mut narrow_pool = DmaAccessPool::new(
        one_segment.clone(),
        core::num::NonZeroUsize::new(1).unwrap(),
    )
    .unwrap();
    let rejected = unsafe {
        narrow_pool.import_mapping(shared_backing_segments(
            &one_segment,
            &storage,
            DmaDirection::ToDevice,
            segments.clone(),
        ))
    };
    assert!(matches!(
        rejected,
        Err(DmaAccessError::TooManySegments { actual: 2, max: 1 })
    ));

    let room_for_two = dev.with_constraints(
        dev.info()
            .constraints()
            .with_max_segments(core::num::NonZeroUsize::new(2).unwrap()),
    );
    let mut pool = DmaAccessPool::new(
        room_for_two.clone(),
        core::num::NonZeroUsize::new(1).unwrap(),
    )
    .unwrap();
    let mapping = unsafe {
        pool.import_mapping(shared_backing_segments(
            &room_for_two,
            &storage,
            DmaDirection::ToDevice,
            segments.clone(),
        ))
    }
    .unwrap();
    let id = pool.begin_access(&mapping, DmaDirection::ToDevice).unwrap();
    assert_eq!(
        pool.segments(&id).unwrap(),
        &segments[..],
        "a mapping within the limit keeps both real device segments"
    );
    unsafe { pool.retire_after_stop(&id) }.unwrap();
    assert!(matches!(
        narrow_pool.begin_access(&mapping, DmaDirection::ToDevice),
        Err(DmaAccessError::TooManySegments { actual: 2, max: 1 })
    ));
    assert!(matches!(
        narrow_pool.prepare_batch(&[(&mapping, DmaDirection::ToDevice)]),
        Err(DmaAccessError::TooManySegments { actual: 2, max: 1 })
    ));
    assert_eq!(narrow_pool.records().len(), 0);

    // A device without a segment bound keeps accepting multi-segment imports.
    let unbounded_pool =
        DmaAccessPool::new(dev.clone(), core::num::NonZeroUsize::new(1).unwrap()).unwrap();
    let unbounded = unsafe {
        unbounded_pool.import_mapping(shared_backing_segments(
            &dev,
            &storage,
            DmaDirection::ToDevice,
            segments,
        ))
    }
    .unwrap();
    assert_eq!(unbounded.len().get(), 256);
}

#[test]
fn shared_import_accepts_only_the_capability_that_owns_the_bytes() {
    let tracker: &'static TrackingDmaOp = Box::leak(Box::new(TrackingDmaOp::new()));
    // Two capabilities over one backend with identical metadata are still two
    // devices.
    let first = device(u64::MAX, DmaCoherency::NonCoherent, tracker);
    let second = device(u64::MAX, DmaCoherency::NonCoherent, tracker);
    assert_eq!(first.info(), second.info());
    let storage = RecordingSharedStorage::new(256, CpuMemoryType::NonCacheable);
    let mut pool =
        DmaAccessPool::new(first.clone(), core::num::NonZeroUsize::new(2).unwrap()).unwrap();

    // The bytes were established for `first`, so a view reporting `second` is
    // not adopted even though domain, coherency and constraints all agree.
    let rejected =
        unsafe { pool.import_mapping(shared_backing(&second, &storage, DmaDirection::ToDevice)) };
    assert!(matches!(rejected, Err(DmaAccessError::WrongOwner)));

    // The owning capability is accepted, including a view with narrower
    // constraints: both name the same device.
    let narrowed = first.with_constraints(
        first
            .info()
            .constraints()
            .with_max_segments(core::num::NonZeroUsize::new(1).unwrap()),
    );
    let accepted =
        unsafe { pool.import_mapping(shared_backing(&narrowed, &storage, DmaDirection::ToDevice)) }
            .unwrap();
    let id = pool
        .begin_access(&accepted, DmaDirection::ToDevice)
        .unwrap();
    assert_eq!(pool.segments(&id).unwrap(), &[storage.segment()][..]);
    unsafe { pool.retire_after_stop(&id) }.unwrap();
}

#[test]
fn shared_mapping_never_exposes_rust_bytes() {
    let (dev, _) = new_tracking_device();
    let storage = RecordingSharedStorage::new(64, CpuMemoryType::NonCacheable);
    let pool = shared_pool(&dev);
    let mapping =
        unsafe { pool.import_mapping(shared_backing(&dev, &storage, DmaDirection::ToDevice)) }
            .unwrap();

    assert!(matches!(
        mapping.with_cpu_bytes(|bytes| bytes.len()),
        Err(DmaAccessError::CpuAccessUnsupported)
    ));
}

#[test]
fn batch_deduplicates_mapping_handles_and_unites_device_directions() {
    let (dev, _) = new_tracking_device();
    let storage = RecordingSharedStorage::new(64, CpuMemoryType::WriteBack);
    let other_storage = RecordingSharedStorage::new(64, CpuMemoryType::WriteBack);
    let mut pool = DmaAccessPool::new(dev.clone(), NonZeroUsize::new(2).unwrap()).unwrap();
    let mapping = shared_view(&dev, &storage, DmaDirection::Bidirectional);
    let other = shared_view(&dev, &other_storage, DmaDirection::ToDevice);
    let clone = mapping.clone();
    let prepared = pool
        .prepare_batch(&[
            (&mapping, DmaDirection::ToDevice),
            (&other, DmaDirection::ToDevice),
            (&clone, DmaDirection::FromDevice),
        ])
        .unwrap();
    assert_eq!(prepared.segments(0).unwrap(), &[storage.segment()]);
    assert_eq!(prepared.segments(1).unwrap(), &[other_storage.segment()]);
    assert_eq!(prepared.segments(2).unwrap(), prepared.segments(0).unwrap());
    assert!(matches!(
        prepared.segments(3),
        Err(DmaAccessError::InvalidArgument(_))
    ));

    let published = prepared.publish().unwrap();
    assert_eq!(pool.records().len(), 2);
    assert_eq!(
        pool.records().next().unwrap().direction(),
        DmaDirection::Bidirectional
    );
    // SAFETY: The test has no DMA hardware and never submits this batch.
    unsafe { pool.retire_batch_after_stop(published) }.unwrap();
    assert_eq!(pool.records().len(), 0);
    assert_eq!(
        storage.cache_ops(),
        [
            SharedCacheOp::ForDevice(DmaDirection::Bidirectional),
            SharedCacheOp::ForCpu(DmaDirection::Bidirectional)
        ]
    );
    assert_eq!(
        other_storage.cache_ops(),
        [SharedCacheOp::ForDevice(DmaDirection::ToDevice)]
    );
}

#[test]
fn batch_rejects_bad_views_and_capacity_before_cache_handover() {
    let (dev, tracker) = new_tracking_device();
    let storage = RecordingSharedStorage::new(64, CpuMemoryType::WriteBack);
    let other_storage = RecordingSharedStorage::new(64, CpuMemoryType::WriteBack);
    let foreign = device(u64::MAX, DmaCoherency::NonCoherent, tracker);
    let mut pool = DmaAccessPool::new(dev.clone(), NonZeroUsize::new(1).unwrap()).unwrap();
    let first = shared_view(&dev, &storage, DmaDirection::ToDevice);
    let same_storage = shared_view(&dev, &storage, DmaDirection::ToDevice);
    let second = shared_view(&dev, &other_storage, DmaDirection::ToDevice);
    let wrong_device = shared_view(&foreign, &other_storage, DmaDirection::ToDevice);
    assert!(first.shares_access_gate(&same_storage));
    assert!(!first.shares_access_gate(&second));
    let try_matching_view = |pool: &mut DmaAccessPool, view: &DmaMapping| {
        pool.prepare_batch(&[
            (&first, DmaDirection::ToDevice),
            (view, DmaDirection::ToDevice),
        ])
        .map(drop)
    };
    assert!(matches!(
        try_matching_view(&mut pool, &same_storage),
        Err(DmaAccessError::InvalidArgument(_))
    ));
    assert!(matches!(
        try_matching_view(&mut pool, &wrong_device),
        Err(DmaAccessError::WrongOwner)
    ));
    assert!(matches!(
        try_matching_view(&mut pool, &second),
        Err(DmaAccessError::Full)
    ));
    assert!(matches!(
        pool.prepare_batch(&[
            (&first, DmaDirection::ToDevice),
            (&first, DmaDirection::FromDevice)
        ]),
        Err(DmaAccessError::Direction { .. })
    ));
    assert_eq!(pool.records().len(), 0);
    assert!(storage.cache_ops().is_empty());
    assert!(other_storage.cache_ops().is_empty());
}

#[test]
fn batch_rolls_back_prepared_writes_without_invalidating_or_releasing_other_work() {
    let (dev, _) = new_tracking_device();
    let storage = RecordingSharedStorage::new(64, CpuMemoryType::WriteBack);
    let reserved = RecordingSharedStorage::new(64, CpuMemoryType::WriteBack);
    let mut pool = shared_pool(&dev);
    let write = shared_view(&dev, &storage, DmaDirection::FromDevice);
    let existing = shared_view(&dev, &reserved, DmaDirection::Bidirectional);
    let id = pool
        .begin_access(&existing, DmaDirection::ToDevice)
        .unwrap();
    assert!(matches!(
        pool.prepare_batch(&[
            (&write, DmaDirection::FromDevice),
            (&existing, DmaDirection::FromDevice)
        ]),
        Err(DmaAccessError::Busy)
    ));
    assert_eq!(pool.records().len(), 1);
    assert_eq!(pool.segments(&id).unwrap(), &[reserved.segment()]);

    let prepared = pool
        .prepare_batch(&[(&write, DmaDirection::FromDevice)])
        .unwrap();
    drop(prepared);
    assert_eq!(pool.records().len(), 1);
    assert_eq!(
        storage.cache_ops(),
        [SharedCacheOp::ForDevice(DmaDirection::FromDevice); 2]
    );
    assert_eq!(
        reserved.cache_ops(),
        [SharedCacheOp::ForDevice(DmaDirection::ToDevice)]
    );
    // SAFETY: The test never submits either access to hardware.
    unsafe { pool.retire_after_stop(&id) }.unwrap();
}

#[test]
fn published_batch_is_scoped_to_its_generation_and_loss_keeps_records_pinned() {
    let (dev, _) = new_tracking_device();
    let storage = RecordingSharedStorage::new(64, CpuMemoryType::WriteBack);
    let other_storage = RecordingSharedStorage::new(64, CpuMemoryType::WriteBack);
    let mapping = shared_view(&dev, &storage, DmaDirection::FromDevice);
    let other = shared_view(&dev, &other_storage, DmaDirection::FromDevice);
    let mut pool = shared_pool(&dev);
    let mut replacement = shared_pool(&dev);
    let published = pool
        .prepare_batch(&[(&mapping, DmaDirection::FromDevice)])
        .unwrap()
        .publish()
        .unwrap();
    let replacement_batch = replacement
        .prepare_batch(&[(&other, DmaDirection::FromDevice)])
        .unwrap()
        .publish()
        .unwrap();
    assert_eq!(
        pool.records().next().unwrap().id().generation(),
        replacement.records().next().unwrap().id().generation()
    );

    // SAFETY: No real device can observe this batch, including on failure.
    let error = unsafe { replacement.retire_batch_after_stop(published) }.unwrap_err();
    assert!(matches!(error.error(), DmaAccessError::WrongOwner));
    let (reason, published) = error.into_parts();
    assert!(matches!(reason, DmaAccessError::WrongOwner));
    assert_eq!(pool.records().len(), 1);
    assert_eq!(replacement.records().len(), 1);
    {
        let _lost = replacement_batch;
    }
    assert!(matches!(
        pool.begin_access(&mapping, DmaDirection::FromDevice),
        Err(DmaAccessError::Busy)
    ));
    assert!(matches!(
        replacement.begin_access(&other, DmaDirection::FromDevice),
        Err(DmaAccessError::Busy)
    ));
    assert_eq!(storage.cache_ops().len(), 1);
    assert_eq!(other_storage.cache_ops().len(), 1);

    // SAFETY: Retry with the issuing pool; no DMA was ever submitted.
    unsafe { pool.retire_batch_after_stop(published) }.unwrap();
    assert_eq!(pool.records().len(), 0);
    assert_eq!(storage.cache_ops().len(), 2);
    assert_eq!(replacement.records().len(), 1);

    replacement.quarantine();
    let record = replacement.records().next().unwrap();
    assert_eq!(record.state(), DmaAccessState::Quarantined);
    let id = record.id().clone();
    // SAFETY: Simulated device-wide stop: no address was ever submitted.
    unsafe { replacement.retire_after_stop(&id) }.unwrap();
    assert_eq!(replacement.records().len(), 0);
}

fn shared_view(
    dev: &DeviceDma,
    storage: &std::sync::Arc<RecordingSharedStorage>,
    direction: DmaDirection,
) -> DmaMapping {
    // SAFETY: The helper retains the actual storage and access gate, presents
    // this device's test view, and no real hardware can reach it.
    unsafe { DmaMapping::from_backing(dev, shared_backing(dev, storage, direction)) }.unwrap()
}

#[test]
fn owned_leases_stay_exclusive_and_quarantine_keeps_retirement() {
    let (dev, tracker) = new_tracking_device();
    let mut pool = DmaAccessPool::new(dev, core::num::NonZeroUsize::new(4).unwrap()).unwrap();
    let mapping = pool
        .allocate_mapping(
            core::num::NonZeroUsize::new(64).unwrap(),
            64,
            DmaDirection::ToDevice,
        )
        .unwrap();

    tracker.clear();
    let first = pool.begin_access(&mapping, DmaDirection::ToDevice).unwrap();
    let second = pool.begin_access(&mapping, DmaDirection::ToDevice).unwrap();
    assert_eq!(
        tracker.count_sync_alloc_for_device(),
        1,
        "one read epoch prepares the owned mapping once"
    );
    assert!(matches!(
        mapping.with_cpu_bytes(|bytes| bytes.len()),
        Err(DmaAccessError::Busy)
    ));

    unsafe { pool.retire_after_stop(&first) }.unwrap();
    assert!(matches!(
        mapping.with_cpu_bytes(|bytes| bytes.len()),
        Err(DmaAccessError::Busy)
    ));

    unsafe { pool.retire_after_stop(&second) }.unwrap();
    assert_eq!(mapping.with_cpu_bytes(|bytes| bytes.len()).unwrap(), 64);

    let quarantined = pool.begin_access(&mapping, DmaDirection::ToDevice).unwrap();
    pool.quarantine();
    assert!(matches!(
        pool.segments(&quarantined),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(
        pool.begin_access(&mapping, DmaDirection::ToDevice),
        Err(DmaAccessError::Closed)
    ));
    unsafe { pool.retire_after_stop(&quarantined) }.unwrap();
    assert_eq!(mapping.with_cpu_bytes(|bytes| bytes.len()).unwrap(), 64);
}

#[test]
fn non_coherent_without_cache_ops_rejects_write_back_before_backend_and_keeps_coherent_alloc() {
    let op = Box::leak(Box::new(NoCacheDmaOp(TrackingDmaOp::new())));
    let dev = device(u64::MAX, DmaCoherency::NonCoherent, op);
    assert_eq!(dev.cache_support(), CacheSupport::Unavailable);

    assert!(matches!(
        dev.contiguous_array_zero::<u8>(64, DmaDirection::ToDevice),
        Err(DmaError::Unsupported(_))
    ));
    let mut backing = [0u8; 16];
    assert!(matches!(
        dev.map_streaming_slice(&mut backing, 16, DmaDirection::ToDevice),
        Err(DmaError::Unsupported(_))
    ));
    assert!(op.0.operations().is_empty());

    let coherent = dev.coherent_array_zero::<u8>(64).unwrap();
    assert!(
        op.0.operations()
            .iter()
            .any(|entry| matches!(entry, DmaOperation::AllocCoherent { size: 64, .. }))
    );
    op.0.clear();
    drop(coherent);
    assert!(
        op.0.operations()
            .iter()
            .any(|entry| matches!(entry, DmaOperation::DeallocCoherent { size: 64 }))
    );
}

struct NoCacheDmaOp(TrackingDmaOp);

// SAFETY: Delegates allocation ownership and lifetime guarantees to TrackingDmaOp.
unsafe impl DmaAllocation for NoCacheDmaOp {
    fn page_size(&self) -> usize {
        self.0.page_size()
    }

    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unsafe { self.0.alloc_contiguous(constraints, layout) }
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { self.0.dealloc_contiguous(handle) }
    }

    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unsafe { self.0.alloc_coherent(constraints, layout) }
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { self.0.dealloc_coherent(handle) }
    }
}

// SAFETY: Delegates streaming mapping ownership and bounce lifetime to TrackingDmaOp.
unsafe impl DmaStreaming for NoCacheDmaOp {
    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        addr: core::ptr::NonNull<u8>,
        size: NonZeroUsize,
        direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        unsafe { self.0.map_streaming(constraints, addr, size, direction) }
    }

    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        unsafe { self.0.unmap_streaming(handle) }
    }
}

impl DmaBinding for NoCacheDmaOp {}

impl DmaCache for NoCacheDmaOp {}
