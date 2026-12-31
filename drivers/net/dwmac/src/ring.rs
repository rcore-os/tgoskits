//! DWMAC 4.xx normal descriptor rings and `rdif-eth` queue endpoints.

use core::{array, mem::ManuallyDrop, num::NonZeroUsize};

use dma_api::{CoherentArray, DeviceDma};
use rdif_eth::{
    DmaBuffer, IRxQueue, ITxQueue, NetError, NetQueueId, QueueConfig, QueueStopState, RxCompletion,
    SubmitError, TxNotify, TxSubmitOptions,
};

use crate::registers::{
    DMA_CHAN0_RX_CONTROL, DMA_CHAN0_RX_END_ADDR, DMA_CHAN0_TX_END_ADDR, DMA_CONTROL_SR, Registers,
};

pub(crate) const RING_SIZE: usize = 64;
pub(crate) const RX_BUFFER_SIZE: usize = 2048;
pub(crate) const MAX_TX_FRAME_SIZE: usize = 1536;
pub(crate) const DMA_ALIGN: usize = 256;
pub(crate) const DESCRIPTOR_WORDS: usize = 4;
pub(crate) const DESCRIPTOR_BYTES: usize = 16;

// TX descriptor bits (DWMAC 4.xx normal format).
const TDES2_BUFFER1_SIZE_MASK: u32 = 0x3fff;
const TDES2_IOC: u32 = 1 << 31;
const TDES3_PACKET_SIZE_MASK: u32 = 0x7fff;
const TDES3_LD: u32 = 1 << 28;
const TDES3_FD: u32 = 1 << 29;
const TDES3_OWN: u32 = 1 << 31;

// RX descriptor bits (DWMAC 4.xx normal format).
const RDES3_PACKET_SIZE_MASK: u32 = 0x7fff;
const RDES3_ERROR_SUMMARY: u32 = 1 << 15;
const RDES3_BUFFER1_VALID_ADDR: u32 = 1 << 24;
const RDES3_LD: u32 = 1 << 28;
const RDES3_FD: u32 = 1 << 29;
const RDES3_CONTEXT_DESCRIPTOR: u32 = 1 << 30;
const RDES3_IOC: u32 = 1 << 30;
const RDES3_OWN: u32 = 1 << 31;

const ETH_FCS_LEN: usize = 4;

/// Owned descriptor ring paired with move-only DMA packet buffers.
pub(crate) struct Ring {
    dma: DeviceDma,
    words: ManuallyDrop<CoherentArray<u32>>,
    buffers: [Option<DmaBuffer>; RING_SIZE],
    next_submit: usize,
    next_reclaim: usize,
    max_dma_addr: u64,
    stop: QueueStopState,
    exposed: bool,
}

