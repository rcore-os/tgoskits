#![cfg(all(test, any(unix, windows)))]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use dma_api::{
    CpuAccessModel, CpuMemoryType, DeviceDma, DmaAccessError, DmaAccessPool, DmaAccessState,
    DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency, DmaConstraints,
    DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaMapping, DmaMappingBacking,
    DmaMemoryAccess, DmaSegment, DmaStreaming,
};

struct CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
    static ALLOC_BYTES: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates allocation directly to `System` and updates only
// `const`-initialized thread-local counters when tracking is enabled.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = TRACKING.try_with(|tracking| {
            if tracking.get() {
                let _ = ALLOC_COUNT.try_with(|count| count.set(count.get() + 1));
                let _ = ALLOC_BYTES.try_with(|bytes| bytes.set(bytes.get() + layout.size()));
            }
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = TRACKING.try_with(|tracking| {
            if tracking.get() {
                let _ = ALLOC_COUNT.try_with(|count| count.set(count.get() + 1));
                let _ = ALLOC_BYTES.try_with(|bytes| bytes.set(bytes.get() + new_size));
            }
        });
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[test]
fn fixed_pool_warmup_performs_zero_heap_allocations() {
    let dev = new_device();
    let mut pool = DmaAccessPool::new_with_limits(dev.clone(), nz(4), nz(8), nz(2)).unwrap();
    let s1 = CountingStorage::new(64);
    let s2 = CountingStorage::new(64);
    let m1 = import_view(&pool, &dev, &s1, DmaDirection::Bidirectional);
    let m2 = import_view(&pool, &dev, &s2, DmaDirection::Bidirectional);

    let ((), allocs, bytes) = measure_allocs(|| {
        let id = pool.begin_access(&m1, DmaDirection::ToDevice).unwrap();
        let _ = pool.segments(&id).unwrap();
        // SAFETY: No hardware DMA is started in this test.
        unsafe { pool.retire_after_stop(&id) }.unwrap();

        let prepared = pool
            .prepare_batch(&[
                (&m1, DmaDirection::ToDevice),
                (&m2, DmaDirection::FromDevice),
                (&m1, DmaDirection::FromDevice),
            ])
            .unwrap();
        let _ = prepared.segments(0).unwrap();
        let _ = prepared.segments(2).unwrap();
        let published = prepared.publish().unwrap();
        let _ = pool.records().len();
        let _ = pool.stats();
        // SAFETY: No hardware DMA is started in this test.
        unsafe { pool.retire_batch_after_stop(published) }.unwrap();

        let cancelled = pool
            .prepare_batch(&[(&m1, DmaDirection::FromDevice)])
            .unwrap();
        drop(cancelled);

        let batch = pool
            .prepare_batch(&[(&m2, DmaDirection::ToDevice)])
            .unwrap()
            .publish()
            .unwrap();
        pool.quarantine();
        // SAFETY: Simulated confirmed stop in test harness.
        unsafe { pool.retire_batch_after_stop(batch) }.unwrap();
    });

    assert_eq!(allocs, 0, "fixed pool must not allocate after creation");
    assert_eq!(
        bytes, 0,
        "fixed pool must allocate zero bytes after creation"
    );
    assert!(
        m1.is_unique(),
        "scratch must not retain m1 after batch exit"
    );
    assert!(
        m2.is_unique(),
        "scratch must not retain m2 after batch exit"
    );
    let stats = pool.stats();
    assert_eq!(stats.issued_leases, 5);
    assert_eq!(stats.retired_leases, 4);
    assert_eq!(stats.cancelled_leases, 1);
    assert_eq!(stats.published_batches, 2);
    assert_eq!(stats.retired_batches, 2);
    assert_eq!(stats.cancelled_batches, 1);
    assert_pool_invariants(&pool, true);
}

