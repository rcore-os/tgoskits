//! Preallocated DMA payloads owned by each split ring.

use alloc::vec::Vec;

use ax_virtio_queue::{Buffer, RingRegions, SplitRing};
use ax_virtio_transport::{Device, Error, Result};
use dma_api::{CoherentArray, DeviceDma};

pub(super) const DEPTH: usize = 16;

pub(super) struct Queue {
    ring: SplitRing<DEPTH>,
    buffers: Buffers,
    slots: [Option<usize>; DEPTH],
    // A bit set means the corresponding payload is available to the CPU.
    free: u32,
    // A reclaimed RX slot held by the CPU until reply space is available.
    deferred: Option<(usize, usize)>,
}

pub(super) struct StagedQueue {
    ring: RingRegions<DEPTH>,
    buffers: Buffers,
}

struct Buffers {
    data: Vec<CoherentArray<u8>>,
    len: usize,
}

impl Queue {
    /// # Safety
    /// The regions and buffers must belong to this device. The owner must keep
    /// the queue alive until it has a device stop proof.
    pub unsafe fn program(device: &mut Device, staged: StagedQueue) -> Self {
        Self {
            // SAFETY: the caller owns the device and its staged DMA resources.
            ring: unsafe { SplitRing::program(device, staged.ring) },
            buffers: staged.buffers,
            slots: [None; DEPTH],
            free: (1 << DEPTH) - 1,
            deferred: None,
        }
    }

    pub fn fill_rx(&mut self) -> Result<()> {
        for slot in 0..DEPTH {
            self.post_rx(slot)?;
        }
        Ok(())
    }

    pub fn send(&mut self, len: usize, write: impl FnOnce(&mut [u8])) -> Result<()> {
        if self.free == 0 {
            return Err(Error::QueueFull);
        }
        let slot = self.free.trailing_zeros() as usize;
        self.buffers.data[slot].write_with_cpu(len, write);
        self.post(slot, len, false)
    }

    pub fn receive<T>(
        &mut self,
        min_len: usize,
        read: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Result<Option<T>> {
        let (slot, len) = match self.deferred.take() {
            Some(held) => held,
            None => {
                let Some(next) = self.reclaim(Some(self.buffers.len as u32))? else {
                    return Ok(None);
                };
                next
            }
        };
        if len < min_len {
            return Err(Error::BadQueue);
        }
        let Some(output) = self.buffers.data[slot].read_with_cpu(len, read) else {
            self.deferred = Some((slot, len));
            return Ok(None);
        };
        self.post_rx(slot)?;
        Ok(Some(output))
    }

    pub fn reap_tx(&mut self) -> Result<()> {
        for _ in 0..DEPTH {
            let Some((_, len)) = self.reclaim(None)? else {
                break;
            };
            // Modern VirtIO TX has no device-writeable descriptors. Legacy
            // devices did not always set the used length correctly.
            if len != 0 && !self.ring.legacy() {
                return Err(Error::BadQueue);
            }
        }
        Ok(())
    }

    pub fn available(&self) -> usize {
        self.free.count_ones() as usize
    }

    pub fn can_progress(&self, can_reply: bool) -> bool {
        if self.deferred.is_some() {
            return can_reply;
        }
        self.ring.used_count() != 0
    }

    /// A slot retained for a reply belongs to the old CID generation.
    pub fn discard_deferred(&mut self) -> Result<()> {
        if let Some((slot, _)) = self.deferred.take() {
            self.post_rx(slot)?;
            self.notify();
        }
        Ok(())
    }

    pub fn notify(&self) {
        if self.ring.should_notify() {
            self.ring.notify();
        }
    }

    fn post_rx(&mut self, slot: usize) -> Result<()> {
        self.post(slot, self.buffers.len, true)
    }

    fn post(&mut self, slot: usize, len: usize, write: bool) -> Result<()> {
        let buffer = Buffer::new(self.buffers.data[slot].dma_addr(), len, write)?;
        debug_assert_ne!(self.free & (1 << slot), 0);
        // SAFETY: the slot is CPU-owned and inside a coherent allocation owned
        // alongside the ring. The queue won't access it until reclaim succeeds.
        let token = unsafe { self.ring.add(&[buffer]) }?;
        self.slots[usize::from(token)] = Some(slot);
        self.free &= !(1 << slot);
        Ok(())
    }

    fn reclaim(&mut self, max_len: Option<u32>) -> Result<Option<(usize, usize)>> {
        let used = usize::from(self.ring.used_count());
        if used == 0 {
            return Ok(None);
        }
        if used > DEPTH - self.available() {
            return Err(Error::BadQueue);
        }
        let (token, len) = self.ring.reclaim_next(max_len, |token| {
            self.slots
                .get(usize::from(token))
                .is_some_and(Option::is_some)
        })?;
        let slot = self.slots[usize::from(token)]
            .take()
            .ok_or(Error::BadQueue)?;
        self.free |= 1 << slot;
        Ok(Some((slot, len as usize)))
    }
}

impl StagedQueue {
    pub fn allocate(device: &mut Device, index: u16, dma: &DeviceDma, len: usize) -> Result<Self> {
        let ring = SplitRing::allocate(device, index, dma)?;
        let buffers = Buffers::allocate(dma, len)?;
        Ok(Self { ring, buffers })
    }
}

impl Buffers {
    fn allocate(dma: &DeviceDma, len: usize) -> Result<Self> {
        let mut data = Vec::new();
        data.try_reserve_exact(DEPTH).map_err(|_| Error::DmaError)?;
        for _ in 0..DEPTH {
            data.push(dma.coherent_array_zero(len).map_err(|_| Error::DmaError)?);
        }
        Ok(Self { data, len })
    }
}
