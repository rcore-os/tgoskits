//! Single-request policy of the virtio-blk split virtqueue.
//!
//! The rings, their validated geometry and every device-visible access come from
//! the shared split ring in [`ax_virtio_queue`]. This module adds the policy
//! one virtio-blk controller needs: one request in flight at a time, the legacy
//! block contract that ignores the reported used length, and protocol faults that
//! never retire a request.

pub(super) use ax_virtio_queue::Buffer;
use ax_virtio_queue::SplitRing;
use dma_api::DeviceDma;
use virtio_drivers::{Error as VirtIoError, transport::Transport};

/// Descriptors, available-ring slots and used-ring slots of this queue.
pub(super) const QUEUE_SIZE: usize = 16;

const _: () = assert!(QUEUE_SIZE.is_power_of_two() && QUEUE_SIZE <= u16::MAX as usize);

/// State of the used ring relative to the single request this queue may own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UsedState {
    /// The device has not published an entry.
    Empty,
    /// Exactly one entry was published, which is the only count one outstanding
    /// request can produce.
    Ready,
    /// The device published more entries than this queue ever submitted.
    Violated,
}

/// The single request queue of one virtio-blk controller.
pub(super) struct SplitQueue {
    /// Rings and descriptor bookkeeping shared with the other VirtIO queues.
    ring: SplitRing<QUEUE_SIZE>,
}

impl SplitQueue {
    /// Allocates the rings and programs the device with their addresses.
    pub(super) fn new(
        transport: &mut impl Transport,
        index: u16,
        dma: &DeviceDma,
    ) -> Result<Self, VirtIoError> {
        Ok(Self {
            // SAFETY: the block owner retains the queue and its DMA binding
            // until a complete reset, including on failed initialization.
            ring: unsafe { SplitRing::new(transport, index, dma)? },
        })
    }

    /// Number of descriptors that can still be published.
    pub(super) fn available_desc(&self) -> usize {
        self.ring.available_desc()
    }

    /// Whether this queue follows the legacy transport contract.
    pub(super) fn legacy(&self) -> bool {
        self.ring.legacy()
    }

    /// Byte address of the descriptor table, for a test that plays the device.
    #[cfg(test)]
    pub(super) fn descriptor_table(&self) -> *mut u8 {
        self.ring.descriptor_table()
    }

    /// Byte address of the driver area, for a test that plays the device.
    #[cfg(test)]
    pub(super) fn driver_area(&self) -> *mut u8 {
        self.ring.driver_area()
    }

    /// Byte address of the device area, for a test that plays the device.
    #[cfg(test)]
    pub(super) fn device_area(&self) -> *mut u8 {
        self.ring.device_area()
    }

    /// Publishes one descriptor chain and returns its token.
    ///
    /// # Safety
    ///
    /// The caller keeps every buffer named by `buffers` owned and untouched
    /// until [`Self::pop_used`] returns the token this call reports. Each buffer
    /// is a device-visible range of an allocation made through the capability
    /// that created this queue.
    pub(super) unsafe fn add(&mut self, buffers: &[Buffer]) -> Result<u16, VirtIoError> {
        // SAFETY: the contract above is the one the shared ring states for the
        // same call.
        unsafe { self.ring.add(buffers) }
    }

    /// State of the used ring relative to the request this queue may own.
    pub(super) fn used_state(&self) -> UsedState {
        match self.ring.used_count() {
            0 => UsedState::Empty,
            1 => UsedState::Ready,
            // One outstanding request can only ever produce one entry, so a
            // larger jump means the used ring was advanced by something this
            // queue did not submit.
            _ => UsedState::Violated,
        }
    }

    /// Whether the device asked to be notified about the published chain.
    pub(super) fn should_notify(&self) -> bool {
        self.ring.should_notify()
    }

    /// Orders the published available index before the notification write.
    pub(super) fn order_before_notify(&self) {
        self.ring.order_before_notify()
    }