#[test]
fn prepare_batch_iter_ignores_lying_len_consumes_once_and_releases_temps() {
    let dev = new_device();
    let mut pool = DmaAccessPool::new_with_limits(dev.clone(), nz(2), nz(2), nz(1)).unwrap();
    let s1 = CountingStorage::new(64);
    let s2 = CountingStorage::new(64);
    let m1 = import_view(&pool, &dev, &s1, DmaDirection::Bidirectional);
    let m2 = import_view(&pool, &dev, &s2, DmaDirection::Bidirectional);
    let same_storage_view = import_view(&pool, &dev, &s1, DmaDirection::Bidirectional);

    // Reported len (0) understates yielded items (3), which must hit input limit.
    let under_items = [
        (&m1, DmaDirection::ToDevice),
        (&m1, DmaDirection::ToDevice),
        (&m1, DmaDirection::ToDevice),
    ];
    let mut under_calls = 0usize;
    let under_iter = LyingLenIter {
        inner: under_items.iter().copied(),
        reported_len: 0,
        next_calls: &mut under_calls,
    };
    assert!(matches!(
        pool.prepare_batch_iter(under_iter),
        Err(DmaAccessError::InvalidArgument(_))
    ));
    assert_eq!(under_calls, 3);
    assert_eq!(pool.stats().rejected_input_limit, 1);
    assert!(m1.is_unique(), "rejected iter must release temp m1 ref");

    // Reported len (100) overstates yielded items (2), which must still succeed.
    let over_items = [
        (&m1, DmaDirection::ToDevice),
        (&m2, DmaDirection::FromDevice),
    ];
    let mut over_calls = 0usize;
    let over_iter = LyingLenIter {
        inner: over_items.iter().copied(),
        reported_len: 100,
        next_calls: &mut over_calls,
    };
    let batch = pool
        .prepare_batch_iter(over_iter)
        .unwrap()
        .publish()
        .unwrap();
    assert_eq!(over_calls, 3);
    // SAFETY: No hardware DMA is started in this test.
    unsafe { pool.retire_batch_after_stop(batch) }.unwrap();
    assert!(m1.is_unique());
    assert!(m2.is_unique());

    // Distinct views sharing one access gate key must still be rejected.
    assert!(matches!(
        pool.prepare_batch_iter(
            [
                (&m1, DmaDirection::ToDevice),
                (&same_storage_view, DmaDirection::ToDevice),
            ]
            .into_iter()
        ),
        Err(DmaAccessError::InvalidArgument(_))
    ));
    assert!(m1.is_unique());
    assert!(same_storage_view.is_unique());
    assert_pool_invariants(&pool, true);
}

#[test]
fn prepare_batch_iter_handles_4096_unique_mappings_with_zero_allocations() {
    const COUNT: usize = 4096;
    let dev = new_device();
    let mut pool =
        DmaAccessPool::new_with_limits(dev.clone(), nz(COUNT), nz(COUNT), nz(1)).unwrap();
    let storages: Vec<Arc<CountingStorage>> =
        (0..COUNT).map(|_| CountingStorage::new(64)).collect();
    let mappings: Vec<DmaMapping> = storages
        .iter()
        .map(|storage| import_view(&pool, &dev, storage, DmaDirection::ToDevice))
        .collect();

    let ((), allocs, bytes) = measure_allocs(|| {
        let prepared = pool
            .prepare_batch_iter(
                mappings
                    .iter()
                    .map(|mapping| (mapping, DmaDirection::ToDevice)),
            )
            .unwrap();
        let _ = prepared.segments(0).unwrap();
        let _ = prepared.segments(COUNT - 1).unwrap();
        let published = prepared.publish().unwrap();
        // SAFETY: No hardware DMA is started in this test.
        unsafe { pool.retire_batch_after_stop(published) }.unwrap();
    });

    assert_eq!(allocs, 0, "4096-entry batch must allocate zero times");
    assert_eq!(bytes, 0, "4096-entry batch must allocate zero bytes");
    assert_eq!(pool.stats().issued_leases, COUNT as u64);
    assert_eq!(pool.stats().retired_leases, COUNT as u64);
    assert!(mappings[0].is_unique());
    assert!(mappings[COUNT - 1].is_unique());
    assert_pool_invariants(&pool, true);
}

