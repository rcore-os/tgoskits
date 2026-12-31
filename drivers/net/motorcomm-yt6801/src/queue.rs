use core::{array, mem::ManuallyDrop, num::NonZeroUsize};

use dma_api::{CoherentArray, DeviceDma};
use rdif_eth::{
    DmaBuffer, IRxQueue, ITxQueue, NetError, NetQueueId, QueueConfig, QueueStopState, RxCompletion,
    SubmitError,
};

use crate::{
    BUFFER_SIZE, DESCRIPTOR_BYTES, DESCRIPTOR_WORDS, DMA_ALIGN, OWN, RING_SIZE,
    registers::{RX_CONTROL, RX_TAIL, Registers, TX_TAIL},
};

pub(crate) struct Ring {
    dma: DeviceDma,
    words: ManuallyDrop<CoherentArray<u32>>,
    buffers: [Option<DmaBuffer>; RING_SIZE],
    next_submit: usize,
    next_reclaim: usize,
    dma_mask: u64,
    stop: QueueStopState,
    exposed: bool,
}

impl Ring {
    pub(crate) fn new(dma: &DeviceDma, stop: QueueStopState) -> Result<Self, NetError> {
        let words = dma
            .coherent_array_zero_with_align(RING_SIZE * DESCRIPTOR_WORDS, DMA_ALIGN)
            .map_err(NetError::from)?;
        if (words.dma_addr().as_u64() as u32)
            .checked_add((RING_SIZE * DESCRIPTOR_BYTES) as u32)
            .is_none()
        {
            return Err(NetError::InvalidParts);
        }
        Ok(Self {
            dma: dma.clone(),
            words: ManuallyDrop::new(words),
            buffers: array::from_fn(|_| None),
            next_submit: 0,
            next_reclaim: 0,
            dma_mask: dma.info().constraints().addr_mask,
            stop,
            exposed: false,
        })
    }

    pub(crate) fn base(&self) -> u64 {
        self.words.dma_addr().as_u64()
    }

    pub(crate) fn mark_exposed(&mut self) {
        self.exposed = true;
    }

    fn is_running(&self) -> bool {
        self.stop.is_running()
    }

    fn config(&self, rx: bool) -> QueueConfig {
        QueueConfig {
            dma_mask: self.dma_mask,
            align: DMA_ALIGN,
            buf_size: BUFFER_SIZE,
            ring_size: RING_SIZE + usize::from(rx),
        }
    }

    fn publish(&mut self, buffer: DmaBuffer, length: u32, control: u32) {
        let index = self.next_submit;
        let address = buffer.bus_addr();
        self.words.set_cpu(index * 4, (address as u32).to_le());
        self.words
            .set_cpu(index * 4 + 1, ((address >> 32) as u32).to_le());
        self.words.set_cpu(index * 4 + 2, length.to_le());
        self.buffers[index] = Some(buffer);
        self.exposed = true;
        // Publish all address, length and packet writes before giving DMA OWN.
        mbarrier::wmb();
        self.words.set_cpu(index * 4 + 3, (control | OWN).to_le());
        mbarrier::wmb();
        self.next_submit = (index + 1) % RING_SIZE;
    }

    fn completed(&self) -> Option<u32> {
        self.buffers[self.next_reclaim].as_ref()?;
        let status = u32::from_le(self.words.read_cpu(self.next_reclaim * 4 + 3)?);
        if status & OWN != 0 {
            return None;
        }
        // DMA publishes status after packet writes. CPU may consume only now.
        mbarrier::rmb();
        Some(status)
    }

    fn take_completed(&mut self) -> Option<DmaBuffer> {
        let index = self.next_reclaim;
        let buffer = self.buffers[index].take()?;
        self.next_reclaim = (index + 1) % RING_SIZE;
        Some(buffer)
    }

    fn has_room(&self) -> bool {
        self.buffers[self.next_submit].is_none()
    }

    fn accepts_buffer(
        &self,
        buffer: &DmaBuffer,
        length: usize,
        direction: dma_api::DmaDirection,
    ) -> Result<(), NetError> {
        buffer.validate_for_device(&self.dma, length, NonZeroUsize::MIN, direction)
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        if self.exposed && !self.stop.is_stopped() {
            for buffer in self.buffers.iter().flatten() {
                buffer.quarantine();
            }
            return;
        }
        for buffer in self.buffers.iter_mut().filter_map(Option::take) {
            // SAFETY: either no descriptor was ever published or `shutdown()`
            // confirmed the DMA reset completed before releasing queued buffers.
            unsafe { buffer.complete_from_cpu_after_stop() };
        }
        // SAFETY: either the ring was never exposed to hardware or
        // `shutdown()` confirmed the DMA reset completed before freeing it.
        unsafe { ManuallyDrop::drop(&mut self.words) };
    }
}

pub(crate) struct TxQueue {
    regs: Registers,
    ring: Ring,
}

impl TxQueue {
    pub(crate) fn new(regs: Registers, ring: Ring) -> Self {
        Self { regs, ring }
    }
}

