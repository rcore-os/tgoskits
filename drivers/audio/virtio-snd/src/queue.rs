//! Fixed audio packet slots backed by the shared split ring.

use alloc::{boxed::Box, sync::Arc};
use core::ptr;

use ax_virtio_queue::{Buffer as RingBuffer, SplitRing};
use ax_virtio_transport::{Device, PAGE_SIZE};
use dma_api::{CoherentArray, DeviceDma};
use rdif_audio::{Error, locking::AudioLocks};

use crate::transport::{QueueIndex, Shared, map_error};

const SIZE: usize = 32;
const SLOT_BYTES: usize = PAGE_SIZE;
pub(crate) const MAX_SLOTS: usize = 8;
const MAX_CHAIN: usize = 3;

#[derive(Clone, Copy)]
pub(crate) struct Buffer {
    offset: usize,
    len: usize,
    writable: bool,
}

impl Buffer {
    pub(crate) const fn input(offset: usize, len: usize) -> Self {
        Self {
            offset,
            len,
            writable: false,
        }
    }

    pub(crate) const fn output(offset: usize, len: usize) -> Self {
        Self {
            offset,
            len,
            writable: true,
        }
    }
}

pub(crate) struct Used {
    pub slot: usize,
    pub len: usize,
}

#[derive(Clone, Copy)]
struct Flight {
    token: u16,
    writable: usize,
}

pub(crate) struct Queue<L: AudioLocks> {
    storage: Option<Box<QueueStorage>>,
    shared: Arc<Shared<L>>,
    index: QueueIndex,
}

pub(crate) struct QueueStorage {
    ring: SplitRing<SIZE>,
    packets: CoherentArray<u8>,
    slots: usize,
    in_flight: [Option<Flight>; MAX_SLOTS],
}

impl<L: AudioLocks> Queue<L> {
    pub(crate) fn new(
        shared: &Arc<Shared<L>>,
        dma: &DeviceDma,
        index: QueueIndex,
        slots: usize,
    ) -> Result<Self, Error> {
        let storage = shared.setup_queue(dma, index, slots)?;
        Ok(Self {
            storage: Some(storage),
            shared: Arc::clone(shared),
            index,
        })
    }

    /// Copies into an idle packet slot. Ownership changes only in `submit`.
    pub(crate) fn write(&mut self, slot: usize, offset: usize, bytes: &[u8]) {
        let packet = self.storage().idle_ptr(slot, offset, bytes.len());
        // SAFETY: This checked range is in a driver-owned slot. The source is separate.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), packet, bytes.len()) };
    }

    pub(crate) fn clear(&mut self, slot: usize, offset: usize, len: usize) {
        let packet = self.storage().idle_ptr(slot, offset, len);
        // SAFETY: This checked range is in a driver-owned slot.
        unsafe { ptr::write_bytes(packet, 0, len) };
    }

    /// Reads an idle packet slot, including a packet returned by `pop`.
    pub(crate) fn read(&self, slot: usize, offset: usize, bytes: &mut [u8]) {
        let packet = self.storage().idle_ptr(slot, offset, bytes.len());
        // SAFETY: For a completed packet, the ring ordered DMA before returning
        // ownership. The checked range is driver-owned and the destination is separate.
        unsafe { ptr::copy_nonoverlapping(packet, bytes.as_mut_ptr(), bytes.len()) };
    }

    pub(crate) fn submit(&mut self, slot: usize, buffers: &[Buffer]) -> Result<(), Error> {
        self.shared.signals.ensure_live()?;
        self.storage
            .as_mut()
            .unwrap()
            .submit(slot, buffers)
            .map_err(|error| self.shared.fail(error))
    }

    pub(crate) fn notify(&self) -> Result<(), Error> {
        self.shared.signals.ensure_live()?;
        let ring = &self.storage().ring;
        if ring.should_notify() {
            ring.notify();
        }
        Ok(())
    }

    pub(crate) fn pop(&mut self) -> Result<Option<Used>, Error> {
        self.storage
            .as_mut()
            .unwrap()
            .pop()
            .map_err(|error| self.shared.fail(error))
    }

