//! Split rings with fixed descriptor heads and queue-owned coherent DMA.

use alloc::sync::Arc;
use core::{
    mem::ManuallyDrop,
    ptr::{self, NonNull},
    sync::atomic::{AtomicU16, Ordering},
};

use rdif_audio::{Error, locking::AudioLocks};
use virtio_drivers::{BufferDirection, Hal, PhysAddr};

use crate::{Shared, transport::QueueIndex};

pub(crate) const SIZE: usize = 32;
pub(crate) const SLOT_BYTES: usize = virtio_drivers::PAGE_SIZE;
pub(crate) const MAX_SLOTS: usize = 8;
const CHAIN: usize = 3;
const DESC_BYTES: usize = 16;
const AVAIL: usize = SIZE * DESC_BYTES;
const USED: usize = (AVAIL + 4 + 2 * SIZE).next_multiple_of(4);
const NEXT: u16 = 1;
const WRITE: u16 = 2;

struct Dma<H: Hal> {
    phys: PhysAddr,
    virt: NonNull<u8>,
    pages: usize,
    hal: core::marker::PhantomData<fn() -> H>,
}

pub(crate) struct Addresses {
    pub desc: PhysAddr,
    pub avail: PhysAddr,
    pub used: PhysAddr,
}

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

pub(crate) struct Queue<H: Hal, L: AudioLocks> {
    dma: ManuallyDrop<Dma<H>>,
    shared: Arc<Shared<L>>,
    index: QueueIndex,
    slots: usize,
    avail: u16,
    used: u16,
    pending: u16,
}

impl<H: Hal, L: AudioLocks> Queue<H, L> {
    pub(crate) fn new(
        shared: &Arc<Shared<L>>,
        index: QueueIndex,
        slots: usize,
    ) -> Result<Self, Error> {
        assert!((1..=MAX_SLOTS).contains(&slots));
        let dma = Dma::new(1 + slots)?;
        let desc = dma.paddr();
        let end = desc
            .checked_add(((1 + slots) * SLOT_BYTES) as u64)
            .ok_or(Error::Device)?;
        if desc % SLOT_BYTES as u64 != 0 || end <= desc {
            return Err(Error::Device);
        }
        let addresses = Addresses {
            desc,
            avail: desc + AVAIL as u64,
            used: desc + USED as u64,
        };
        dma_before_mmio();
        shared.setup_queue(index, addresses)?;
        Ok(Self {
            dma: ManuallyDrop::new(dma),
            shared: Arc::clone(shared),
            index,
            slots,
            avail: 0,
            used: 0,
            pending: 0,
        })
    }

