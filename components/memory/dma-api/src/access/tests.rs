use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};

use super::*;
use crate::{
    CpuAccessModel, CpuMemoryType, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache,
    DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDomainId, DmaMapHandle, DmaMemoryAccess,
    DmaStreaming,
};

#[test]
fn slot_generation_exhaustion_retires_slot_without_wrapping() {
    let dev = test_device();
    let mut pool = DmaAccessPool::new_with_limits(dev, nz(2), nz(2), nz(2)).unwrap();
    let first = make_mapping(&pool, 64);
    let second = make_mapping(&pool, 64);

    pool.slots[0].next_generation = u64::MAX;
    let id0 = pool.begin_access(&first, DmaDirection::ToDevice).unwrap();
    assert_eq!(id0.slot(), 0);
    assert_eq!(id0.generation(), u64::MAX);

    // SAFETY: Test fixture submits no hardware DMA.
    unsafe { pool.retire_after_stop(&id0) }.unwrap();
    assert!(matches!(pool.slots[0].state, SlotState::Exhausted));
    assert_eq!(pool.free_head, Some(1));
    assert_eq!(pool.stats().exhausted_slots, 1);
    assert_eq!(pool.stats().free_leases, 1);

    // SAFETY: Testing rejection of a retired terminal-generation ID.
    assert!(matches!(
        unsafe { pool.retire_after_stop(&id0) },
        Err(DmaAccessError::UnknownLease)
    ));
    assert_eq!(pool.stats().rejected_stale_or_unknown, 1);

    let id1 = pool.begin_access(&first, DmaDirection::ToDevice).unwrap();
    assert_eq!(id1.slot(), 1);
    assert_eq!(id1.generation(), 1);
    assert!(matches!(
        pool.begin_access(&second, DmaDirection::ToDevice),
        Err(DmaAccessError::IdExhausted)
    ));
    assert_eq!(pool.stats().rejected_exhausted, 1);
    assert_eq!(pool.stats().rejected_full, 0);

    // SAFETY: Test fixture submits no hardware DMA.
    unsafe { pool.retire_after_stop(&id1) }.unwrap();
    assert_invariants(&pool);
}

#[test]
fn batch_generation_exhaustion_retires_batch_slot_without_wrapping() {
    let dev = test_device();
    let mut pool = DmaAccessPool::new_with_limits(dev, nz(2), nz(2), nz(1)).unwrap();
    let mapping = make_mapping(&pool, 64);

    pool.batches[0].next_generation = u64::MAX;
    let before = pool.stats();
    {
        let _empty = pool.prepare_batch(&[]).unwrap().publish().unwrap();
    }
    assert_eq!(pool.batches[0].next_generation, u64::MAX);
    assert_eq!(pool.stats(), before);

    let batch = pool
        .prepare_batch(&[(&mapping, DmaDirection::ToDevice)])
        .unwrap()
        .publish()
        .unwrap();
    assert_eq!(batch.slot(), Some(0));
    assert_eq!(batch.generation(), Some(u64::MAX));

    // SAFETY: Test fixture submits no hardware DMA.
    unsafe { pool.retire_batch_after_stop(batch) }.unwrap();
    assert!(matches!(pool.batches[0].state, BatchSlotState::Exhausted));
    assert_eq!(pool.batch_free_head, None);
    assert_eq!(pool.stats().exhausted_batches, 1);
    assert_eq!(pool.stats().free_batches, 0);
    let before = pool.stats();
    let empty = pool.prepare_batch(&[]).unwrap().publish().unwrap();
    assert_eq!(empty.slot(), None);
    assert_eq!(empty.generation(), None);
    // SAFETY: Empty batches have no hardware DMA.
    unsafe { pool.retire_batch_after_stop(empty) }.unwrap();
    assert_eq!(pool.stats(), before);

    assert!(matches!(
        pool.prepare_batch(&[(&mapping, DmaDirection::ToDevice)]),
        Err(DmaAccessError::IdExhausted)
    ));
    assert_eq!(pool.stats().rejected_exhausted, 1);
    assert_eq!(pool.stats().rejected_full, 0);

    let id = pool.begin_access(&mapping, DmaDirection::ToDevice).unwrap();
    // SAFETY: Test fixture submits no hardware DMA.
    unsafe { pool.retire_after_stop(&id) }.unwrap();
    assert_invariants(&pool);
}