    pub(crate) fn suppress_irqs(&mut self) {
        self.storage().ring.set_driver_notify(false);
    }

    fn storage(&self) -> &QueueStorage {
        self.storage.as_deref().unwrap()
    }
}

impl<L: AudioLocks> Drop for Queue<L> {
    fn drop(&mut self) {
        // Rather than dropping accessible memory, transfer it to the device
        // owner, which releases it only after a confirmed device-wide reset.
        self.shared
            .retire_queue(self.index, self.storage.take().unwrap());
    }
}

impl QueueStorage {
    pub(crate) fn new(
        device: &mut Device,
        dma: &DeviceDma,
        index: QueueIndex,
        slots: usize,
    ) -> Result<Self, Error> {
        assert!((1..=MAX_SLOTS).contains(&slots));
        let packets = dma
            .coherent_array_zero_with_align::<u8>(slots * SLOT_BYTES, SLOT_BYTES)
            .map_err(|_| Error::NoMemory)?;
        // SAFETY: Queue keeps both allocations alive, including during partial
        // initialization, until Shared confirms reset or quarantines them.
        let ring = unsafe { SplitRing::new(device, index as u16, dma) }.map_err(map_error)?;
        Ok(Self {
            ring,
            packets,
            slots,
            in_flight: [None; MAX_SLOTS],
        })
    }

    fn idle_ptr(&self, slot: usize, offset: usize, len: usize) -> *mut u8 {
        assert!(self.in_flight[slot].is_none());
        let offset = self.packet_offset(slot, offset, len);
        // SAFETY: packet_offset checks the live allocation and the full access range.
        unsafe { self.packets.as_ptr().as_ptr().add(offset) }
    }

    fn packet_offset(&self, slot: usize, offset: usize, len: usize) -> usize {
        assert!(slot < self.slots && offset < SLOT_BYTES && len <= SLOT_BYTES - offset);
        slot * SLOT_BYTES + offset
    }

    fn submit(&mut self, slot: usize, buffers: &[Buffer]) -> Result<(), Error> {
        assert!(self.in_flight[slot].is_none());
        assert!((1..=MAX_CHAIN).contains(&buffers.len()));
        let mut chain = [self.descriptor(slot, buffers[0])?; MAX_CHAIN];
        let mut writable = 0;
        for (index, buffer) in buffers.iter().copied().enumerate() {
            if buffer.writable {
                writable += buffer.len;
            }
            if index != 0 {
                chain[index] = self.descriptor(slot, buffer)?;
            }
        }
        // SAFETY: All ranges lie in the exclusively owned packet slot allocated
        // for this device. Neither packet nor ring is freed while DMA can run.
        let token = unsafe { self.ring.add(&chain[..buffers.len()]) }.map_err(map_error)?;
        self.in_flight[slot] = Some(Flight { token, writable });
        Ok(())
    }

    fn descriptor(&self, slot: usize, buffer: Buffer) -> Result<RingBuffer, Error> {
        let offset = self.packet_offset(slot, buffer.offset, buffer.len);
        let addr = self
            .packets
            .dma_addr()
            .checked_add(offset as u64)
            .ok_or(Error::Device)?;
        RingBuffer::new(addr, buffer.len, buffer.writable).map_err(map_error)
    }

    fn pop(&mut self) -> Result<Option<Used>, Error> {
        let count = usize::from(self.ring.used_count());
        if count == 0 {
            return Ok(None);
        }
        if count > self.in_flight.iter().flatten().count() {
            return Err(Error::Device);
        }
        let flights = &self.in_flight;
        let mut slot = None;
        let (_, len) = self
            .ring
            .reclaim_next(None, |token| {
                slot = flights
                    .iter()
                    .position(|entry| entry.is_some_and(|entry| entry.token == token));
                slot.is_some()
            })
            .map_err(map_error)?;
        let slot = slot.ok_or(Error::Device)?;
        let len = len as usize;
        if len > self.in_flight[slot].unwrap().writable {
            return Err(Error::Device);
        }
        self.in_flight[slot] = None;
        Ok(Some(Used { slot, len }))
    }
}
