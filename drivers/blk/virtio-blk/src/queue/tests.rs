use alloc::collections::VecDeque;
use core::{num::NonZeroUsize, ptr};

use ax_virtio_queue::{
    AVAIL_IDX, AVAIL_RING, DESC_ADDR, DESC_F_NEXT, DESC_FLAGS, DESC_LEN, DESCRIPTOR_SIZE,
    LEGACY_PAGE_SIZE, USED_ELEMENT_LEN, USED_IDX, USED_RING,
};
use ax_virtio_transport::{InterruptStatus, VERSION_1};
use dma_api::{CpuDmaBuffer, DmaCoherency};
use rdif_block::{BlockController, ControllerEvent, ControllerState, HardIrqHandler, RequestFlags};

use super::*;
use crate::{
    Block, READ_ONLY,
    test_support::{FakeDevice, Recorded, WindowDma},
};

#[test]
fn a_batch_stages_only_its_prefix_and_kicks_once_at_commit() {
    let (device, log) = FakeDevice::default().device();
    let (dma, _) = WindowDma::capability(0x1000_0000, DmaCoherency::Coherent);
    // SAFETY: Both endpoints and fake DMA are private to this test.
    let mut block = unsafe { Block::new(device, dma) }.unwrap();
    let mut queue = block.queue.take().unwrap();
    let mut irq = block.irq.take().unwrap();
    let ring = &queue.backing.as_ref().unwrap().ring;
    let avail = ring.driver_area();
    let descriptors = ring.descriptor_table();
    let used = ring.device_area();
    let header_dma = queue.backing.as_ref().unwrap().header.dma_addr();

    let mut batch = OwnedRequestBatch::with_capacity(2);
    let first = data_request(&queue, RequestOp::Read, 1);
    let first_addr = first.data.as_ref().unwrap().single_dma_addr().unwrap();
    let second = data_request(&queue, RequestOp::Write, 2);
    let second_cpu = second.data.as_ref().unwrap().single_cpu_ptr().unwrap();
    batch.push_back(first);
    batch.push_back(second);
    let mut observed = Recorded::default();
    let submitted = queue.submit_batch_owned(&mut batch, &mut observed);
    assert_eq!(submitted.accepted(), 1);
    assert_eq!(submitted.disposition(), BatchSubmitDisposition::QueueFull);
    let remaining = batch.front().unwrap();
    assert_eq!(remaining.lba, 2);
    assert_eq!(
        remaining.data.as_ref().unwrap().single_cpu_ptr(),
        Some(second_cpu)
    );
    assert_eq!(batch.len(), 1);
    assert_eq!(log.lock().unwrap().doorbells, 0);
    // SAFETY: All offsets below name aligned fields of live, idle test DMA.
    assert_eq!(unsafe { read_u16(avail, AVAIL_IDX) }, 0);

    queue.commit_submissions().unwrap();
    assert_eq!(log.lock().unwrap().doorbells, 1);
    // SAFETY: The queue retains its backing; the only device is this test.
    let token = unsafe {
        assert_eq!(read_u16(avail, AVAIL_IDX), 1);
        assert_eq!(read_u64(descriptors, DESC_ADDR), header_dma.as_u64());
        assert_eq!(read_u32(descriptors, DESC_LEN), HEADER_LEN as u32);
        assert_eq!(read_u16(descriptors, DESC_FLAGS), DESC_F_NEXT);
        assert_eq!(
            read_u64(descriptors.add(DESCRIPTOR_SIZE), DESC_ADDR),
            first_addr.as_u64()
        );
        read_u16(avail, AVAIL_RING)
    };
    // Repeated commit cannot publish the already in-flight request again.
    queue.commit_submissions().unwrap();
    assert_eq!(log.lock().unwrap().doorbells, 1);

    // SAFETY: The test models the device with exclusive access to its used
    // fields and response byte, with no concurrent drain.
    unsafe {
        queue
            .backing
            .as_ref()
            .unwrap()
            .response
            .as_ptr()
            .as_ptr()
            .write_volatile(0);
        device_returns(used, 1, 0, token, 513);
    }
    log.lock().unwrap().irq = InterruptStatus::QUEUE_INTERRUPT;
    assert!(irq.ack().queues().contains(0));
    assert!(irq.ack().is_spurious());
    queue.drain_completions(&mut observed).unwrap();
    let complete = observed.completed.take().unwrap();
    assert_eq!(Some(complete.id), observed.accepted);
    assert_eq!(complete.result, Ok(()));
    stop(&mut block, &mut queue, &mut observed);
}

