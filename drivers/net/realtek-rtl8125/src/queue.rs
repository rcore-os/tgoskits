use alloc::{boxed::Box, sync::Arc};
use core::{
    mem::ManuallyDrop,
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, Ordering as AtomicOrdering, fence},
};

use ax_sync::RawSpinLock;
use dma_api::{CoherentArray, DeviceDma};
use log::{Level, debug, info, warn};
use mbarrier::wmb;
use rdif_eth::{
    DmaBuffer, IRxQueue, ITxQueue, NetError, NetQueueId, QueueConfig, QueueStopState, RxCompletion,
    SubmitError, TxChecksumCapabilities, TxNotify, TxSubmitOptions,
};

use crate::{
    DMA_ALIGN, LINK_DOWN_DROP_LOG_INTERVAL, MAX_PACKET, QUEUE_ID0, QUEUE_SIZE, RX_BUF_SIZE,
    RX_IDLE_LOG_INTERVAL, RX_OVERFLOW_REARM_IDLE_POLLS, RX_QUEUE_CONFIG_SIZE,
    RX_RECLAIM_LOG_INTERVAL, RX_START_THRESHOLD, RxFilter, TX_RECLAIM_LOG_INTERVAL,
    TX_SUBMIT_LOG_INTERVAL,
    descriptor::{RxDesc, TxDesc},
    read_status,
    registers::{Regs, irq_has_rx_overflow},
};

pub(crate) type QueueStart = Arc<RawSpinLock<QueueStartState>>;

#[derive(Default)]
pub(crate) struct TxNotificationState {
    pending: bool,
}

impl TxNotificationState {
    fn descriptor_submitted(&mut self, notify: TxNotify) -> bool {
        match notify {
            TxNotify::Immediate => {
                self.pending = false;
                true
            }
            TxNotify::Deferred => {
                self.pending = true;
                false
            }
        }
    }

    fn take_pending(&mut self) -> bool {
        core::mem::take(&mut self.pending)
    }
}

#[derive(Default)]
pub(crate) struct QueueStartState {
    pub(crate) tx_base: Option<u64>,
    pub(crate) rx_base: Option<u64>,
    pub(crate) rx_ready: bool,
    pub(crate) started: bool,
    pub(crate) stopped: bool,
}

pub(crate) struct Rtl8125TxQueue {
    pub(crate) regs: Regs,
    pub(crate) desc: ManuallyDrop<CoherentArray<TxDesc>>,
    pub(crate) dma: DeviceDma,
    pub(crate) dma_mask: u64,
    pub(crate) start: QueueStart,
    pub(crate) stop: QueueStopState,
    pub(crate) buffers: [Option<DmaBuffer>; QUEUE_SIZE],
    pub(crate) next_submit: usize,
    pub(crate) next_reclaim: usize,
    pub(crate) link_up: Arc<AtomicBool>,
    pub(crate) link_down_drops: u64,
    pub(crate) submitted: u64,
    pub(crate) reclaimed: u64,
    pub(crate) notification: TxNotificationState,
}

impl Drop for Rtl8125TxQueue {
    fn drop(&mut self) {
        drop_ring(
            RingKind::Tx,
            &mut self.desc,
            &mut self.buffers,
            &self.start,
            &self.stop,
        );
    }
}

impl ITxQueue for Rtl8125TxQueue {
    fn id(&self) -> NetQueueId {
        QUEUE_ID0
    }

    fn config(&self) -> QueueConfig {
        QueueConfig {
            dma_mask: self.dma_mask,
            align: DMA_ALIGN,
            buf_size: MAX_PACKET,
            ring_size: QUEUE_SIZE,
        }
    }

    fn checksum_capabilities(&self) -> TxChecksumCapabilities {
        TxChecksumCapabilities::TCP_UDP
    }

    fn submit(&mut self, buffer: DmaBuffer) -> core::result::Result<(), SubmitError> {
        self.submit_buffer(buffer, TxSubmitOptions::default())
    }