impl Ring {
    pub(crate) fn new(dma: DeviceDma, stop: QueueStopState) -> Result<Self, NetError> {
        let max_dma_addr = dma.info().constraints().max_dma_addr;
        let words = dma
            .coherent_array_zero_with_align(RING_SIZE * DESCRIPTOR_WORDS, DMA_ALIGN)
            .map_err(NetError::from)?;
        let base = words.dma_addr().as_u64();
        if !ring_range_valid(base, RING_SIZE, DESCRIPTOR_BYTES, max_dma_addr) {
            return Err(NetError::InvalidParts);
        }
        Ok(Self {
            dma,
            words: ManuallyDrop::new(words),
            buffers: array::from_fn(|_| None),
            next_submit: 0,
            next_reclaim: 0,
            max_dma_addr,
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
            dma_mask: self.max_dma_addr,
            align: DMA_ALIGN,
            buf_size: RX_BUFFER_SIZE,
            ring_size: RING_SIZE + usize::from(rx),
        }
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

    fn publish(&mut self, buffer: DmaBuffer, des2: u32, des3: u32) -> usize {
        let index = self.next_submit;
        let addr = buffer.bus_addr();
        let word = index * DESCRIPTOR_WORDS;
        self.words.set_cpu(word, (addr as u32).to_le());
        self.words.set_cpu(word + 1, ((addr >> 32) as u32).to_le());
        self.words.set_cpu(word + 2, des2.to_le());
        self.buffers[index] = Some(buffer);
        self.exposed = true;
        // Publish address, length, and prepared packet bytes before handing OWN to DMA.
        mbarrier::wmb();
        self.words.set_cpu(word + 3, (des3 | TDES3_OWN).to_le());
        mbarrier::wmb();
        self.next_submit = (index + 1) % RING_SIZE;
        index
    }

    fn completed_status(&self) -> Option<u32> {
        self.buffers[self.next_reclaim].as_ref()?;
        let word = self.next_reclaim * DESCRIPTOR_WORDS;
        let status = u32::from_le(self.words.read_cpu(word + 3)?);
        if status & TDES3_OWN != 0 {
            return None;
        }
        // DMA writes packet bytes and write-back status before clearing OWN.
        mbarrier::rmb();
        Some(status)
    }

    fn take_completed(&mut self) -> Option<DmaBuffer> {
        let index = self.next_reclaim;
        let buffer = self.buffers[index].take()?;
        let word = index * DESCRIPTOR_WORDS;
        for offset in 0..DESCRIPTOR_WORDS {
            self.words.set_cpu(word + offset, 0);
        }
        self.next_reclaim = (index + 1) % RING_SIZE;
        Some(buffer)
    }

    fn tail_addr(&self, submitted_index: usize) -> u32 {
        (self.base() + ((submitted_index + 1) * DESCRIPTOR_BYTES) as u64) as u32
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
            // confirmed the controller reset before releasing queued buffers.
            unsafe { buffer.complete_from_cpu_after_stop() };
        }
        // SAFETY: either the ring was never exposed to hardware or
        // `shutdown()` confirmed the controller reset before freeing it.
        unsafe { ManuallyDrop::drop(&mut self.words) };
    }
}

pub(crate) struct TxQueue {
    regs: Registers,
    ring: Ring,
    pending_tail: Option<u32>,
}

impl TxQueue {
    pub(crate) fn new(regs: Registers, ring: Ring) -> Self {
        Self {
            regs,
            ring,
            pending_tail: None,
        }
    }