#[test]
fn used_entries_only_retire_permitted_lengths_and_the_owned_head() {
    for (legacy, len, count, wrong_head, status, retired, succeeded) in [
        (false, 513, 1, false, 0, true, true),
        (false, 512, 1, false, 0, true, false),
        (false, 0, 1, false, 0, false, false),
        (false, 514, 1, false, 0, false, false),
        (false, 513, 2, false, 0, false, false),
        (false, 513, 1, true, 0, false, false),
        (false, 513, 1, false, 1, true, false),
        (false, 513, 1, false, 2, true, false),
        (false, 513, 1, false, RESPONSE_UNWRITTEN, true, false),
        (true, 0, 1, false, 0, true, true),
        (true, u32::MAX, 1, false, 0, true, true),
        (true, u32::MAX, 1, true, 0, false, false),
    ] {
        let (device, _) = FakeDevice {
            legacy,
            ..FakeDevice::default()
        }
        .device();
        let (dma, _) = WindowDma::capability(0x1000_0000, DmaCoherency::Coherent);
        // SAFETY: Both endpoints and fake DMA are private to this test.
        let mut block = unsafe { Block::new(device, dma) }.unwrap();
        let mut queue = block.queue.take().unwrap();
        let mut batch = OwnedRequestBatch::with_capacity(1);
        batch.push_back(data_request(&queue, RequestOp::Read, 1));
        let mut observed = Recorded::default();
        assert_eq!(
            queue
                .submit_batch_owned(&mut batch, &mut observed)
                .accepted(),
            1
        );
        queue.commit_submissions().unwrap();
        queue.drain_completions(&mut observed).unwrap();
        assert!(
            observed.completed.is_none(),
            "an empty used ring retired the request"
        );

        let backing = queue.backing.as_ref().unwrap();
        // SAFETY: The test models the device with exclusive access to these
        // live DMA fields, and returns the specified used entry before drain.
        unsafe {
            let token = read_u16(backing.ring.driver_area(), AVAIL_RING);
            backing.response.as_ptr().as_ptr().write_volatile(status);
            device_returns(
                backing.ring.device_area(),
                count,
                0,
                token + u16::from(wrong_head),
                len,
            );
        }
        let drained = queue.drain_completions(&mut observed);
        if retired {
            assert_eq!(drained, Ok(()));
            let complete = observed.completed.take().unwrap();
            assert_eq!(Some(complete.id), observed.accepted);
            assert_eq!(
                complete.result,
                if succeeded { Ok(()) } else { Err(BlkError::Io) }
            );
            assert!(complete.data.is_some());
        } else {
            assert_eq!(drained, Err(BlkError::Io));
            assert!(observed.completed.is_none());
            assert!(queue.pending.is_some());
            assert_eq!(queue.commit_submissions(), Err(BlkError::Io));
        }
        stop(&mut block, &mut queue, &mut observed);
        if !retired {
            let complete = observed.completed.take().unwrap();
            assert_eq!(Some(complete.id), observed.accepted);
            assert_eq!(complete.result, Err(BlkError::Io));
            assert!(complete.data.is_some());
        }
    }
}