impl ITxQueue for TxQueue {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(0)
    }
    fn config(&self) -> QueueConfig {
        self.ring.config(false)
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if !self.ring.is_running() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        let length = buffer.len();
        if length == 0 || length > 1518 {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        if let Err(error) =
            self.ring
                .accepts_buffer(&buffer, length, dma_api::DmaDirection::ToDevice)
        {
            return Err(SubmitError::new(buffer, error));
        }
        if !self.ring.has_room() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        if let Err(error) = buffer.prepare_for_device() {
            return Err(SubmitError::new(buffer, error));
        }
        if let Err(error) = buffer.mark_in_flight() {
            let _ = buffer.rollback_to_cpu();
            return Err(SubmitError::new(buffer, error));
        }
        self.ring.publish(
            buffer,
            length as u32 | 1 << 31,
            length as u32 | 1 << 29 | 1 << 28,
        );
        self.regs.write(
            TX_TAIL,
            (self.ring.base() + (self.ring.next_submit * DESCRIPTOR_BYTES) as u64) as u32,
        );
        self.regs.commit();
        Ok(())
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        self.ring.completed()?;
        let buffer = self.ring.take_completed()?;
        // SAFETY: `completed()` confirmed the hardware OWN bit cleared.
        unsafe { buffer.complete_tx() };
        Some(buffer)
    }
}

pub(crate) struct RxQueue {
    regs: Registers,
    ring: Ring,
    posted: usize,
}

impl RxQueue {
    pub(crate) fn new(regs: Registers, ring: Ring) -> Self {
        Self {
            regs,
            ring,
            posted: 0,
        }
    }
}

impl IRxQueue for RxQueue {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(0)
    }
    fn config(&self) -> QueueConfig {
        self.ring.config(true)
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if !self.ring.is_running() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        if buffer.len() < BUFFER_SIZE {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        if let Err(error) =
            self.ring
                .accepts_buffer(&buffer, BUFFER_SIZE, dma_api::DmaDirection::FromDevice)
        {
            return Err(SubmitError::new(buffer, error));
        }
        if !self.ring.has_room() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        if let Err(error) = buffer.prepare_for_device() {
            return Err(SubmitError::new(buffer, error));
        }
        if let Err(error) = buffer.mark_in_flight() {
            let _ = buffer.rollback_to_cpu();
            return Err(SubmitError::new(buffer, error));
        }
        self.ring.publish(buffer, 0, 1 << 24 | 1 << 30);
        if self.posted < RING_SIZE {
            self.posted += 1;
            if self.posted != RING_SIZE {
                return Ok(());
            }
            self.regs.write(
                RX_TAIL,
                (self.ring.base() + (RING_SIZE * DESCRIPTOR_BYTES) as u64) as u32,
            );
            self.regs.update(RX_CONTROL, 0, 1);
            log::info!("YT6801 RX ring started at {:#x}", self.ring.base());
        } else {
            self.regs.write(
                RX_TAIL,
                (self.ring.base() + (self.ring.next_submit * DESCRIPTOR_BYTES) as u64) as u32,
            );
        }
        self.regs.commit();
        Ok(())
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        let status = self.ring.completed()?;
        let buffer = self.ring.take_completed()?;
        let length = (status & 0x7fff) as usize;
        let valid = status & (1 << 29 | 1 << 28 | 1 << 15) == (1 << 29 | 1 << 28)
            && (4..=BUFFER_SIZE).contains(&length);
        let (dma_len, packet_len) = if valid {
            (length, length - 4)
        } else {
            (BUFFER_SIZE, 0)
        };
        // SAFETY: `completed()` confirmed hardware returned the RX descriptor;
        // `dma_len` covers the raw device-written bytes (including FCS) or the full
        // posted range on error/malformed descriptors.
        unsafe { buffer.complete_for_cpu(dma_len.min(buffer.len())) };
        Some(RxCompletion::from_cpu(buffer, packet_len))
    }
}

#[cfg(test)]
mod tests {
    use alloc::alloc::{alloc_zeroed, dealloc};
    use core::{
        alloc::Layout,
        ptr::NonNull,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use dma_api::{
        DmaAllocHandle, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId,
        DmaError, DmaMapHandle, DmaOp,
    };

    use super::*;

    struct CountingDma(AtomicUsize);

    impl CountingDma {
        fn live(&self) -> usize {
            self.0.load(Ordering::Acquire)
        }
    }

    impl DmaOp for CountingDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })?;
            Some(unsafe {
                DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout)
            })
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        }

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })?;
            self.0.fetch_add(1, Ordering::AcqRel);
            Some(unsafe {
                DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout)
            })
        }

        unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
            self.0.fetch_sub(1, Ordering::AcqRel);
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
            Ok(())
        }

        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            addr: NonNull<u8>,
            size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            let layout = Layout::from_size_align(size.get(), 1)?;
            Ok(unsafe {
                DmaMapHandle::new(addr, (addr.as_ptr() as usize as u64).into(), layout, None)
            })
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) {}
    }

    #[test]
    fn ring_drop_retains_exposed_descriptors_until_stop_is_confirmed() {
        static DMA: CountingDma = CountingDma(AtomicUsize::new(0));
        let dma = DeviceDma::new(
            DmaDeviceInfo::new(
                DmaDomainId::Direct,
                DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
            ),
            &DMA,
        );
        let before = DMA.live();

        let unexposed = Ring::new(&dma, QueueStopState::new()).unwrap();
        drop(unexposed);
        assert_eq!(DMA.live(), before);

        let stop_failed = QueueStopState::new();
        let mut exposed_unconfirmed = Ring::new(&dma, stop_failed.clone()).unwrap();
        exposed_unconfirmed.mark_exposed();
        stop_failed.begin_shutdown();
        drop(exposed_unconfirmed);
        assert_eq!(DMA.live(), before + 1);

        let stop_ok = QueueStopState::new();
        let mut exposed_stopped = Ring::new(&dma, stop_ok.clone()).unwrap();
        exposed_stopped.mark_exposed();
        stop_ok.begin_shutdown();
        stop_ok.confirm_stopped();
        drop(exposed_stopped);
        assert_eq!(DMA.live(), before + 1);
    }
}