#[test]
fn input_unique_lease_and_batch_limits_are_bounded_independently() {
    let dev = new_device();
    let mut pool = DmaAccessPool::new_with_limits(dev.clone(), nz(2), nz(4), nz(1)).unwrap();
    let s1 = CountingStorage::new(64);
    let s2 = CountingStorage::new(64);
    let s3 = CountingStorage::new(64);
    let m1 = import_view(&pool, &dev, &s1, DmaDirection::Bidirectional);
    let m2 = import_view(&pool, &dev, &s2, DmaDirection::Bidirectional);
    let m3 = import_view(&pool, &dev, &s3, DmaDirection::Bidirectional);

    // Input count exceeds max_batch_inputs even though all entries share one mapping.
    assert!(matches!(
        pool.prepare_batch(&[
            (&m1, DmaDirection::ToDevice),
            (&m1, DmaDirection::ToDevice),
            (&m1, DmaDirection::ToDevice),
            (&m1, DmaDirection::ToDevice),
            (&m1, DmaDirection::ToDevice),
        ]),
        Err(DmaAccessError::InvalidArgument(_))
    ));
    assert_eq!(pool.stats().rejected_input_limit, 1);
    assert_eq!(s1.to_device_syncs(), 0);

    // Four inputs deduplicate to one unique lease and occupy the only batch slot.
    let first = pool
        .prepare_batch(&[
            (&m1, DmaDirection::ToDevice),
            (&m1, DmaDirection::ToDevice),
            (&m1, DmaDirection::ToDevice),
            (&m1, DmaDirection::ToDevice),
        ])
        .unwrap()
        .publish()
        .unwrap();
    assert_eq!(pool.stats().active_leases, 1);
    assert_eq!(pool.stats().free_leases, 1);
    assert_eq!(pool.stats().active_batches, 1);
    assert_eq!(pool.stats().free_batches, 0);

    // Batch limit rejects a second batch even though a lease slot is still free.
    assert!(matches!(
        pool.prepare_batch(&[(&m2, DmaDirection::ToDevice)]),
        Err(DmaAccessError::Full)
    ));
    assert_eq!(pool.stats().rejected_full, 1);
    assert_eq!(s2.to_device_syncs(), 0);

    // Non-batch single lease still uses the remaining free lease slot.
    let single = pool.begin_access(&m2, DmaDirection::ToDevice).unwrap();
    // SAFETY: No hardware DMA is started in this test.
    unsafe { pool.retire_after_stop(&single) }.unwrap();
    // SAFETY: No hardware DMA is started in this test.
    unsafe { pool.retire_batch_after_stop(first) }.unwrap();

    // Input count fits (3 <= 4), but unique lease count exceeds pool capacity (3 > 2).
    assert!(matches!(
        pool.prepare_batch(&[
            (&m1, DmaDirection::ToDevice),
            (&m2, DmaDirection::ToDevice),
            (&m3, DmaDirection::ToDevice),
        ]),
        Err(DmaAccessError::Full)
    ));
    assert_eq!(pool.stats().rejected_full, 2);
    assert_pool_invariants(&pool, true);
}