#[test]
fn read_only_and_unnegotiated_flush_never_take_backing() {
    let (device, log) = FakeDevice {
        features: VERSION_1 | READ_ONLY,
        ..FakeDevice::default()
    }
    .device();
    let (dma, _) = WindowDma::capability(0x1000_0000, DmaCoherency::Coherent);
    // SAFETY: Both endpoints and fake DMA are private to this test.
    let mut block = unsafe { Block::new(device, dma) }.unwrap();
    let mut queue = block.queue.take().unwrap();
    let mut observed = Recorded::default();
    for request in [
        data_request(&queue, RequestOp::Write, 1),
        OwnedRequest {
            op: RequestOp::Flush,
            lba: 7,
            block_count: 0,
            flags: RequestFlags::NONE,
            data: None,
        },
    ] {
        let mut batch = OwnedRequestBatch::with_capacity(1);
        batch.push_back(request);
        let submitted = queue.submit_batch_owned(&mut batch, &mut observed);
        assert_eq!(submitted.accepted(), 0);
        assert_eq!(
            submitted.disposition(),
            BatchSubmitDisposition::Fatal(BlkError::NotSupported)
        );
        assert_eq!(batch.len(), 1);
        assert!(observed.accepted.is_none());
    }
    assert_eq!(log.lock().unwrap().doorbells, 0);
    stop(&mut block, &mut queue, &mut observed);
}

#[test]
fn ring_geometry_rejects_noncoherent_and_zero_pfn_before_setup() {
    let (device, state) = FakeDevice::default().device();
    let (dma, backend) = WindowDma::capability(0x1000_0000, DmaCoherency::NonCoherent);
    // SAFETY: Both endpoints and fake DMA are private to this test.
    assert_eq!(
        unsafe { Block::new(device, dma) }.err(),
        Some(Error::Unsupported)
    );
    assert!(state.lock().unwrap().programmed.is_none());
    assert_eq!(
        backend
            .allocations
            .load(core::sync::atomic::Ordering::Relaxed),
        0
    );

    // Give the ring the first allocation so PFN zero is tested directly.
    let (mut device, state) = FakeDevice {
        legacy: true,
        ..FakeDevice::default()
    }
    .device();
    let (dma, _) = WindowDma::capability(0, DmaCoherency::Coherent);
    device.negotiate(0, 0).unwrap();
    assert_eq!(
        SplitRing::<QUEUE_SIZE>::allocate(&mut device, 0, &dma).err(),
        Some(Error::InvalidParam)
    );
    assert!(state.lock().unwrap().programmed.is_none());

    for legacy in [false, true] {
        let (mut device, state) = FakeDevice {
            legacy,
            ..FakeDevice::default()
        }
        .device();
        let (dma, _) = WindowDma::capability(0x1000_0000, DmaCoherency::Coherent);
        device.negotiate(0, 0).unwrap();
        let regions = SplitRing::<QUEUE_SIZE>::allocate(&mut device, 0, &dma).unwrap();
        assert!(state.lock().unwrap().programmed.is_none());
        // SAFETY: The test owns the ring and resets the stub before release.
        let ring = unsafe { SplitRing::program(&mut device, regions) };
        let addresses = state.lock().unwrap().programmed.unwrap();
        assert_eq!(
            addresses.driver.as_u64() - addresses.descriptors.as_u64(),
            SplitRing::<QUEUE_SIZE>::DESCRIPTOR_TABLE_LEN as u64
        );
        assert_eq!(ring.legacy(), legacy);
        if legacy {
            assert!(
                addresses
                    .descriptors
                    .as_u64()
                    .is_multiple_of(LEGACY_PAGE_SIZE as u64)
            );
            assert_eq!(
                addresses.device.as_u64() - addresses.descriptors.as_u64(),
                LEGACY_PAGE_SIZE as u64
            );
        } else {
            assert_ne!(
                ring.device_area(),
                ring.descriptor_table().wrapping_add(LEGACY_PAGE_SIZE)
            );
        }
        device.reset().unwrap();
    }
}