    fn submit_with_options(
        &mut self,
        buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> core::result::Result<(), SubmitError> {
        self.submit_buffer(buffer, options)
    }

    fn flush(&mut self) {
        if !self.stop.is_running() {
            let _ = self.notification.take_pending();
            return;
        }
        if self.notification.take_pending() {
            self.notify_device();
        }
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        let idx = self.next_reclaim;
        self.buffers[idx].as_ref()?;
        let desc = self.desc.read_cpu(idx)?;
        if desc.is_owned_by_hw() {
            return None;
        }

        acquire_dma_descriptor();
        self.next_reclaim = (idx + 1) % QUEUE_SIZE;
        let buffer = self.buffers[idx].take()?;
        // SAFETY: descriptor OWN bit was observed cleared and ordered by `acquire_dma_descriptor()`.
        unsafe { buffer.complete_tx() };
        self.reclaimed = self.reclaimed.saturating_add(1);
        if let Some(level) = packet_progress_log_level(self.reclaimed, TX_RECLAIM_LOG_INTERVAL) {
            log::log!(
                level,
                "RTL8125 tx reclaimed: idx={idx}, len={}, submitted={}, reclaimed={}, status={:?}",
                desc.len(),
                self.submitted,
                self.reclaimed,
                read_status(self.regs),
            );
        }
        Some(buffer)
    }
}

impl Rtl8125TxQueue {
    fn submit_buffer(
        &mut self,
        buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> core::result::Result<(), SubmitError> {
        if !self.stop.is_running() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        let len = buffer.len();
        if len == 0 || len > MAX_PACKET {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        if let Err(error) = buffer.validate_for_device(
            &self.dma,
            len,
            NonZeroUsize::MIN,
            dma_api::DmaDirection::ToDevice,
        ) {
            return Err(SubmitError::new(buffer, error));
        }

        if !self.observe_link_before_tx(len) {
            self.link_down_drops = self.link_down_drops.saturating_add(1);
            return Err(SubmitError::new(buffer, NetError::LinkDown));
        }

        let idx = self.next_submit;
        let next = (idx + 1) % QUEUE_SIZE;
        if self.buffers[idx].is_some() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }

        let ring_end = idx == QUEUE_SIZE - 1;
        let Some(desc) = TxDesc::new_cpu_owned(buffer.bus_addr(), len, ring_end, options.checksum)
        else {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        };
        if let Err(error) = buffer.prepare_for_device() {
            return Err(SubmitError::new(buffer, error));
        }
        if let Err(error) = buffer.mark_in_flight() {
            let _ = buffer.rollback_to_cpu();
            return Err(SubmitError::new(buffer, error));
        }
        self.desc.set_cpu(idx, desc);
        release_dma_descriptor();
        self.desc.set_cpu(idx, desc.release_to_hw());
        self.buffers[idx] = Some(buffer);
        self.next_submit = next;
        self.submitted = self.submitted.saturating_add(1);
        if self.notification.descriptor_submitted(options.notify) {
            self.notify_device();
        }
        if let Some(level) = packet_progress_log_level(self.submitted, TX_SUBMIT_LOG_INTERVAL) {
            log::log!(
                level,
                "RTL8125 tx submitted: idx={idx}, len={}, submitted={}, reclaimed={}, status={:?}",
                len,
                self.submitted,
                self.reclaimed,
                read_status(self.regs),
            );
        }
        Ok(())
    }

    fn notify_device(&self) {
        // Coherent DMA removes cache-maintenance requirements, but descriptor
        // ownership still has to reach the device before the MMIO doorbell.
        wmb();
        self.regs.poll_tx();
    }

    fn observe_link_before_tx(&mut self, len: usize) -> bool {
        if self.link_up.load(AtomicOrdering::Acquire) {
            return true;
        }

        let link_up = self.regs.link_up();
        let changed = self.link_up.swap(link_up, AtomicOrdering::AcqRel) != link_up;

        if link_up {
            if changed {
                let status = read_status(self.regs);
                info!("RTL8125 tx link up before submit: len={len}, status={status:?}");
            }
        } else if changed
            || self.link_down_drops == 0
            || self
                .link_down_drops
                .is_multiple_of(LINK_DOWN_DROP_LOG_INTERVAL)
        {
            let status = read_status(self.regs);
            warn!(
                "RTL8125 tx link down before submit: len={len}, dropped_tx={}, status={status:?}",
                self.link_down_drops
            );
        }

        link_up
    }
}

pub(crate) struct Rtl8125RxQueue {
    pub(crate) regs: Regs,
    pub(crate) desc: ManuallyDrop<CoherentArray<RxDesc>>,
    pub(crate) dma: DeviceDma,
    pub(crate) dma_mask: u64,
    pub(crate) start: QueueStart,
    pub(crate) stop: QueueStopState,
    pub(crate) filter: Arc<RxFilter>,
    pub(crate) buffers: [Option<DmaBuffer>; QUEUE_SIZE],
    pub(crate) next_submit: usize,
    pub(crate) next_reclaim: usize,
    pub(crate) idle_polls: u64,
    pub(crate) last_rx_rearm_idle: u64,
    pub(crate) submitted: usize,
    pub(crate) reclaimed: u64,
    pub(crate) rx_errors: u64,
}

impl Drop for Rtl8125RxQueue {
    fn drop(&mut self) {
        drop_ring(
            RingKind::Rx,
            &mut self.desc,
            &mut self.buffers,
            &self.start,
            &self.stop,
        );
    }
}

impl IRxQueue for Rtl8125RxQueue {
    fn id(&self) -> NetQueueId {
        QUEUE_ID0
    }