    fn submit_inner(&mut self, buffer: DmaBuffer, notify: TxNotify) -> Result<(), SubmitError> {
        if !self.ring.is_running() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        let length = buffer.len();
        if length == 0 || length > MAX_TX_FRAME_SIZE {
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
        if let Err(error) = buffer.prepare_and_mark_in_flight() {
            return Err(SubmitError::new(buffer, error));
        }
        let (des2, des3) = encode_tx_desc(length as u32);
        let index = self.ring.publish(buffer, des2, des3);
        let tail = self.ring.tail_addr(index);
        match notify {
            TxNotify::Immediate => {
                self.pending_tail = None;
                self.regs.write(DMA_CHAN0_TX_END_ADDR, tail);
                self.regs.commit();
            }
            TxNotify::Deferred => {
                self.pending_tail = Some(tail);
            }
        }
        Ok(())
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
        self.submit_inner(buffer, TxNotify::Immediate)
    }

    fn submit_with_options(
        &mut self,
        buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> Result<(), SubmitError> {
        if options.checksum.is_some() {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        self.submit_inner(buffer, options.notify)
    }

    fn flush(&mut self) {
        if !self.ring.is_running() {
            self.pending_tail = None;
            return;
        }
        if let Some(tail) = self.pending_tail.take() {
            self.regs.write(DMA_CHAN0_TX_END_ADDR, tail);
            self.regs.commit();
        }
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        self.ring.completed_status()?;
        let buffer = self.ring.take_completed()?;
        // SAFETY: `completed_status()` confirmed the hardware OWN bit cleared.
        unsafe { buffer.complete_tx() };
        Some(buffer)
    }
}

pub(crate) struct RxQueue {
    regs: Registers,
    ring: Ring,
    started: bool,
}

impl RxQueue {
    pub(crate) fn new(regs: Registers, ring: Ring) -> Self {
        Self {
            regs,
            ring,
            started: false,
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
        if buffer.len() < RX_BUFFER_SIZE {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        if let Err(error) =
            self.ring
                .accepts_buffer(&buffer, RX_BUFFER_SIZE, dma_api::DmaDirection::FromDevice)
        {
            return Err(SubmitError::new(buffer, error));
        }
        if !self.ring.has_room() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        if let Err(error) = buffer.prepare_and_mark_in_flight() {
            return Err(SubmitError::new(buffer, error));
        }
        let index = self.ring.publish(buffer, 0, encode_rx_read_des3());
        let tail = self.ring.tail_addr(index);
        self.regs.write(DMA_CHAN0_RX_END_ADDR, tail);
        if !self.started {
            self.regs.update(DMA_CHAN0_RX_CONTROL, 0, DMA_CONTROL_SR);
            self.started = true;
        }
        self.regs.commit();
        Ok(())
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        let status = self.ring.completed_status()?;
        let buffer = self.ring.take_completed()?;
        let (dma_len, packet_len) = decode_rx_completion_lens(status, RX_BUFFER_SIZE);
        // SAFETY: `completed_status()` confirmed hardware returned the RX descriptor;
        // `dma_len` covers the raw device-written bytes (including FCS) or the full
        // posted range on error/malformed descriptors.
        unsafe { buffer.complete_for_cpu(dma_len.min(buffer.len())) };
        Some(RxCompletion::from_cpu(buffer, packet_len))
    }
}

const fn encode_tx_desc(len: u32) -> (u32, u32) {
    let des2 = (len & TDES2_BUFFER1_SIZE_MASK) | TDES2_IOC;
    let des3 = (len & TDES3_PACKET_SIZE_MASK) | TDES3_FD | TDES3_LD;
    (des2, des3)
}

const fn encode_rx_read_des3() -> u32 {
    RDES3_BUFFER1_VALID_ADDR | RDES3_IOC
}

/// Validates a write-back `RDES3` word and returns `(dma_written_len, payload_len_without_fcs)`.
///
/// Error, context, multi-descriptor, or out-of-range completions invalidate the
/// full posted buffer (`buf_size`) while delivering length `0`.
const fn decode_rx_completion_lens(rdes3: u32, buf_size: usize) -> (usize, usize) {
    if rdes3 & RDES3_OWN != 0 || rdes3 & RDES3_CONTEXT_DESCRIPTOR != 0 {
        return (buf_size, 0);
    }
    let single_desc_ok =
        rdes3 & (RDES3_FD | RDES3_LD | RDES3_ERROR_SUMMARY) == (RDES3_FD | RDES3_LD);
    if !single_desc_ok {
        return (buf_size, 0);
    }
    let raw_len = (rdes3 & RDES3_PACKET_SIZE_MASK) as usize;
    if raw_len < ETH_FCS_LEN || raw_len > buf_size {
        return (buf_size, 0);
    }
    (raw_len, raw_len - ETH_FCS_LEN)
}

const fn buffer_range_fits_max_addr(addr: u64, len: usize, max_dma_addr: u64) -> bool {
    if len == 0 {
        return false;
    }
    match addr.checked_add((len - 1) as u64) {
        Some(last) => last <= max_dma_addr,
        None => false,
    }
}

fn ring_range_valid(base: u64, ring_size: usize, desc_bytes: usize, max_dma_addr: u64) -> bool {
    let Some(total_bytes) = ring_size.checked_mul(desc_bytes) else {
        return false;
    };
    if total_bytes == 0 || !buffer_range_fits_max_addr(base, total_bytes, max_dma_addr) {
        return false;
    }
    let Ok(total_u32) = u32::try_from(total_bytes) else {
        return false;
    };
    // Tail pointer registers only hold the low 32 bits, so base + ring_size * stride
    // must not wrap across a 4 GiB boundary.
    (base as u32).checked_add(total_u32).is_some()
}

#[cfg(test)]
mod tests {
    extern crate ax_runtime as _;
    use super::*;

    #[test]
    fn tx_descriptor_encoding_sets_single_frame_and_ioc() {
        let (des2, des3) = encode_tx_desc(1514);
        assert_eq!(des2, 1514 | TDES2_IOC);
        assert_eq!(des3, 1514 | TDES3_FD | TDES3_LD);
        assert_eq!(des3 & TDES3_OWN, 0);
    }

    #[test]
    fn rx_descriptor_decode_strips_fcs_and_rejects_bad_frames() {
        let good = RDES3_FD | RDES3_LD | 64;
        assert_eq!(decode_rx_completion_lens(good, RX_BUFFER_SIZE), (64, 60));
        assert_eq!(
            decode_rx_completion_lens(good | RDES3_OWN, RX_BUFFER_SIZE),
            (RX_BUFFER_SIZE, 0)
        );
        assert_eq!(
            decode_rx_completion_lens(good | RDES3_ERROR_SUMMARY, RX_BUFFER_SIZE),
            (RX_BUFFER_SIZE, 0)
        );
        assert_eq!(
            decode_rx_completion_lens(RDES3_CONTEXT_DESCRIPTOR | 64, RX_BUFFER_SIZE),
            (RX_BUFFER_SIZE, 0)
        );
        assert_eq!(
            decode_rx_completion_lens(RDES3_FD | 64, RX_BUFFER_SIZE),
            (RX_BUFFER_SIZE, 0)
        );
        assert_eq!(
            decode_rx_completion_lens(RDES3_FD | RDES3_LD | 3, RX_BUFFER_SIZE),
            (RX_BUFFER_SIZE, 0)
        );
        assert_eq!(
            decode_rx_completion_lens(
                RDES3_FD | RDES3_LD | (RX_BUFFER_SIZE as u32 + 1),
                RX_BUFFER_SIZE
            ),
            (RX_BUFFER_SIZE, 0)
        );
    }

    #[test]
    fn ring_validation_rejects_4gib_boundary_crossing_and_address_overflow() {
        let max_dma_addr = u32::MAX as u64;
        assert!(ring_range_valid(
            0x1000_0000,
            RING_SIZE,
            DESCRIPTOR_BYTES,
            max_dma_addr
        ));
        assert!(!ring_range_valid(
            0xffff_fc00,
            RING_SIZE,
            DESCRIPTOR_BYTES,
            max_dma_addr
        ));
        assert!(!ring_range_valid(
            0x1_0000_0000,
            RING_SIZE,
            DESCRIPTOR_BYTES,
            max_dma_addr
        ));
        assert!(ring_range_valid(
            0x1_0000_0000,
            RING_SIZE,
            DESCRIPTOR_BYTES,
            u64::MAX
        ));
        assert!(buffer_range_fits_max_addr(0x1000, 1, 0x1000));
        assert!(!buffer_range_fits_max_addr(0x1001, 1, 0x1000));
        assert!(buffer_range_fits_max_addr(0x0fff, 2, 0x1000));
        assert!(!buffer_range_fits_max_addr(0x0fff, 3, 0x1000));
    }

    #[test]
    fn ring_drop_retains_exposed_descriptors_until_stop_is_confirmed() {
        use dma_api::host::CountingDma;

        static DMA: CountingDma = CountingDma::new();
        let dma = DMA.device();

        let before = DMA.live();

        // Unexposed ring must be released without leaking.
        let unexposed = Ring::new(dma.clone(), QueueStopState::new()).unwrap();
        drop(unexposed);
        assert_eq!(DMA.live(), before);

        // Exposed ring dropped without stop proof must stay allocated.
        let stop_failed = QueueStopState::new();
        let mut exposed_unconfirmed = Ring::new(dma.clone(), stop_failed.clone()).unwrap();
        exposed_unconfirmed.mark_exposed();
        stop_failed.begin_shutdown();
        drop(exposed_unconfirmed);
        assert_eq!(DMA.live(), before + 1);

        // Exposed ring dropped after confirmed shutdown must be released.
        let stop_ok = QueueStopState::new();
        let mut exposed_stopped = Ring::new(dma, stop_ok.clone()).unwrap();
        exposed_stopped.mark_exposed();
        stop_ok.begin_shutdown();
        stop_ok.confirm_stopped();
        drop(exposed_stopped);
        assert_eq!(DMA.live(), before + 1);
    }
}