#[test]
fn shared_ring_handles_sixty_four_live_chains_across_slot_wraps() {
    const DEPTH: usize = 64;
    let (mut device, _) = FakeDevice::default().device();
    let (dma, _) = WindowDma::capability(0x1000_0000, DmaCoherency::Coherent);
    device.negotiate(0, 0).unwrap();
    // SAFETY: The test owns the ring and resets the stub before release.
    let mut ring = unsafe { SplitRing::<DEPTH>::new(&mut device, 0, &dma) }.unwrap();
    let mut in_flight = VecDeque::new();
    for slot in 0..DEPTH {
        let backing = dma
            .contiguous_box_zero::<[u8; 8]>(DmaDirection::FromDevice)
            .unwrap();
        let buffer = Buffer::new(backing.dma_addr(), 8, true).unwrap();
        // SAFETY: The test retains each buffer through reclaim.
        let token = unsafe { ring.add(&[buffer]) }.unwrap();
        assert!(in_flight.iter().all(|(previous, _)| token != *previous));
        // SAFETY: This slot was just published by the idle fake ring.
        assert_eq!(
            unsafe { read_u16(ring.driver_area(), AVAIL_RING + 2 * slot) },
            token
        );
        in_flight.push_back((token, backing));
    }
    assert_eq!(ring.available_desc(), 0);
    let spare = dma
        .contiguous_box_zero::<[u8; 8]>(DmaDirection::FromDevice)
        .unwrap();
    let buffer = Buffer::new(spare.dma_addr(), 8, true).unwrap();
    // SAFETY: The test retains the spare through reset, even on unexpected success.
    assert_eq!(unsafe { ring.add(&[buffer]) }, Err(Error::QueueFull));

    let rounds = 2 * DEPTH + 3;
    for step in 0..rounds + DEPTH {
        let (token, backing) = in_flight.pop_front().unwrap();
        // SAFETY: The test owns the used ring and returns exactly its live head.
        unsafe {
            device_returns(
                ring.device_area(),
                (step + 1) as u16,
                step % DEPTH,
                token,
                8,
            )
        };
        assert_eq!(ring.used_count(), 1);
        if step == 0 {
            let other = in_flight.front().unwrap().0;
            assert_eq!(ring.reclaim(other, Some(8)), Err(Error::WrongToken));
            assert_eq!(ring.available_desc(), 0);
        }
        assert_eq!(ring.reclaim(token, Some(8)), Ok(8));
        assert_eq!(ring.used_count(), 0);
        if step < rounds {
            let buffer = Buffer::new(backing.dma_addr(), 8, true).unwrap();
            // SAFETY: Reclaim ended the old chain; the test now retains
            // the same allocation through the new publication.
            let next = unsafe { ring.add(&[buffer]) }.unwrap();
            assert!(in_flight.iter().all(|(previous, _)| next != *previous));
            // SAFETY: This slot was just published by the idle fake ring.
            assert_eq!(
                unsafe { read_u16(ring.driver_area(), AVAIL_RING + 2 * (step % DEPTH)) },
                next
            );
            in_flight.push_back((next, backing));
        }
    }
    assert_eq!(ring.available_desc(), DEPTH);
    assert!(in_flight.is_empty());
    device.reset().unwrap();
}

#[test]
fn shared_ring_never_reclaims_a_continuation_as_a_chain_head() {
    let (mut device, _) = FakeDevice::default().device();
    let (dma, _) = WindowDma::capability(0x1000_0000, DmaCoherency::Coherent);
    device.negotiate(0, 0).unwrap();
    // SAFETY: The test owns the ring and resets the stub before release.
    let mut ring = unsafe { SplitRing::<QUEUE_SIZE>::new(&mut device, 0, &dma) }.unwrap();
    let backing = dma
        .contiguous_box_zero::<[u8; 8]>(DmaDirection::ToDevice)
        .unwrap();
    let buffer = Buffer::new(backing.dma_addr(), 8, false).unwrap();
    let reply = dma
        .contiguous_box_zero::<u8>(DmaDirection::FromDevice)
        .unwrap();
    let response = Buffer::new(reply.dma_addr(), 1, true).unwrap();
    // SAFETY: The test retains all chain backing through reclaim.
    let head = unsafe { ring.add(&[buffer, buffer, response]) }.unwrap();
    let table = ring.descriptor_table();
    let driver = ring.driver_area();
    // SAFETY: The test owns the descriptor table for all of these fields.
    let before = unsafe { descriptor_snapshot(table) };
    for other in [head + 1, head + 2, head + 3] {
        // SAFETY: Only the test writes these allocated used-ring fields.
        unsafe { device_returns(ring.device_area(), 1, 0, other, 1) };
        assert_eq!(ring.reclaim(head, Some(1)), Err(Error::WrongToken));
        assert_eq!(ring.reclaim(other, Some(1)), Err(Error::WrongToken));
        assert_eq!(ring.available_desc(), QUEUE_SIZE - 3);
        assert_eq!(ring.used_count(), 1);
        // SAFETY: Only the idle test device accesses the live table and ring.
        unsafe {
            assert_eq!(descriptor_snapshot(table), before);
            assert_eq!(read_u16(driver, AVAIL_IDX), 1);
        }
    }
    // SAFETY: Only the test writes these allocated used-ring fields.
    unsafe { device_returns(ring.device_area(), 1, 0, head, 1) };
    assert_eq!(ring.reclaim(head, Some(1)), Ok(1));
    assert_eq!(ring.available_desc(), QUEUE_SIZE);
    assert_eq!(ring.used_count(), 0);
    // SAFETY: The test reports complete and still owns the descriptor table.
    // Recycled slots may retain a next-free link but must not name DMA.
    unsafe {
        for slot in 0..3 {
            let entry = table.add(slot * DESCRIPTOR_SIZE);
            assert_eq!(read_u64(entry, DESC_ADDR), 0);
            assert_eq!(read_u32(entry, DESC_LEN), 0);
            assert_eq!(read_u16(entry, DESC_FLAGS), 0);
        }
    }
    // SAFETY: Both allocations stay owned through this final reset.
    let again = unsafe { ring.add(&[buffer, response]) }.unwrap();
    // SAFETY: The queue just republished the next live available slot.
    assert_eq!(unsafe { read_u16(driver, AVAIL_RING + 2) }, again);
    device.reset().unwrap();
}

