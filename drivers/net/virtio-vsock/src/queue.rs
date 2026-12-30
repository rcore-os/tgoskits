//! Each submitted descriptor owns one contiguous DMA allocation until completion.

use alloc::vec::Vec;
use core::array;

use ax_virtio_queue::{Buffer, RegisterLock, RingRegions, SplitRing};
use dma_api::{CoherentArray, DeviceDma};
use virtio_drivers::{Error, transport::Transport};
use virtio_spec::vsock::{Event, Hdr};
use zerocopy::IntoBytes;

const RX: u16 = 0;
const TX: u16 = 1;
const EVENTS: u16 = 2;
pub(super) const DEPTH: usize = 32;
const EVENT_DEPTH: usize = 8;
const FRAME: usize = 8192;
pub(super) const MAX_PAYLOAD: usize = FRAME - size_of::<Hdr>();
type Slot = CoherentArray<u8>;

/// All fallible provisioning precedes the first write of a queue address.
struct Allocation<const N: usize> {
    index: u16,
    regions: RingRegions<N>,
    buffers: Vec<Slot>,
}

impl<const N: usize> Allocation<N> {
    fn allocate(
        transport: &mut impl Transport,
        dma: &DeviceDma,
        index: u16,
        size: usize,
    ) -> Result<Self, Error> {
        let regions = SplitRing::allocate(transport, index, dma)?;
        let mut buffers = Vec::with_capacity(N);
        for _ in 0..N {
            buffers.push(dma.coherent_array_zero(size).map_err(|_| Error::DmaError)?);
        }
        Ok(Self {
            index,
            regions,
            buffers,
        })
    }

    fn program(self, transport: &mut impl Transport) -> Queue<N> {
        // SAFETY: Only Queues::prepare calls this on its own transport. All
        // allocations are retained together until the device confirms reset.
        let ring = unsafe { SplitRing::program(transport, self.regions) };
        ring.set_driver_notify(true);
        Queue {
            index: self.index,
            ring,
            free: self.buffers,
            posted: array::from_fn(|_| None),
        }
    }
}

pub(super) struct Queue<const N: usize> {
    index: u16,
    ring: SplitRing<N>,
    free: Vec<Slot>,
    posted: [Option<Slot>; N],
}

impl<const N: usize> Queue<N> {
    pub(super) fn available(&self) -> usize {
        self.free.len()
    }

    fn post(&mut self, slot: Slot, bytes: usize) -> Result<(), Error> {
        let descriptor = Buffer::new(slot.dma_addr(), bytes, self.index != TX)?;
        // SAFETY: DMA reads only initialized bytes of a TX slot, or writes
        // within one RX/event slot. No CPU access resumes before reclamation.
        // The owner of a posted slot moves into the matching head entry.
        let head = unsafe { self.ring.add(&[descriptor]) }?;
        self.posted[usize::from(head)] = Some(slot);
        Ok(())
    }

    fn notify(&self, registers: &impl RegisterLock<State: Transport>) {
        if self.ring.should_notify() {
            self.ring.order_before_notify();
            registers.with(|t| t.notify(self.index));
        }
    }

    fn fill(&mut self) -> Result<(), Error> {
        while let Some(slot) = self.free.pop() {
            let size = slot.len();
            self.post(slot, size)?;
        }
        Ok(())
    }

    fn reclaim(&mut self, limit: Option<u32>) -> Result<Option<(Slot, usize)>, Error> {
        if self.ring.used_count() == 0 {
            return Ok(None);
        }
        let (head, bytes) = self.ring.reclaim_next(limit, |token| {
            self.posted
                .get(usize::from(token))
                .is_some_and(Option::is_some)
        })?;
        let slot = self.posted[usize::from(head)]
            .take()
            .ok_or(Error::WrongToken)?;
        Ok(Some((slot, bytes as usize)))
    }

    pub(super) fn receive<R>(
        &mut self,
        registers: &impl RegisterLock<State: Transport>,
        consume: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, Error> {
        let limit = if self.index == EVENTS {
            size_of::<Event>()
        } else {
            FRAME
        };
        let Some((slot, used)) = self.reclaim(Some(limit as u32))? else {
            return Ok(None);
        };
        let value = slot.read_with_cpu(used, consume);
        self.post(slot, limit)?;
        self.notify(registers);
        Ok(Some(value))
    }

    pub(super) fn reap(&mut self) -> Result<(), Error> {
        while let Some((slot, _)) = self.reclaim(None)? {
            self.free.push(slot);
        }
        Ok(())
    }

    pub(super) fn transmit(
        &mut self,
        registers: &impl RegisterLock<State: Transport>,
        header: Hdr,
        data: &[u8],
    ) -> Result<(), Error> {
        if data.len() > MAX_PAYLOAD {
            return Err(Error::InvalidParam);
        }
        let mut slot = self.free.pop().ok_or(Error::QueueFull)?;
        let len = size_of::<Hdr>() + data.len();
        slot.write_with_cpu(len, |frame| {
            let (prefix, payload) = frame.split_at_mut(size_of::<Hdr>());
            prefix.copy_from_slice(header.as_bytes());
            payload.copy_from_slice(data);
        });
        self.post(slot, len)?;
        self.notify(registers);
        Ok(())
    }
}

pub(super) struct Queues {
    pub(super) rx: Queue<DEPTH>,
    pub(super) tx: Queue<DEPTH>,
    pub(super) events: Queue<EVENT_DEPTH>,
}

impl Queues {
    pub(super) fn prepare(transport: &mut impl Transport, dma: &DeviceDma) -> Result<Self, Error> {
        let rx = Allocation::allocate(transport, dma, RX, FRAME)?;
        let tx = Allocation::allocate(transport, dma, TX, FRAME)?;
        let events = Allocation::allocate(transport, dma, EVENTS, size_of::<Event>())?;
        Ok(Self {
            rx: rx.program(transport),
            tx: tx.program(transport),
            events: events.program(transport),
        })
    }

    pub(super) fn start(
        &mut self,
        registers: &impl RegisterLock<State: Transport>,
    ) -> Result<(), Error> {
        self.rx.fill()?;
        self.events.fill()?;
        registers.with(Transport::finish_init);
        self.rx.notify(registers);
        self.events.notify(registers);
        Ok(())
    }
}