#[test]
fn multiple_active_batches_retire_out_of_order_and_reject_stale_or_cross_pool_ids() {
    let dev = new_device();
    let mut pool = DmaAccessPool::new_with_limits(dev.clone(), nz(2), nz(2), nz(2)).unwrap();
    let s1 = CountingStorage::new(64);
    let s2 = CountingStorage::new(64);
    let m1 = import_view(&pool, &dev, &s1, DmaDirection::Bidirectional);
    let m2 = import_view(&pool, &dev, &s2, DmaDirection::Bidirectional);

    let batch_a = pool
        .prepare_batch(&[(&m1, DmaDirection::FromDevice)])
        .unwrap()
        .publish()
        .unwrap();
    let id_a = pool.records().next().unwrap().id().clone();
    let batch_b = pool
        .prepare_batch(&[(&m2, DmaDirection::FromDevice)])
        .unwrap()
        .publish()
        .unwrap();
    let id_b = pool.records().nth(1).unwrap().id().clone();
    assert_eq!(pool.stats().active_batches, 2);
    assert_eq!(pool.stats().active_leases, 2);
    assert_eq!(id_a.slot(), 0);
    assert_eq!(id_a.generation(), 1);
    assert_eq!(id_b.slot(), 1);
    assert_eq!(id_b.generation(), 1);

    // Retire batch A while batch B remains live and keeps its storage reserved.
    // SAFETY: No hardware DMA is started in this test.
    unsafe { pool.retire_batch_after_stop(batch_a) }.unwrap();
    assert!(matches!(
        s2.gate.try_cpu_access(),
        Err(DmaAccessError::Busy)
    ));

    // Preparing batch C reuses slot 0 with generation 2; stale ID A must not hit it.
    let batch_c = pool
        .prepare_batch(&[(&m1, DmaDirection::FromDevice)])
        .unwrap()
        .publish()
        .unwrap();
    let id_c = pool
        .records()
        .find(|record| record.id().slot() == id_a.slot())
        .unwrap()
        .id()
        .clone();
    assert_eq!(id_c.generation(), 2);
    assert_ne!(id_a, id_c);
    // SAFETY: Verifies stale ID rejection does not touch live slot 0.
    assert!(matches!(
        unsafe { pool.retire_after_stop(&id_a) },
        Err(DmaAccessError::UnknownLease)
    ));
    assert_eq!(pool.stats().rejected_stale_or_unknown, 1);
    assert_eq!(pool.stats().active_leases, 2);

    // Cross-pool IDs and batches must fail with WrongOwner even with identical slot/generation.
    let mut other_pool = DmaAccessPool::new_with_limits(dev.clone(), nz(1), nz(1), nz(1)).unwrap();
    let other_storage = CountingStorage::new(64);
    let other_mapping = import_view(&other_pool, &dev, &other_storage, DmaDirection::FromDevice);
    let other_batch = other_pool
        .prepare_batch(&[(&other_mapping, DmaDirection::FromDevice)])
        .unwrap()
        .publish()
        .unwrap();
    let other_id = other_pool.records().next().unwrap().id().clone();
    assert_ne!(other_id.pool_id(), id_c.pool_id());
    // SAFETY: Verifies cross-pool ID rejection.
    assert!(matches!(
        unsafe { pool.retire_after_stop(&other_id) },
        Err(DmaAccessError::WrongOwner)
    ));
    // SAFETY: Verifies cross-pool batch rejection.
    let error = unsafe { pool.retire_batch_after_stop(other_batch) }.unwrap_err();
    assert!(matches!(error.error(), DmaAccessError::WrongOwner));
    let (reason, other_batch) = error.into_parts();
    assert!(matches!(reason, DmaAccessError::WrongOwner));
    assert_eq!(pool.stats().rejected_wrong_owner, 2);
    assert_eq!(other_pool.stats().active_leases, 1);

    // SAFETY: Drain remaining test batches and verify double retire is rejected.
    unsafe { pool.retire_batch_after_stop(batch_b) }.unwrap();
    // SAFETY: Verifies double retirement rejection.
    assert!(matches!(
        unsafe { pool.retire_after_stop(&id_b) },
        Err(DmaAccessError::UnknownLease)
    ));
    // SAFETY: Drain remaining test batches.
    unsafe { pool.retire_batch_after_stop(batch_c) }.unwrap();
    // SAFETY: Drain other pool before drop.
    unsafe { other_pool.retire_batch_after_stop(other_batch) }.unwrap();
    assert_pool_invariants(&pool, true);
    assert_pool_invariants(&other_pool, true);
}