    fn config(&self) -> QueueConfig {
        QueueConfig {
            dma_mask: self.dma_mask,
            align: DMA_ALIGN,
            buf_size: RX_BUF_SIZE,
            ring_size: RX_QUEUE_CONFIG_SIZE,
        }
    }

    fn submit(&mut self, buffer: DmaBuffer) -> core::result::Result<(), SubmitError> {
        if !self.stop.is_running() {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        if buffer.len() < RX_BUF_SIZE {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        if let Err(error) = buffer.validate_for_device(
            &self.dma,
            RX_BUF_SIZE,
            NonZeroUsize::MIN,
            dma_api::DmaDirection::FromDevice,
        ) {
            return Err(SubmitError::new(buffer, error));
        }

        if self.submitted >= RX_START_THRESHOLD {
            return self.submit_buffer(buffer);
        }

        let idx = self.next_submit;
        let next = (idx + 1) % QUEUE_SIZE;
        if self.buffers[idx].is_some() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        if let Err(error) = buffer.prepare_for_device() {
            return Err(SubmitError::new(buffer, error));
        }
        if let Err(error) = buffer.mark_in_flight() {
            let _ = buffer.rollback_to_cpu();
            return Err(SubmitError::new(buffer, error));
        }

        let ring_end = idx == QUEUE_SIZE - 1;
        let desc = RxDesc::new_cpu_owned(buffer.bus_addr(), RX_BUF_SIZE, ring_end);
        self.desc.set_cpu(idx, desc);
        release_dma_descriptor();
        self.desc.set_cpu(idx, desc.release_to_hw());
        self.buffers[idx] = Some(buffer);
        self.next_submit = next;
        self.submitted = self.submitted.saturating_add(1);
        if self.submitted >= RX_START_THRESHOLD {
            let was_ready = {
                // SAFETY: queue completion runs with local re-entry excluded;
                // the raw lock serializes concurrent queue state.
                let mut start = unsafe { self.start.lock_raw() };
                let was_ready = start.rx_ready;
                start.rx_ready = true;
                was_ready
            };
            if !was_ready {
                let last_opts1 = self
                    .desc
                    .read_cpu(QUEUE_SIZE - 1)
                    .map_or(0, |desc| desc.opts1);
                info!(
                    "RTL8125 rx ring ready: submitted={}, last_desc_opts1={:#x}",
                    self.submitted, last_opts1
                );
            }
            try_start_queues(self.regs, self.dma_mask, &self.start, &self.filter);
        }
        Ok(())
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        let idx = self.next_reclaim;
        self.buffers[idx].as_ref()?;
        let desc = self.desc.read_cpu(idx)?;
        if desc.is_owned_by_hw() {
            self.idle_polls = self.idle_polls.saturating_add(1);
            if self.stop.is_running()
                && self.idle_polls.saturating_sub(self.last_rx_rearm_idle)
                    >= RX_OVERFLOW_REARM_IDLE_POLLS
                && irq_has_rx_overflow(self.regs.read_interrupt_status())
            {
                self.last_rx_rearm_idle = self.idle_polls;
                let status = read_status(self.regs);
                warn!(
                    "RTL8125 rx overflow rearm: idx={idx}, opts1={:#x}, submitted={}, \
                     reclaimed={}, status={status:?}",
                    desc.opts1, self.submitted, self.reclaimed
                );
                self.regs.write_interrupt_status(status.intr_status);
                // Reapply the per-instance address policy under the shared
                // RX_CONFIG guard so the decision survives the rearm.
                self.filter.reprogram();
                self.regs.enable_tx_rx();
                self.regs.commit();
            }
            if self.idle_polls.is_multiple_of(RX_IDLE_LOG_INTERVAL)
                && log::log_enabled!(Level::Debug)
            {
                let status = read_status(self.regs);
                debug!(
                    "RTL8125 rx idle: idx={idx}, opts1={:#x}, submitted={}, reclaimed={}, \
                     status={:?}",
                    desc.opts1, self.submitted, self.reclaimed, status,
                );
            }
            return None;
        }
        acquire_dma_descriptor();
        let desc = self.desc.read_cpu(idx)?;
        self.idle_polls = 0;
        self.last_rx_rearm_idle = 0;

        self.next_reclaim = (idx + 1) % QUEUE_SIZE;
        let buffer = self.buffers[idx].take()?;

        if desc.has_error() || !desc.is_whole_packet() {
            self.rx_errors = self.rx_errors.saturating_add(1);
            warn!(
                "RTL8125 rx error: idx={idx}, opts1={:#x}, submitted={}, reclaimed={}, errors={}, \
                 status={:?}",
                desc.opts1,
                self.submitted,
                self.reclaimed,
                self.rx_errors,
                read_status(self.regs),
            );
            // SAFETY: descriptor OWN bit was observed cleared and ordered by `acquire_dma_descriptor()`;
            // invalidate the full posted RX buffer range because an error frame has no trusted length.
            unsafe { buffer.complete_for_cpu(RX_BUF_SIZE.min(buffer.len())) };
            return Some(RxCompletion::from_cpu(buffer, 0));
        }
        let dma_len = desc.dma_written_len().min(buffer.len());
        let len = desc.packet_len();
        self.reclaimed = self.reclaimed.saturating_add(1);
        if let Some(level) = packet_progress_log_level(self.reclaimed, RX_RECLAIM_LOG_INTERVAL) {
            log::log!(
                level,
                "RTL8125 rx packet: idx={idx}, len={len}, submitted={}, reclaimed={}, status={:?}",
                self.submitted,
                self.reclaimed,
                read_status(self.regs),
            );
        }
        // SAFETY: descriptor OWN bit was observed cleared and ordered by `acquire_dma_descriptor()`;
        // `dma_len` covers the raw DMA-written bytes including FCS before delivering `len`.
        unsafe { buffer.complete_for_cpu(dma_len) };
        Some(RxCompletion::from_cpu(buffer, len))
    }
}

fn packet_progress_log_level(sequence: u64, debug_interval: u64) -> Option<Level> {
    if sequence.is_multiple_of(debug_interval) {
        Some(Level::Debug)
    } else {
        None
    }
}

impl Rtl8125RxQueue {
    fn submit_buffer(&mut self, buffer: DmaBuffer) -> core::result::Result<(), SubmitError> {
        let idx = self.next_submit;
        let next = (idx + 1) % QUEUE_SIZE;
        if self.buffers[idx].is_some() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }

        if let Err(error) = buffer.prepare_for_device() {
            return Err(SubmitError::new(buffer, error));
        }
        if let Err(error) = buffer.mark_in_flight() {
            let _ = buffer.rollback_to_cpu();
            return Err(SubmitError::new(buffer, error));
        }
        let ring_end = idx == QUEUE_SIZE - 1;
        let desc = RxDesc::new_cpu_owned(buffer.bus_addr(), RX_BUF_SIZE, ring_end);
        self.desc.set_cpu(idx, desc);
        release_dma_descriptor();
        self.desc.set_cpu(idx, desc.release_to_hw());
        self.buffers[idx] = Some(buffer);
        self.next_submit = next;
        self.submitted = self.submitted.saturating_add(1);
        Ok(())
    }
}

pub(crate) fn release_dma_descriptor() {
    fence(AtomicOrdering::Release);
}

fn acquire_dma_descriptor() {
    fence(AtomicOrdering::Acquire);
}

pub(crate) fn try_start_queues(regs: Regs, dma_mask: u64, start: &QueueStart, filter: &RxFilter) {
    let (tx_base, rx_base) = {
        // SAFETY: queue initialization is serialized before publication.
        let mut start = unsafe { start.lock_raw() };
        if start.started || start.stopped || !start.rx_ready {
            return;
        }
        let (Some(tx_base), Some(rx_base)) = (start.tx_base, start.rx_base) else {
            return;
        };
        start.started = true;
        (tx_base, rx_base)
    };

    regs.unlock_config();
    regs.write_tx_desc_base(tx_base);
    regs.write_rx_desc_base(rx_base);
    regs.lock_config();

    info!("RTL8125 queue DMA bases: tx={tx_base:#x}, rx={rx_base:#x}, mask={dma_mask:#x}");
    regs.write_rx_max_size(RX_BUF_SIZE as u16 + 1);
    regs.enable_tx_rx();
    regs.write_default_tx_config();
    regs.write_interrupt_status(u32::MAX);
    filter.program_start();
    regs.write_interrupt_mask(0);
    regs.commit();
    info!("RTL8125 queues started: status={:?}", read_status(regs));
}

pub(crate) fn boxed_tx(queue: Rtl8125TxQueue) -> Box<dyn ITxQueue> {
    Box::new(queue)
}

pub(crate) fn boxed_rx(queue: Rtl8125RxQueue) -> Box<dyn IRxQueue> {
    Box::new(queue)
}

enum RingKind {
    Tx,
    Rx,
}

fn drop_ring<D: dma_api::DmaPod>(
    kind: RingKind,
    desc: &mut ManuallyDrop<CoherentArray<D>>,
    buffers: &mut [Option<DmaBuffer>; QUEUE_SIZE],
    start: &QueueStart,
    stop: &QueueStopState,
) {
    let reachable = if stop.is_stopped() {
        false
    } else {
        // SAFETY: queue teardown excludes local re-entry; the raw lock
        // serializes start-state transitions with `try_start_queues` and `shutdown`.
        let mut state = unsafe { start.lock_raw() };
        if state.started {
            true
        } else {
            match kind {
                RingKind::Tx => state.tx_base = None,
                RingKind::Rx => {
                    state.rx_base = None;
                    state.rx_ready = false;
                }
            }
            false
        }
    };

    if reachable {
        for buffer in buffers.iter().flatten() {
            buffer.quarantine();
        }
        return;
    }

    for buffer in buffers.iter_mut().filter_map(Option::take) {
        // SAFETY: either the ring was never programmed into hardware (and its
        // staged base was cleared under `start`), or `shutdown()` confirmed
        // the controller reset completed.
        unsafe { buffer.complete_from_cpu_after_stop() };
    }
    // SAFETY: see the retirement safety invariant above.
    unsafe { ManuallyDrop::drop(desc) };
}

#[cfg(test)]
mod tests {
    use alloc::{
        alloc::{alloc_zeroed, dealloc},
        sync::Arc,
    };
    use core::{
        alloc::Layout,
        mem::ManuallyDrop,
        num::NonZeroUsize,
        ptr::NonNull,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use ax_sync::RawSpinLock;
    use dma_api::{
        DeviceDma, DmaAllocHandle, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection,
        DmaDomainId, DmaError, DmaMapHandle, DmaOp,
    };
    use rdif_eth::{QueueStopState, TxNotify};

    use super::{
        QUEUE_SIZE, QueueStart, QueueStartState, RingKind, TxNotificationState, drop_ring,
    };
    use crate::descriptor::RxDesc;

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

    fn new_queue_start() -> QueueStart {
        Arc::new(RawSpinLock::new(QueueStartState::default()))
    }

    #[test]
    fn deferred_descriptors_share_one_device_notification() {
        let mut notification = TxNotificationState::default();

        assert!(!notification.descriptor_submitted(TxNotify::Deferred));
        assert!(!notification.descriptor_submitted(TxNotify::Deferred));
        assert!(notification.take_pending());
        assert!(!notification.take_pending());
        assert!(notification.descriptor_submitted(TxNotify::Immediate));
        assert!(!notification.take_pending());
    }

    #[test]
    fn drop_ring_frees_prestart_ring_and_clears_staged_base() {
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
        let start = new_queue_start();
        let stop = QueueStopState::new();
        let mut desc = ManuallyDrop::new(
            dma.coherent_array_zero_with_align::<RxDesc>(QUEUE_SIZE, 256)
                .unwrap(),
        );
        {
            // SAFETY: single-threaded unit test owns `start`.
            let mut state = unsafe { start.lock_raw() };
            state.rx_base = Some(desc.dma_addr().as_u64());
            state.rx_ready = true;
        }
        let mut buffers = core::array::from_fn(|_| None);
        drop_ring(RingKind::Rx, &mut desc, &mut buffers, &start, &stop);
        assert_eq!(DMA.live(), before);
        // SAFETY: single-threaded unit test owns `start`.
        let state = unsafe { start.lock_raw() };
        assert_eq!(state.rx_base, None);
        assert!(!state.rx_ready);
    }

    #[test]
    fn drop_ring_retains_started_ring_until_stop_is_confirmed() {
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

        // Started ring without stop proof must remain allocated.
        let start_unconfirmed = new_queue_start();
        {
            // SAFETY: single-threaded unit test owns `start_unconfirmed`.
            unsafe { start_unconfirmed.lock_raw() }.started = true;
        }
        let stop_failed = QueueStopState::new();
        stop_failed.begin_shutdown();
        let mut desc_unconfirmed = ManuallyDrop::new(
            dma.coherent_array_zero_with_align::<RxDesc>(QUEUE_SIZE, 256)
                .unwrap(),
        );
        let mut buffers = core::array::from_fn(|_| None);
        drop_ring(
            RingKind::Rx,
            &mut desc_unconfirmed,
            &mut buffers,
            &start_unconfirmed,
            &stop_failed,
        );
        assert_eq!(DMA.live(), before + 1);

        // Started ring with confirmed stop proof must be released.
        let start_confirmed = new_queue_start();
        {
            // SAFETY: single-threaded unit test owns `start_confirmed`.
            unsafe { start_confirmed.lock_raw() }.started = true;
        }
        let stop_ok = QueueStopState::new();
        stop_ok.begin_shutdown();
        stop_ok.confirm_stopped();
        let mut desc_confirmed = ManuallyDrop::new(
            dma.coherent_array_zero_with_align::<RxDesc>(QUEUE_SIZE, 256)
                .unwrap(),
        );
        drop_ring(
            RingKind::Rx,
            &mut desc_confirmed,
            &mut buffers,
            &start_confirmed,
            &stop_ok,
        );
        assert_eq!(DMA.live(), before + 1);
    }
}