fn data_request(queue: &BlockQueue, op: RequestOp, lba: u64) -> OwnedRequest {
    let direction = if op == RequestOp::Write {
        DmaDirection::ToDevice
    } else {
        DmaDirection::FromDevice
    };
    let data = CpuDmaBuffer::new_zero(
        queue.dma(),
        NonZeroUsize::new(SECTOR_SIZE).unwrap(),
        SECTOR_SIZE,
        direction,
    )
    .unwrap()
    .prepare_for_device();
    OwnedRequest {
        op,
        lba,
        block_count: 1,
        data: Some(data),
        flags: RequestFlags::NONE,
    }
}

fn stop(block: &mut Block, queue: &mut BlockQueue, observed: &mut Recorded) {
    assert_eq!(
        block
            .advance(ControllerEvent::Shutdown)
            .unwrap()
            .controller_state(),
        ControllerState::Shutdown
    );
    queue.shutdown(observed).unwrap();
}

// SAFETY: Tests supply a live split-ring span and aligned fields within it.
unsafe fn device_returns(used: *mut u8, index: u16, slot: usize, token: u16, len: u32) {
    // SAFETY: `slot` and `USED_IDX` designate live, aligned fields of the ring.
    unsafe {
        let entry = used.add(USED_RING + slot * USED_ELEMENT_LEN);
        ptr::write_volatile(entry.cast::<u32>(), u32::from(token).to_le());
        ptr::write_volatile(entry.add(4).cast::<u32>(), len.to_le());
        ptr::write_volatile(used.add(USED_IDX).cast::<u16>(), index.to_le());
    }
}

unsafe fn read_u16(base: *mut u8, offset: usize) -> u16 {
    // SAFETY: Callers choose aligned fields of live split-ring DMA backing.
    u16::from_le(unsafe { ptr::read_volatile(base.add(offset).cast::<u16>()) })
}

unsafe fn read_u32(base: *mut u8, offset: usize) -> u32 {
    // SAFETY: Callers choose aligned fields of live split-ring DMA backing.
    u32::from_le(unsafe { ptr::read_volatile(base.add(offset).cast::<u32>()) })
}

unsafe fn read_u64(base: *mut u8, offset: usize) -> u64 {
    // SAFETY: Callers choose aligned fields of live split-ring DMA backing.
    u64::from_le(unsafe { ptr::read_volatile(base.add(offset).cast::<u64>()) })
}

unsafe fn descriptor_snapshot(table: *mut u8) -> [u8; 3 * DESCRIPTOR_SIZE] {
    // SAFETY: The caller supplies three consecutive live descriptors.
    core::array::from_fn(|offset| unsafe { ptr::read_volatile(table.add(offset)) })
}