#[test]
fn atomic_prepare_rollback_preserves_siblings_and_skips_invalidation() {
    let dev = new_device();
    let mut pool = DmaAccessPool::new_with_limits(dev.clone(), nz(4), nz(4), nz(2)).unwrap();
    let busy_storage = CountingStorage::new(64);
    let write_storage = CountingStorage::new(64);
    let busy_mapping = import_view(&pool, &dev, &busy_storage, DmaDirection::Bidirectional);
    let write_mapping = import_view(&pool, &dev, &write_storage, DmaDirection::Bidirectional);

    let existing = pool
        .begin_access(&busy_mapping, DmaDirection::ToDevice)
        .unwrap();
    assert!(matches!(
        pool.prepare_batch(&[
            (&write_mapping, DmaDirection::FromDevice),
            (&busy_mapping, DmaDirection::FromDevice),
        ]),
        Err(DmaAccessError::Busy)
    ));
    assert_eq!(write_storage.to_device_syncs(), 1);
    assert_eq!(write_storage.to_cpu_syncs(), 0);
    assert!(write_storage.gate.try_cpu_access().is_ok());
    assert!(write_mapping.is_unique());
    assert_eq!(pool.stats().active_leases, 1);
    assert_eq!(pool.stats().cancelled_leases, 1);
    assert_eq!(pool.stats().cancelled_batches, 1);

    let prepared = pool
        .prepare_batch(&[(&write_mapping, DmaDirection::FromDevice)])
        .unwrap();
    drop(prepared);
    assert_eq!(write_storage.to_device_syncs(), 2);
    assert_eq!(write_storage.to_cpu_syncs(), 0);
    assert!(write_storage.gate.try_cpu_access().is_ok());
    assert!(write_mapping.is_unique());
    assert_eq!(pool.stats().active_leases, 1);
    assert_eq!(pool.stats().cancelled_leases, 2);
    assert_eq!(pool.stats().cancelled_batches, 2);

    // SAFETY: No hardware DMA is started in this test.
    unsafe { pool.retire_after_stop(&existing) }.unwrap();
    assert_pool_invariants(&pool, true);
}

#[test]
fn terminal_fault_in_another_pool_cancels_unpublished_readers() {
    let dev = new_device();
    let mut first = DmaAccessPool::new(dev.clone(), nz(1)).unwrap();
    let mut second = DmaAccessPool::new(dev.clone(), nz(1)).unwrap();
    let storage = CountingStorage::new(64);
    let mapping = import_view(&first, &dev, &storage, DmaDirection::ToDevice);
    let active = second
        .begin_access(&mapping, DmaDirection::ToDevice)
        .unwrap();
    let prepared = first
        .prepare_batch(&[(&mapping, DmaDirection::ToDevice)])
        .unwrap();
    second.quarantine_backings();
    assert!(matches!(
        prepared.segments(0),
        Err(DmaAccessError::Quarantined)
    ));
    assert!(matches!(
        prepared.publish(),
        Err(DmaAccessError::Quarantined)
    ));
    assert_eq!(first.stats().active_leases, 0);
    assert_eq!(first.stats().published_batches, 0);
    // SAFETY: the test never made the mapping visible to hardware.
    unsafe { second.retire_after_stop(&active) }.unwrap();
    assert!(mapping.is_quarantined());
}