    /// Copies into an idle packet slot. Ownership changes only in `submit`.
    pub(crate) fn write(&mut self, slot: usize, offset: usize, bytes: &[u8]) {
        assert!(!self.in_flight(slot));
        let base = self.packet_offset(slot, offset, bytes.len());
        // SAFETY: This part of the packet has been bounds-checked and is driver-owned.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), self.dma.vaddr(base).as_ptr(), bytes.len())
        };
    }

    pub(crate) fn clear(&mut self, slot: usize, offset: usize, len: usize) {
        assert!(!self.in_flight(slot));
        let base = self.packet_offset(slot, offset, len);
        // SAFETY: This part of the packet has been bounds-checked and is driver-owned.
        unsafe { ptr::write_bytes(self.dma.vaddr(base).as_ptr(), 0, len) };
    }

    /// Reads an idle packet slot, including a packet returned by `pop`.
    pub(crate) fn read(&self, slot: usize, offset: usize, bytes: &mut [u8]) {
        assert!(!self.in_flight(slot));
        let base = self.packet_offset(slot, offset, bytes.len());
        // SAFETY: `pop` has returned this packet to the driver after a DMA read barrier.
        // The range is checked and the destination belongs to the caller.
        unsafe {
            ptr::copy_nonoverlapping(
                self.dma.vaddr(base).as_ptr(),
                bytes.as_mut_ptr(),
                bytes.len(),
            )
        };
    }

    pub(crate) fn submit(&mut self, slot: usize, buffers: &[Buffer]) {
        assert!(!self.in_flight(slot));
        assert!((1..=CHAIN).contains(&buffers.len()));
        let head = slot * CHAIN;
        for (index, buffer) in buffers.iter().enumerate() {
            let offset = self.packet_offset(slot, buffer.offset, buffer.len);
            let next = index + 1 < buffers.len();
            let flags = (if next { NEXT } else { 0 }) | (if buffer.writable { WRITE } else { 0 });
            let desc = self.dma.vaddr((head + index) * DESC_BYTES).as_ptr();
            // SAFETY: This preassigned chain is idle, aligned, wholly inside the descriptor
            // table, and inaccessible to the device until the available index is published.
            unsafe {
                desc.cast::<u64>()
                    .write((self.dma.paddr() + offset as u64).to_le());
                desc.add(8).cast::<u32>().write((buffer.len as u32).to_le());
                desc.add(12).cast::<u16>().write(flags.to_le());
                desc.add(14)
                    .cast::<u16>()
                    .write(((head + index + 1) as u16).to_le());
            }
        }
        let avail_offset = AVAIL + 4 + 2 * (usize::from(self.avail) % SIZE);
        // SAFETY: The driver owns this aligned ring entry until it publishes the new index.
        unsafe {
            self.dma
                .vaddr(avail_offset)
                .as_ptr()
                .cast::<u16>()
                .write((head as u16).to_le())
        };
        self.pending |= 1 << slot;
        self.avail = self.avail.wrapping_add(1);
        // The device may see avail.idx before it observes the doorbell. Publish the
        // payload, descriptor chain and avail entry to DMA before updating the index.
        mbarrier::wmb();
        self.index_at(AVAIL + 2)
            .store(self.avail.to_le(), Ordering::Release);
    }

    pub(crate) fn notify(&self) -> Result<(), Error> {
        // Order the available-ring memory writes before the notification MMIO write.
        dma_before_mmio();
        self.shared.notify(self.index)
    }

    pub(crate) fn pop(&mut self) -> Result<Option<Used>, Error> {
        let written =
            u16::from_le(self.index_at(USED + 2).load(Ordering::Acquire)).wrapping_sub(self.used);
        if written == 0 {
            return Ok(None);
        }
        if u32::from(written) > self.pending.count_ones() {
            return Err(Error::Device);
        }
        // After observing used.idx, order device DMA writes to the used element
        // and payload before the CPU reads either, even outside the inner shareable domain.
        mbarrier::rmb();
        let used = self
            .dma
            .vaddr(USED + 4 + 8 * (usize::from(self.used) % SIZE))
            .as_ptr()
            .cast::<u32>();
        // SAFETY: The observed index and DMA barrier make this aligned used entry
        // visible. The device cannot wrap back to it before the driver reuses its chain.
        let (head, len) = unsafe {
            (
                u32::from_le(used.read_volatile()),
                u32::from_le(used.add(1).read_volatile()),
            )
        };
        let head = head as usize;
        let slot = head / CHAIN;
        if !head.is_multiple_of(CHAIN) || slot >= self.slots || !self.in_flight(slot) {
            return Err(Error::Device);
        }
        self.pending &= !(1 << slot);
        self.used = self.used.wrapping_add(1);
        Ok(Some(Used {
            slot,
            len: len as usize,
        }))
    }

    pub(crate) fn suppress_irqs(&mut self) {
        self.index_at(AVAIL).store(1u16.to_le(), Ordering::Release);
    }

    fn in_flight(&self, slot: usize) -> bool {
        assert!(slot < self.slots);
        self.pending & (1 << slot) != 0
    }

    fn packet_offset(&self, slot: usize, offset: usize, len: usize) -> usize {
        assert!(slot < self.slots && offset < SLOT_BYTES && len <= SLOT_BYTES - offset);
        (slot + 1) * SLOT_BYTES + offset
    }

    fn index_at(&self, offset: usize) -> &AtomicU16 {
        // SAFETY: Only the aligned, initialized 16-bit split-ring index/flags fields are
        // referenced here. The device and driver access each shared field atomically.
        unsafe { AtomicU16::from_ptr(self.dma.vaddr(offset).as_ptr().cast()) }
    }
}

impl<H: Hal, L: AudioLocks> Drop for Queue<H, L> {
    fn drop(&mut self) {
        if self.shared.reset().is_ok() {
            // SAFETY: Device-wide reset has been read back as zero. DMA has stopped and
            // no other owner can access this queue. Drop the allocation exactly once.
            unsafe { ManuallyDrop::drop(&mut self.dma) };
        }
    }
}

// SAFETY: A DMA allocation is uniquely owned and accessed only by its queue owner and device.
// Hal deallocation is valid on any CPU to which the queue owner may move.
unsafe impl<H: Hal> Send for Dma<H> {}

impl<H: Hal> Dma<H> {
    fn new(pages: usize) -> Result<Self, Error> {
        // TaskTransport rejects ACCESS_PLATFORM before any queue is allocated.
        let (phys, virt) = H::dma_alloc(pages, BufferDirection::Both, false);
        if phys == 0 {
            return Err(Error::NoMemory);
        }
        Ok(Self {
            phys,
            virt,
            pages,
            hal: core::marker::PhantomData,
        })
    }

    fn paddr(&self) -> PhysAddr {
        self.phys
    }

    fn vaddr(&self, offset: usize) -> NonNull<u8> {
        assert!(offset < self.pages * SLOT_BYTES);
        // SAFETY: The offset lies within the live, non-null DMA allocation.
        unsafe { self.virt.add(offset) }
    }
}

impl<H: Hal> Drop for Dma<H> {
    fn drop(&mut self) {
        // SAFETY: This allocation has not been exposed, or device reset was confirmed.
        // The values and platform-access mode match the corresponding allocation.
        unsafe { H::dma_dealloc(self.phys, self.virt, self.pages, false) };
    }
}

fn dma_before_mmio() {
    #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
    // SAFETY: This orders normal memory writes before device outputs, with no direct memory access.
    unsafe {
        core::arch::asm!("fence w,o", options(nostack));
    }
    #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
    mbarrier::mb();
}