#[test]
fn batch_partial_individual_retire_rejects_whole_batch_retire() {
    let dev = test_device();
    let mut pool = DmaAccessPool::new_with_limits(dev, nz(2), nz(2), nz(1)).unwrap();
    let first = make_mapping(&pool, 64);
    let second = make_mapping(&pool, 64);

    let batch = pool
        .prepare_batch(&[
            (&first, DmaDirection::ToDevice),
            (&second, DmaDirection::FromDevice),
        ])
        .unwrap()
        .publish()
        .unwrap();
    let ids: Vec<DmaAccessId> = pool.records().map(|record| record.id().clone()).collect();
    assert_eq!(ids.len(), 2);

    // SAFETY: Test fixture submits no hardware DMA.
    unsafe { pool.retire_after_stop(&ids[0]) }.unwrap();
    assert_eq!(pool.stats().active_leases, 1);
    assert_eq!(pool.stats().active_batches, 1);

    // SAFETY: Verifies partial retirement prevents blind whole-batch retirement.
    let error = unsafe { pool.retire_batch_after_stop(batch) }.unwrap_err();
    assert!(matches!(error.error(), DmaAccessError::UnknownLease));
    let (reason, batch) = error.into_parts();
    assert!(matches!(reason, DmaAccessError::UnknownLease));
    // Retrying the intact token must still reject without releasing the survivor.
    {
        // SAFETY: Test fixture submits no hardware DMA.
        let error = unsafe { pool.retire_batch_after_stop(batch) }.unwrap_err();
        assert!(matches!(error.error(), DmaAccessError::UnknownLease));
    }
    assert_eq!(pool.stats().rejected_stale_or_unknown, 2);
    assert_eq!(pool.stats().active_leases, 1);
    assert_eq!(pool.stats().active_batches, 1);

    // SAFETY: Retiring the last remaining member drains the orphaned batch slot.
    unsafe { pool.retire_after_stop(&ids[1]) }.unwrap();
    assert_eq!(pool.stats().active_leases, 0);
    assert_eq!(pool.stats().active_batches, 0);
    assert_eq!(pool.stats().retired_batches, 1);
    assert_eq!(pool.stats().free_batches, 1);
    assert_invariants(&pool);
}

#[test]
fn active_index_head_replacement_and_backward_shift_stay_consistent() {
    let dev = test_device();
    let mut pool = DmaAccessPool::new_with_limits(dev, nz(8), nz(8), nz(2)).unwrap();
    let shared = make_mapping(&pool, 64);
    let others: Vec<DmaMapping> = (0..5).map(|_| make_mapping(&pool, 64)).collect();

    let head = pool.begin_access(&shared, DmaDirection::ToDevice).unwrap();
    let third = pool.begin_access(&shared, DmaDirection::ToDevice).unwrap();
    let sibling = pool.begin_access(&shared, DmaDirection::ToDevice).unwrap();
    let other_ids: Vec<DmaAccessId> = others
        .iter()
        .map(|mapping| pool.begin_access(mapping, DmaDirection::ToDevice).unwrap())
        .collect();

    // Retiring the group head must promote a sibling in `active_index`.
    // SAFETY: Test fixture submits no hardware DMA.
    unsafe { pool.retire_after_stop(&head) }.unwrap();
    assert_eq!(pool.find_same_mapping_slot(&shared), Some(sibling.slot()));

    // Retiring a non-head sibling leaves the promoted head indexed.
    // SAFETY: Test fixture submits no hardware DMA.
    unsafe { pool.retire_after_stop(&third) }.unwrap();
    assert_eq!(pool.find_same_mapping_slot(&shared), Some(sibling.slot()));

    // Remove neighboring entries to exercise backward-shift deletion.
    for id in &other_ids[..3] {
        // SAFETY: Test fixture submits no hardware DMA.
        unsafe { pool.retire_after_stop(id) }.unwrap();
    }
    assert_eq!(pool.find_same_mapping_slot(&shared), Some(sibling.slot()));
    for (mapping, id) in others[3..].iter().zip(&other_ids[3..]) {
        assert_eq!(pool.find_same_mapping_slot(mapping), Some(id.slot()));
    }

    // SAFETY: Drain remaining test leases before drop.
    unsafe { pool.retire_after_stop(&sibling) }.unwrap();
    assert_eq!(pool.find_same_mapping_slot(&shared), None);
    for id in &other_ids[3..] {
        // SAFETY: Test fixture submits no hardware DMA.
        unsafe { pool.retire_after_stop(id) }.unwrap();
    }
    assert_invariants(&pool);
}