#[test]
fn close_quarantine_and_late_completion_require_stop_evidence() {
    let dev = new_device();
    let mut pool = DmaAccessPool::new_with_limits(dev.clone(), nz(2), nz(2), nz(2)).unwrap();
    let s1 = CountingStorage::new(64);
    let s2 = CountingStorage::new(64);
    let m1 = import_view(&pool, &dev, &s1, DmaDirection::FromDevice);
    let m2 = import_view(&pool, &dev, &s2, DmaDirection::FromDevice);

    let batch_a = pool
        .prepare_batch(&[(&m1, DmaDirection::FromDevice)])
        .unwrap()
        .publish()
        .unwrap();
    let batch_b = pool
        .prepare_batch(&[(&m2, DmaDirection::FromDevice)])
        .unwrap()
        .publish()
        .unwrap();
    let id_b = pool.records().nth(1).unwrap().id().clone();

    pool.close();
    assert!(pool.is_closed());
    assert!(matches!(
        pool.begin_access(&m1, DmaDirection::FromDevice),
        Err(DmaAccessError::Closed)
    ));
    assert!(matches!(
        pool.prepare_batch(&[(&m1, DmaDirection::FromDevice)]),
        Err(DmaAccessError::Closed)
    ));
    assert_eq!(pool.stats().rejected_closed, 2);
    assert!(matches!(pool.segments(&id_b), Err(DmaAccessError::Closed)));

    // Late completion retires batch A after close while batch B remains pinned.
    // SAFETY: Simulated confirmed late completion for batch A.
    unsafe { pool.retire_batch_after_stop(batch_a) }.unwrap();
    assert_eq!(pool.stats().active_leases, 1);

    pool.quarantine();
    pool.quarantine();
    assert_eq!(pool.stats().quarantined_leases, 1);
    assert_eq!(
        pool.records().next().unwrap().state(),
        DmaAccessState::Quarantined
    );
    assert!(matches!(
        pool.segments(&id_b),
        Err(DmaAccessError::Quarantined)
    ));
    // Pool-local quarantine leaves the backing gate recoverable after stop.
    // SAFETY: Simulated confirmed stop for batch B.
    unsafe { pool.retire_batch_after_stop(batch_b) }.unwrap();
    assert_eq!(pool.stats().quarantined_leases, 0);
    assert!(s2.gate.try_cpu_access().is_ok());
    assert_pool_invariants(&pool, true);

    // Terminal fault quarantine keeps the backing gate blocked even after retirement.
    let mut terminal = DmaAccessPool::new(dev.clone(), nz(1)).unwrap();
    let ts = CountingStorage::new(64);
    let tm = import_view(&terminal, &dev, &ts, DmaDirection::FromDevice);
    let tid = terminal
        .begin_access(&tm, DmaDirection::FromDevice)
        .unwrap();
    terminal.quarantine_backings();
    assert!(ts.gate.is_quarantined());
    // SAFETY: Simulated confirmed stop after terminal fault.
    unsafe { terminal.retire_after_stop(&tid) }.unwrap();
    assert!(matches!(
        ts.gate.try_cpu_access(),
        Err(DmaAccessError::Quarantined)
    ));
    assert_pool_invariants(&terminal, true);
}

#[test]
fn empty_batch_and_lost_token_recovery_release_batch_slots() {
    let dev = new_device();
    let mut pool = DmaAccessPool::new_with_limits(dev.clone(), nz(1), nz(1), nz(1)).unwrap();
    let storage = CountingStorage::new(64);
    let mapping = import_view(&pool, &dev, &storage, DmaDirection::ToDevice);

    // No lease exists to recover a lost empty token. It must never tie up
    // the only batch slot or prevent the next real submission.
    let before = pool.stats();
    let ((), allocs, bytes) = measure_allocs(|| {
        {
            let _empty = pool.prepare_batch(&[]).unwrap().publish().unwrap();
        }
        drop(pool.prepare_batch(&[]).unwrap());
    });
    assert_eq!((allocs, bytes), (0, 0));
    assert_eq!(pool.stats(), before);
    let empty = pool.prepare_batch(&[]).unwrap().publish().unwrap();
    assert_eq!(empty.pool_id(), pool.stats().pool_id);
    assert_eq!(empty.slot(), None);
    assert_eq!(empty.generation(), None);
    let mut wrong_pool = DmaAccessPool::new(dev.clone(), nz(1)).unwrap();
    // SAFETY: Empty batches have no hardware DMA.
    let error = unsafe { wrong_pool.retire_batch_after_stop(empty) }.unwrap_err();
    assert!(matches!(error.error(), DmaAccessError::WrongOwner));
    assert_eq!(wrong_pool.stats().rejected_wrong_owner, 1);
    let (_, empty) = error.into_parts();
    assert_eq!(pool.stats().active_leases, 0);
    assert_eq!(pool.stats().active_batches, 0);
    // SAFETY: Empty batch has no hardware DMA.
    unsafe { pool.retire_batch_after_stop(empty) }.unwrap();
    assert_eq!(pool.stats().active_batches, 0);
    assert_eq!(pool.stats().retired_batches, 0);
    assert_eq!(pool.stats().published_batches, 0);
    assert_eq!(pool.stats().cancelled_batches, 0);

    let lost = pool
        .prepare_batch(&[(&mapping, DmaDirection::ToDevice)])
        .unwrap()
        .publish()
        .unwrap();
    assert_eq!(lost.slot(), Some(0));
    assert_eq!(lost.generation(), Some(1));
    let before = pool.stats();
    let empty = pool.prepare_batch(&[]).unwrap().publish().unwrap();
    // SAFETY: Empty batches have no hardware DMA, even with a real batch live.
    unsafe { pool.retire_batch_after_stop(empty) }.unwrap();
    assert_eq!(pool.stats(), before);
    {
        let _lost = lost;
    }
    assert_eq!(pool.stats().active_leases, 1);
    assert_eq!(pool.stats().active_batches, 1);
    let id = pool.records().next().unwrap().id().clone();
    pool.quarantine();
    // SAFETY: Simulated confirmed stop drains both lease and orphaned batch slot.
    unsafe { pool.retire_after_stop(&id) }.unwrap();
    assert_eq!(pool.stats().active_leases, 0);
    assert_eq!(pool.stats().active_batches, 0);
    assert_eq!(pool.stats().retired_batches, 1);
    assert_pool_invariants(&pool, true);
}