    /// Reclaims the chain the device returned under `token`.
    ///
    /// `writable` is the number of bytes the device may write into this chain's
    /// writable buffers, or `None` for a legacy transport whose reported length
    /// carries no contract and is therefore ignored.
    ///
    /// Returns the number of bytes the device reported, or
    /// [`VirtIoError::NotReady`] when the used ring holds no entry yet. A jump
    /// larger than one entry, an identifier that is not this queue's outstanding
    /// chain head, a chain whose continuation descriptors are no longer published
    /// or — where a length is binding — a zero or oversized length is a protocol
    /// fault: the request is not retired and the used entry stays unread. The
    /// token comparison is this queue's own protection: it never asks the ring to
    /// retire anything it did not publish, and no return is treated as proof that
    /// the device stopped accessing the buffers.
    pub(super) fn pop_used(
        &mut self,
        token: u16,
        writable: Option<u32>,
    ) -> Result<u32, VirtIoError> {
        if self.used_state() != UsedState::Ready {
            return Err(VirtIoError::NotReady);
        }
        // The ring checks the identifier against this queue's outstanding token,
        // the length bound and the chain topology before it consumes anything, so
        // a request the device did not return is never retired.
        self.ring.reclaim(token, writable)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use core::ptr;

    use ax_virtio_queue::{
        AVAIL_IDX, AVAIL_RING, DESC_ADDR, DESC_F_NEXT, DESC_F_WRITE, DESC_FLAGS, DESC_LEN,
        DESCRIPTOR_SIZE, LEGACY_PAGE_SIZE, USED_ELEMENT_LEN, USED_IDX, USED_RING,
    };
    use dma_api::{ContiguousBox, DmaDirection};

    use super::{
        super::test_support::{FakeTransport, non_coherent_dma, test_dma, zero_window_dma},
        *,
    };

    /// Bytes the device may write into the two-descriptor test chain.
    const TEST_WRITABLE: u32 = 1;

    fn read_u16(base: u64, offset: usize) -> u16 {
        // SAFETY: the caller passes a byte inside a live ring allocation this
        // test owns, at an offset that keeps the access aligned.
        u16::from_le(unsafe { ptr::read_volatile((base as *mut u8).add(offset).cast::<u16>()) })
    }

    fn read_u32(base: u64, offset: usize) -> u32 {
        // SAFETY: as above.
        u32::from_le(unsafe { ptr::read_volatile((base as *mut u8).add(offset).cast::<u32>()) })
    }

    fn read_u64(base: u64, offset: usize) -> u64 {
        // SAFETY: as above.
        u64::from_le(unsafe { ptr::read_volatile((base as *mut u8).add(offset).cast::<u64>()) })
    }

    fn write_u16(base: u64, offset: usize, value: u16) {
        // SAFETY: the caller passes a byte inside a live ring allocation this
        // test owns, at an offset that keeps the access aligned.
        unsafe { ptr::write_volatile((base as *mut u8).add(offset).cast::<u16>(), value.to_le()) };
    }

    fn write_u32(base: u64, offset: usize, value: u32) {
        // SAFETY: as above.
        unsafe { ptr::write_volatile((base as *mut u8).add(offset).cast::<u32>(), value.to_le()) };
    }

    /// Reads `len` bytes of a live ring allocation this test owns.
    fn read_bytes(base: u64, len: usize) -> Vec<u8> {
        (0..len)
            .map(|offset| {
                // SAFETY: the caller passes a range inside a live ring allocation
                // this test owns.
                unsafe { ptr::read_volatile((base as *mut u8).add(offset)) }
            })
            .collect()
    }

    #[test]
    fn queue_refuses_a_non_coherent_requester() {
        let dma = non_coherent_dma();
        let mut transport = FakeTransport::new(false);

        assert_eq!(
            SplitQueue::new(&mut transport, 0, &dma).err(),
            Some(VirtIoError::Unsupported)
        );
        // Nothing was programmed into the device.
        assert_eq!(transport.descriptors, 0);
    }

    #[test]
    fn legacy_queue_refuses_page_frame_zero_before_writing_registers() {
        let dma = zero_window_dma();
        let mut transport = FakeTransport::new(true);

        assert_eq!(
            SplitQueue::new(&mut transport, 0, &dma).err(),
            Some(VirtIoError::InvalidParam)
        );
        // Page frame zero means "no queue" to the legacy interface, so the
        // transport must not have been told about this ring.
        assert_eq!(transport.descriptors, 0);
        assert_eq!(transport.driver_area, 0);
        assert_eq!(transport.device_area, 0);
    }

    /// Backing kept alive for as long as the device may hold the chain.
    struct HeldChain {
        _header: ContiguousBox<[u8; 16]>,
        _response: ContiguousBox<u8>,
    }

    /// Publishes one two-descriptor chain and returns its token.
    fn add_chain(queue: &mut SplitQueue, dma: &DeviceDma) -> (HeldChain, u16, u64) {
        let header = dma
            .contiguous_box_zero::<[u8; 16]>(DmaDirection::ToDevice)
            .expect("header backing");
        let response = dma
            .contiguous_box_zero::<u8>(DmaDirection::FromDevice)
            .expect("response backing");
        // The test backend reports device addresses of its own reserved window,
        // never the CPU pointer of the allocation, so a descriptor that carried a
        // CPU address would be visible below.
        assert_ne!(header.dma_addr().as_u64(), header.as_ptr().as_ptr() as u64);
        assert_ne!(
            response.dma_addr().as_u64(),
            response.as_ptr().as_ptr() as u64
        );
        let header_addr = header.dma_addr().as_u64();
        let buffers = [
            Buffer::new(header.dma_addr(), 16, false).expect("header buffer"),
            Buffer::new(response.dma_addr(), 1, true).expect("response buffer"),
        ];
        // SAFETY: the returned backing keeps both buffers owned until the chain is
        // reclaimed, which every caller below does through `pop_used`.
        let token = unsafe { queue.add(&buffers) }.expect("chain publishes");
        (
            HeldChain {
                _header: header,
                _response: response,
            },
            token,
            header_addr,
        )
    }

    /// Creates one queue and checks the placement its transport was programmed with.
    fn test_queue(legacy: bool) -> SplitQueue {
        let dma = test_dma();
        let mut transport = FakeTransport::new(legacy);
        let queue = SplitQueue::new(&mut transport, 0, &dma).expect("rings are allocated");
        assert_eq!(queue.legacy(), legacy);

        // Both interfaces place the driver area directly after the descriptor
        // table. The legacy one publishes a single page frame number, so the
        // device area keeps the next page boundary of that same region, while the
        // modern one owns a separate device area allocation.
        assert_eq!(
            transport.driver_area - transport.descriptors,
            SplitRing::<QUEUE_SIZE>::DESCRIPTOR_TABLE_LEN as u64
        );
        if legacy {
            assert!(
                transport
                    .descriptors
                    .is_multiple_of(LEGACY_PAGE_SIZE as u64)
            );
            assert_eq!(
                transport.device_area - transport.descriptors,
                LEGACY_PAGE_SIZE as u64
            );
        } else {
            assert!(transport.device_area.is_multiple_of(4));
            // SAFETY: the driver region spans one page, so this address stays
            // inside the allocation this queue owns.
            let driver_end = unsafe { queue.descriptor_table().add(LEGACY_PAGE_SIZE) };
            assert_ne!(queue.device_area(), driver_end);
        }
        queue
    }

    /// Checks the descriptors and the available ring of the first published chain.
    fn check_publication(queue: &SplitQueue, token: u16, header_addr: u64) {
        let desc = queue.descriptor_table() as u64;
        let avail = queue.driver_area() as u64;
        assert_eq!(read_u64(desc, DESC_ADDR), header_addr);
        assert_eq!(read_u32(desc, DESC_LEN), 16);
        assert_eq!(read_u16(desc, DESC_FLAGS), DESC_F_NEXT);
        let second = desc + DESCRIPTOR_SIZE as u64;
        assert_eq!(read_u16(second, DESC_FLAGS), DESC_F_WRITE);
        assert_eq!(read_u16(avail, AVAIL_IDX), 1);
        assert_eq!(read_u16(avail, AVAIL_RING), token);
    }

    #[test]
    fn modern_queue_reclaims_only_a_complete_matching_entry() {
        let dma = test_dma();
        let mut queue = test_queue(false);
        let (_chain, token, header_addr) = add_chain(&mut queue, &dma);
        check_publication(&queue, token, header_addr);
        assert_eq!(queue.available_desc(), QUEUE_SIZE - 2);

        // No entry yet: the request stays pending and nothing is reported.
        assert_eq!(queue.used_state(), UsedState::Empty);
        assert_eq!(
            queue.pop_used(token, Some(TEST_WRITABLE)),
            Err(VirtIoError::NotReady)
        );

        // A used entry naming another chain cannot retire this request.
        let used = queue.device_area() as u64;
        write_u32(used, USED_RING, u32::from(token) + 1);
        write_u32(used, USED_RING + 4, TEST_WRITABLE);
        write_u16(used, USED_IDX, 1);
        assert_eq!(queue.used_state(), UsedState::Ready);
        assert_eq!(
            queue.pop_used(token, Some(TEST_WRITABLE)),
            Err(VirtIoError::WrongToken)
        );
        assert_eq!(queue.available_desc(), QUEUE_SIZE - 2);

        // A modern report that leaves the status byte uncovered, or one larger
        // than the chain, cannot describe this request.
        write_u32(used, USED_RING, u32::from(token));
        for length in [0, TEST_WRITABLE + 1] {
            write_u32(used, USED_RING + 4, length);
            assert_eq!(
                queue.pop_used(token, Some(TEST_WRITABLE)),
                Err(VirtIoError::InvalidParam)
            );
            assert_eq!(queue.available_desc(), QUEUE_SIZE - 2);
        }

        // Two published entries cannot come from one outstanding request, so the
        // queue reports a violation instead of consuming either of them.
        write_u32(used, USED_RING + 4, TEST_WRITABLE);
        write_u16(used, USED_IDX, 2);
        assert_eq!(queue.used_state(), UsedState::Violated);
        assert_eq!(
            queue.pop_used(token, Some(TEST_WRITABLE)),
            Err(VirtIoError::NotReady)
        );
        assert_eq!(queue.available_desc(), QUEUE_SIZE - 2);

        // The published identifier with a length that covers the chain retires it.
        write_u16(used, USED_IDX, 1);
        assert_eq!(
            queue.pop_used(token, Some(TEST_WRITABLE)),
            Ok(TEST_WRITABLE)
        );
        assert_eq!(queue.available_desc(), QUEUE_SIZE);
        assert_eq!(queue.used_state(), UsedState::Empty);
    }

    #[test]
    fn legacy_queue_ignores_the_reported_used_length() {
        let dma = test_dma();
        let mut queue = test_queue(true);
        let used = queue.device_area() as u64;

        // The legacy block interface tells drivers to ignore the reported length,
        // so a zero length still retires the chain the device returned.
        let (chain, token, header_addr) = add_chain(&mut queue, &dma);
        check_publication(&queue, token, header_addr);
        let first = USED_RING;
        write_u32(used, first, u32::from(token));
        write_u32(used, first + 4, 0);
        write_u16(used, USED_IDX, 1);
        assert_eq!(queue.used_state(), UsedState::Ready);
        assert_eq!(queue.pop_used(token, None), Ok(0));
        assert_eq!(queue.available_desc(), QUEUE_SIZE);
        // The chain is reclaimed, so its backing may go away again.
        drop(chain);

        // An unrelated identifier is refused whatever the length says, and an
        // oversized length is ignored once the identifier matches.
        let (_chain, token, _header_addr) = add_chain(&mut queue, &dma);
        let second = USED_RING + USED_ELEMENT_LEN;
        write_u32(used, second, u32::from(token) + 1);
        write_u32(used, second + 4, u32::MAX);
        write_u16(used, USED_IDX, 2);
        assert_eq!(queue.pop_used(token, None), Err(VirtIoError::WrongToken));
        write_u32(used, second, u32::from(token));
        assert_eq!(queue.pop_used(token, None), Ok(u32::MAX));
        assert_eq!(queue.available_desc(), QUEUE_SIZE);
    }

    #[test]
    fn shared_ring_irq_view_tracks_only_armed_completions_and_retains_its_words() {
        for legacy in [false, true] {
            let dma = test_dma();
            let mut queue = test_queue(legacy);
            let irq = queue.ring.interrupt();
            queue.ring.set_driver_notify(true);
            assert!(!irq.pending());
            let (_chain, token, _) = add_chain(&mut queue, &dma);
            device_returns(queue.device_area() as u64, token, TEST_WRITABLE);
            assert!(irq.pending());
            irq.suppress();
            assert!(!irq.pending());
            assert_eq!(queue.used_state(), UsedState::Ready);
            assert_eq!(
                queue.pop_used(token, Some(TEST_WRITABLE)),
                Ok(TEST_WRITABLE)
            );
            queue.ring.set_driver_notify(true);
            assert!(!irq.pending());
            drop(queue);
            // A registered endpoint can outlive the stopped queue.
            irq.suppress();
            assert!(!irq.pending());
        }
    }

    /// Depth of the queue class that keeps several chains in flight at once.
    const DEEP_QUEUE: usize = 64;

    /// Bytes of one deep-queue test buffer.
    const DEEP_BUFFER: usize = 8;

    /// Publishes one single-descriptor chain of the deep queue.
    fn add_deep_chain(
        ring: &mut SplitRing<DEEP_QUEUE>,
        dma: &DeviceDma,
    ) -> (u16, ContiguousBox<[u8; DEEP_BUFFER]>) {
        let buffer = dma
            .contiguous_box_zero::<[u8; DEEP_BUFFER]>(DmaDirection::ToDevice)
            .expect("buffer backing");
        let descriptor = Buffer::new(buffer.dma_addr(), DEEP_BUFFER, false).expect("buffer");
        // SAFETY: the returned backing keeps the buffer owned until the caller
        // reclaims this chain.
        let token = unsafe { ring.add(&[descriptor]) }.expect("chain publishes");
        (token, buffer)
    }

    #[test]
    fn shared_ring_keeps_sixty_four_chains_in_flight_across_index_wrap() {
        // The ring is shared with the queue depth that keeps more than one chain
        // in flight, so this test drives that shape with the calls such a queue
        // owner makes: several tokens published at once, used entries reclaimed in
        // device order, and both ring indexes wrapping past the slot count while
        // descriptors are reused.
        let dma = test_dma();
        let mut transport = FakeTransport::new(false);
        transport.max_queue_size = DEEP_QUEUE as u32;
        // SAFETY: the synchronous test transport only accesses this live ring.
        let mut ring = unsafe { SplitRing::<DEEP_QUEUE>::new(&mut transport, 0, &dma) }
            .expect("rings are allocated");
        assert_eq!(ring.available_desc(), DEEP_QUEUE);

        let mut in_flight: Vec<(u16, ContiguousBox<[u8; DEEP_BUFFER]>)> = Vec::new();
        for slot in 0..DEEP_QUEUE {
            let (token, buffer) = add_deep_chain(&mut ring, &dma);
            // A token names one chain only while that chain is in flight, which is
            // what lets a driver key its own in-flight table by token.
            assert!(in_flight.iter().all(|(in_flight, _)| *in_flight != token));
            // The available ring names the chains in publication order.
            assert_eq!(
                read_u16(ring.driver_area() as u64, AVAIL_RING + slot * 2),
                token
            );
            in_flight.push((token, buffer));
        }
        assert_eq!(ring.available_desc(), 0);
        assert_eq!(
            read_u16(ring.driver_area() as u64, AVAIL_IDX),
            DEEP_QUEUE as u16
        );

        // Admission: a queue with every slot published refuses another chain
        // instead of reusing a descriptor the device still owns.
        let spare = dma
            .contiguous_box_zero::<[u8; DEEP_BUFFER]>(DmaDirection::ToDevice)
            .expect("buffer backing");
        let descriptor = Buffer::new(spare.dma_addr(), DEEP_BUFFER, false).expect("buffer");
        // SAFETY: the chain was refused, so this buffer was never published.
        assert_eq!(
            unsafe { ring.add(&[descriptor]) },
            Err(VirtIoError::QueueFull)
        );

        // More chains than the ring has slots leave the first wrap of both
        // indexes behind, so descriptor reuse has to keep the free list
        // consistent.
        let rounds = DEEP_QUEUE * 2 + 3;
        let mut published = DEEP_QUEUE;
        for step in 0..rounds {
            let (token, buffer) = in_flight.remove(0);
            let used = ring.device_area() as u64;
            let slot = step % DEEP_QUEUE;
            write_u32(used, USED_RING + slot * USED_ELEMENT_LEN, u32::from(token));
            write_u32(
                used,
                USED_RING + slot * USED_ELEMENT_LEN + 4,
                DEEP_BUFFER as u32,
            );
            write_u16(used, USED_IDX, (step + 1) as u16);
            assert_eq!(ring.used_count(), 1);
            if step == 0 {
                // A driver that asks the ring to retire a different chain than the
                // device returned gets nothing: the used entry stays unread.
                assert_eq!(
                    ring.reclaim(in_flight[0].0, Some(DEEP_BUFFER as u32)),
                    Err(VirtIoError::WrongToken)
                );
                assert_eq!(ring.used_count(), 1);
                assert_eq!(ring.available_desc(), 0);
            }
            ring.reclaim(token, Some(DEEP_BUFFER as u32))
                .expect("the returned chain reclaims");
            drop(buffer);
            assert_eq!(ring.used_count(), 0);

            let (next, next_buffer) = add_deep_chain(&mut ring, &dma);
            assert!(in_flight.iter().all(|(in_flight, _)| *in_flight != next));
            assert_eq!(
                read_u16(
                    ring.driver_area() as u64,
                    AVAIL_RING + (published % DEEP_QUEUE) * 2
                ),
                next
            );
            published += 1;
            in_flight.push((next, next_buffer));
        }
        assert_eq!(ring.available_desc(), 0);
        assert_eq!(
            read_u16(ring.driver_area() as u64, AVAIL_IDX),
            published as u16
        );
        assert_eq!(read_u16(ring.device_area() as u64, USED_IDX), rounds as u16);

        // Draining the remaining chains proves no descriptor or free-list link was
        // lost across the wraps: the ring ends empty with every slot free again.
        for (drained, (token, buffer)) in in_flight.drain(..).enumerate() {
            let used = ring.device_area() as u64;
            let slot = (rounds + drained) % DEEP_QUEUE;
            write_u32(used, USED_RING + slot * USED_ELEMENT_LEN, u32::from(token));
            write_u32(
                used,
                USED_RING + slot * USED_ELEMENT_LEN + 4,
                DEEP_BUFFER as u32,
            );
            write_u16(used, USED_IDX, (rounds + drained + 1) as u16);
            ring.reclaim(token, Some(DEEP_BUFFER as u32))
                .expect("the returned chain reclaims");
            drop(buffer);
        }
        assert_eq!(ring.available_desc(), DEEP_QUEUE);
        assert_eq!(ring.used_count(), 0);
    }

    /// Writes the used ring of a one-entry device completion.
    fn device_returns(used: u64, id: u16, len: u32) {
        write_u32(used, USED_RING, u32::from(id));
        write_u32(used, USED_RING + 4, len);
        write_u16(used, USED_IDX, 1);
    }

    /// Checks that a refused return left the rings and the publication untouched.
    fn assert_nothing_moved(ring: &SplitRing<QUEUE_SIZE>, used: u64, avail: u64, published: &[u8]) {
        assert_eq!(ring.used_count(), 1);
        assert_eq!(ring.available_desc(), QUEUE_SIZE - 3);
        assert_eq!(
            read_bytes(ring.descriptor_table() as u64, published.len()),
            published
        );
        assert_eq!(read_u16(used, USED_IDX), 1);
        assert_eq!(read_u16(avail, AVAIL_IDX), 1);
    }

    #[test]
    fn shared_ring_reclaims_a_multi_descriptor_chain_only_from_its_head() {
        // The device may return any identifier it likes, including the middle or the
        // tail of a chain. Recycling from a continuation would leave the descriptors
        // before it referenced by a chain that can never complete, so the ring
        // refuses every identifier that does not name a published head. The block
        // queue's own token comparison never sees such an identifier, which is why
        // the guard has to live in the ring.
        let dma = test_dma();
        let mut transport = FakeTransport::new(false);
        // SAFETY: the synchronous test transport only accesses this live ring.
        let mut ring = unsafe { SplitRing::<QUEUE_SIZE>::new(&mut transport, 0, &dma) }
            .expect("rings are allocated");
        let header = dma
            .contiguous_box_zero::<[u8; 16]>(DmaDirection::ToDevice)
            .expect("header backing");
        let payload = dma
            .contiguous_box_zero::<[u8; 8]>(DmaDirection::FromDevice)
            .expect("payload backing");
        let response = dma
            .contiguous_box_zero::<u8>(DmaDirection::FromDevice)
            .expect("response backing");
        let chain = [
            Buffer::new(header.dma_addr(), 16, false).expect("header buffer"),
            Buffer::new(payload.dma_addr(), 8, true).expect("payload buffer"),
            Buffer::new(response.dma_addr(), 1, true).expect("response buffer"),
        ];
        // Bytes the device may write into the two writable descriptors.
        const WRITABLE: u32 = 9;
        // SAFETY: the three backings stay owned until this test reclaims the chain.
        let token = unsafe { ring.add(&chain) }.expect("chain publishes");
        assert_eq!(ring.available_desc(), QUEUE_SIZE - 3);

        let table = ring.descriptor_table() as u64;
        let published = read_bytes(table, SplitRing::<QUEUE_SIZE>::DESCRIPTOR_TABLE_LEN);
        let used = ring.device_area() as u64;
        let avail = ring.driver_area() as u64;

        // The two continuation descriptors of this chain and one free descriptor.
        let suffix = [token + 1, token + 2];
        let free = token + 3;

        // A device naming a continuation or a free descriptor cannot retire the
        // chain the caller still has outstanding.
        for id in [suffix[0], suffix[1], free] {
            device_returns(used, id, WRITABLE);
            assert_eq!(
                ring.reclaim(token, Some(WRITABLE)),
                Err(VirtIoError::WrongToken)
            );
            assert_nothing_moved(&ring, used, avail, &published);
        }

        // An identifier matching the caller's claim is refused as well: only a
        // chain head whose continuation descriptors are all still published may be
        // reclaimed, so a driver that mistook a suffix for its head cannot detach
        // the descriptors before it.
        for id in [suffix[0], suffix[1], free] {
            device_returns(used, id, WRITABLE);
            assert_eq!(
                ring.reclaim(id, Some(WRITABLE)),
                Err(VirtIoError::WrongToken)
            );
            assert_nothing_moved(&ring, used, avail, &published);
        }

        // The same used entry naming the chain head retires the whole chain.
        device_returns(used, token, WRITABLE);
        assert_eq!(ring.reclaim(token, Some(WRITABLE)), Ok(WRITABLE));
        assert_eq!(ring.available_desc(), QUEUE_SIZE);
        assert_eq!(ring.used_count(), 0);
        for slot in 0..3 {
            let entry = table + (slot * DESCRIPTOR_SIZE) as u64;
            // Every descriptor of the chain is back on the free list, so no
            // device-visible copy still names one of the buffers.
            assert_eq!(read_u64(entry, DESC_ADDR), 0);
            assert_eq!(read_u32(entry, DESC_LEN), 0);
            assert_eq!(read_u16(entry, DESC_FLAGS), 0);
        }

        // The free list survived the rejected returns, so the ring still publishes.
        // SAFETY: the header backing is still owned by this test.
        let again = unsafe { ring.add(&chain[..1]) }.expect("free list accepts a chain");
        assert_eq!(ring.available_desc(), QUEUE_SIZE - 1);
        assert_eq!(read_u16(avail, AVAIL_RING + 2), again);
    }
}