#[test]
fn dedup_epoch_overflow_resets_buckets_without_stale_match() {
    let dev = test_device();
    let mut pool = DmaAccessPool::new_with_limits(dev, nz(2), nz(4), nz(1)).unwrap();
    let first = make_mapping(&pool, 64);
    let second = make_mapping(&pool, 64);

    // Seed a bucket with epoch 1 so a wrapped epoch would alias it.
    pool.scratch.dedup_table[0] = DedupBucket {
        epoch: 1,
        key: first.access_gate_key(),
        unique_index: 99,
    };
    pool.scratch.dedup_epoch = u64::MAX;

    let prepared = pool
        .prepare_batch_iter(
            [
                (&first, DmaDirection::ToDevice),
                (&second, DmaDirection::ToDevice),
            ]
            .into_iter(),
        )
        .unwrap();
    let batch = prepared.publish().unwrap();
    assert_eq!(pool.scratch.dedup_epoch, 1);
    assert!(pool.scratch.unique_mappings.is_empty());
    // SAFETY: Test fixture submits no hardware DMA.
    unsafe { pool.retire_batch_after_stop(batch) }.unwrap();
    assert_invariants(&pool);
}

fn assert_invariants(pool: &DmaAccessPool) {
    let stats = pool.stats();
    assert!(pool.scratch.unique_mappings.is_empty());
    assert_eq!(stats.active_leases, pool.records().len());
    assert!(stats.quarantined_leases <= stats.active_leases);
    assert_eq!(
        stats.active_leases + stats.free_leases + stats.exhausted_slots,
        stats.lease_capacity
    );
    assert_eq!(
        stats.active_batches + stats.free_batches + stats.exhausted_batches,
        stats.batch_capacity
    );
    assert_eq!(
        stats.issued_leases,
        stats.active_leases as u64 + stats.retired_leases + stats.cancelled_leases
    );
    assert_eq!(
        stats.active_batches as u64 + stats.retired_batches,
        stats.published_batches
    );
}

fn nz(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap()
}

fn test_device() -> DeviceDma {
    let op: &'static DummyOp = Box::leak(Box::new(DummyOp));
    DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX),
        ),
        op,
    )
}

fn make_mapping(pool: &DmaAccessPool, len: usize) -> DmaMapping {
    let mut backing = Box::new(DummyBacking {
        device: (*pool.scope).clone(),
        bytes: alloc::vec![0u8; len],
        gate: Arc::new(DmaMemoryAccess::default()),
        segment: None,
    });
    let addr = backing.bytes.as_ptr() as u64;
    backing.segment = Some(DmaSegment::new(addr.into(), nz(len)));
    // SAFETY: Backing retains its stable heap buffer and matching device scope.
    unsafe { pool.import_mapping(backing) }.unwrap()
}

struct DummyOp;

// SAFETY: Test stub never returns live allocations.
unsafe impl DmaAllocation for DummyOp {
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
unsafe impl DmaStreaming for DummyOp {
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

impl DmaBinding for DummyOp {}

impl DmaCache for DummyOp {}

struct DummyBacking {
    device: DeviceDma,
    bytes: Vec<u8>,
    gate: Arc<DmaMemoryAccess>,
    segment: Option<DmaSegment>,
}

// SAFETY: Test backing retains its stable buffer and shared gate without
// handing out Rust slices or exposing addresses to hardware.
unsafe impl DmaMappingBacking for DummyBacking {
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
        core::slice::from_ref(self.segment.as_ref().unwrap())
    }

    fn access_gate(&self) -> &Arc<DmaMemoryAccess> {
        &self.gate
    }

    unsafe fn sync_for_device(&self, _: DmaDirection) {}

    unsafe fn sync_for_cpu(&self, _: DmaDirection) {}
}