#[test]
fn growing_pool_preserves_fifo_records_and_reuses_slots() {
    let dev = new_device();
    let mut pool = DmaAccessPool::new_growing(dev.clone());
    assert_eq!(pool.capacity(), 0);
    let s1 = CountingStorage::new(64);
    let s2 = CountingStorage::new(64);
    let m1 = import_view(&pool, &dev, &s1, DmaDirection::ToDevice);
    let m2 = import_view(&pool, &dev, &s2, DmaDirection::ToDevice);

    let first = pool.begin_access(&m1, DmaDirection::ToDevice).unwrap();
    let second = pool.begin_access(&m2, DmaDirection::ToDevice).unwrap();
    let order: Vec<usize> = pool.records().map(|record| record.id().slot()).collect();
    assert_eq!(order, [first.slot(), second.slot()]);

    // SAFETY: No hardware DMA is started in this test.
    unsafe { pool.retire_after_stop(&first) }.unwrap();
    let reused = pool.begin_access(&m1, DmaDirection::ToDevice).unwrap();
    assert_eq!(reused.slot(), first.slot());
    assert_eq!(reused.generation(), 2);

    // SAFETY: No hardware DMA is started in this test.
    unsafe { pool.retire_after_stop(&second) }.unwrap();
    // SAFETY: No hardware DMA is started in this test.
    unsafe { pool.retire_after_stop(&reused) }.unwrap();
    assert_pool_invariants(&pool, false);
}

struct LyingLenIter<'a, I> {
    inner: I,
    reported_len: usize,
    next_calls: &'a mut usize,
}

impl<I: Iterator> Iterator for LyingLenIter<'_, I> {
    type Item = I::Item;

    fn next(&mut self) -> Option<Self::Item> {
        *self.next_calls += 1;
        self.inner.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.reported_len, Some(self.reported_len))
    }
}

impl<I: Iterator> ExactSizeIterator for LyingLenIter<'_, I> {
    fn len(&self) -> usize {
        self.reported_len
    }
}

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    // Initialize TLS slots before enabling tracking so counter access does not allocate.
    ALLOC_COUNT.with(|count| count.set(0));
    ALLOC_BYTES.with(|bytes| bytes.set(0));
    TRACKING.with(|tracking| tracking.set(true));
    let guard = TrackingGuard;
    let result = f();
    drop(guard);
    let count = ALLOC_COUNT.with(Cell::get);
    let bytes = ALLOC_BYTES.with(Cell::get);
    (result, count, bytes)
}

struct TrackingGuard;

impl Drop for TrackingGuard {
    fn drop(&mut self) {
        let _ = TRACKING.try_with(|tracking| tracking.set(false));
    }
}

fn assert_pool_invariants(pool: &DmaAccessPool, fixed: bool) {
    let stats = pool.stats();
    assert_eq!(stats.active_leases, pool.records().len());
    assert!(stats.quarantined_leases <= stats.active_leases);
    assert_eq!(
        stats.issued_leases,
        stats.active_leases as u64 + stats.retired_leases + stats.cancelled_leases
    );
    assert_eq!(
        stats.active_batches as u64 + stats.retired_batches,
        stats.published_batches
    );
    if fixed {
        assert_eq!(
            stats.active_leases + stats.free_leases + stats.exhausted_slots,
            stats.lease_capacity
        );
        assert_eq!(
            stats.active_batches + stats.free_batches + stats.exhausted_batches,
            stats.batch_capacity
        );
    }
}

fn nz(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap()
}

fn new_device() -> DeviceDma {
    let op: &'static ZeroOp = Box::leak(Box::new(ZeroOp));
    DeviceDma::new(
        dma_api::DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX),
        ),
        op,
    )
}

fn import_view(
    pool: &DmaAccessPool,
    dev: &DeviceDma,
    storage: &Arc<CountingStorage>,
    direction: DmaDirection,
) -> DmaMapping {
    let backing = Box::new(CountingBacking {
        device: dev.clone(),
        storage: Arc::clone(storage),
        direction,
    });
    // SAFETY: Backing retains its stable heap allocation and matching device scope.
    unsafe { pool.import_mapping(backing) }.unwrap()
}

struct ZeroOp;

// SAFETY: Test stub never returns live allocations.
unsafe impl DmaAllocation for ZeroOp {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        _: DmaConstraints,
        _: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        Err(DmaError::NoMemory)
    }

    unsafe fn dealloc_contiguous(&self, _: DmaAllocHandle) -> Result<(), DmaError> {
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        _: DmaConstraints,
        _: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        Err(DmaError::NoMemory)
    }

    unsafe fn dealloc_coherent(&self, _: DmaAllocHandle) -> Result<(), DmaError> {
        Ok(())
    }
}

// SAFETY: Test stub never creates streaming mappings.
unsafe impl DmaStreaming for ZeroOp {
    unsafe fn map_streaming(
        &self,
        _: DmaConstraints,
        _: NonNull<u8>,
        _: NonZeroUsize,
        _: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        Err(DmaError::MappingFailed)
    }

    unsafe fn unmap_streaming(&self, _: DmaMapHandle) -> Result<(), DmaError> {
        Ok(())
    }
}

impl DmaBinding for ZeroOp {}

impl DmaCache for ZeroOp {}

struct CountingStorage {
    _bytes: Vec<u8>,
    segment: DmaSegment,
    gate: Arc<DmaMemoryAccess>,
    to_device: AtomicUsize,
    to_cpu: AtomicUsize,
}

impl CountingStorage {
    fn new(len: usize) -> Arc<Self> {
        let bytes = vec![0u8; len];
        let segment = DmaSegment::new((bytes.as_ptr() as u64).into(), nz(len));
        Arc::new(Self {
            _bytes: bytes,
            segment,
            gate: Arc::new(DmaMemoryAccess::default()),
            to_device: AtomicUsize::new(0),
            to_cpu: AtomicUsize::new(0),
        })
    }

    fn to_device_syncs(&self) -> usize {
        self.to_device.load(Ordering::Relaxed)
    }

    fn to_cpu_syncs(&self) -> usize {
        self.to_cpu.load(Ordering::Relaxed)
    }
}

struct CountingBacking {
    device: DeviceDma,
    storage: Arc<CountingStorage>,
    direction: DmaDirection,
}

// SAFETY: Retains the backing bytes and shared gate at a stable address and
// never hands out Rust references or slices to those bytes.
unsafe impl DmaMappingBacking for CountingBacking {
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
        self.direction
    }

    fn segments(&self) -> &[DmaSegment] {
        core::slice::from_ref(&self.storage.segment)
    }

    fn access_gate(&self) -> &Arc<DmaMemoryAccess> {
        &self.storage.gate
    }

    unsafe fn sync_for_device(&self, _: DmaDirection) {
        self.storage.to_device.fetch_add(1, Ordering::Relaxed);
    }

    unsafe fn sync_for_cpu(&self, _: DmaDirection) {
        self.storage.to_cpu.fetch_add(1, Ordering::Relaxed);
    }
}
