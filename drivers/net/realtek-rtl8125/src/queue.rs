use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering as AtomicOrdering, fence};

use ax_sync::RawSpinLock;
use dma_api::CoherentArray;
use log::{Level, info, warn};
use mbarrier::wmb;
use rdif_eth::{
    DmaBuffer, IRxQueue, ITxQueue, NetError, NetQueueId, QueueConfig, RxCompletion, SubmitError,
    TxChecksumCapabilities, TxNetworkProtocol, TxNotify, TxSubmitOptions,
};

use crate::{
    DMA_ALIGN, LINK_DOWN_DROP_LOG_INTERVAL, MAX_PACKET, QUEUE_SIZE, RX_BUF_SIZE,
    RX_QUEUE_CONFIG_SIZE, RX_RECLAIM_LOG_INTERVAL, RX_START_THRESHOLD, RxFilter,
    TX_RECLAIM_LOG_INTERVAL, TX_SUBMIT_LOG_INTERVAL,
    descriptor::{RxDesc, TxDesc},
    read_status,
    registers::Regs,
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
    pub(crate) bases: [(Option<u64>, u64); 2],
    pub(crate) rss: bool,
    pub(crate) rx_ready: u8,
    pub(crate) shutdown: Option<crate::Shutdown>,
    pub(crate) started: bool,
}

pub(crate) struct Rtl8125TxQueue {
    pub(crate) tso: bool,
    pub(crate) _mmio: Arc<mmio_api::Mmio>,
    pub(crate) dma: dma_api::DeviceDma,
    pub(crate) index: usize,
    pub(crate) regs: Regs,
    pub(crate) desc: CoherentArray<TxDesc>,
    pub(crate) dma_mask: u64,
    pub(crate) buffers: Box<[Option<DmaBuffer>]>,
    pub(crate) next_submit: usize,
    pub(crate) next_reclaim: usize,
    pub(crate) link_up: Arc<AtomicBool>,
    pub(crate) link_down_drops: u64,
    pub(crate) submitted: u64,
    pub(crate) reclaimed: u64,
    pub(crate) notification: TxNotificationState,
}

impl ITxQueue for Rtl8125TxQueue {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(self.index as u16)
    }

    fn config(&self) -> QueueConfig {
        QueueConfig {
            dma_mask: self.dma_mask,
            align: DMA_ALIGN,
            buf_size: if self.tso { 8192 } else { MAX_PACKET },
            ring_size: QUEUE_SIZE,
        }
    }

    fn checksum_capabilities(&self) -> TxChecksumCapabilities {
        if self.tso {
            TxChecksumCapabilities::TCP_UDP
                .union(TxChecksumCapabilities::TSO_IPV4)
                .union(TxChecksumCapabilities::TSO_IPV6)
        } else {
            TxChecksumCapabilities::TCP_UDP
        }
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
        if self.notification.take_pending() {
            self.notify_device();
        }
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        let idx = self.next_reclaim;
        self.buffers[idx].as_ref()?;
        // SAFETY: idx is a live slot, and its aligned status word is the
        // only device-updated field read until the ownership bit clears.
        let opts1 = unsafe {
            core::ptr::addr_of!((*self.desc.as_ptr().as_ptr().add(idx)).opts1).read_volatile()
        };
        if opts1 & crate::descriptor::DESC_OWN != 0 {
            return None;
        }
        acquire_dma_descriptor();
        let desc = self.desc.read_cpu(idx)?;

        self.next_reclaim = (idx + 1) % QUEUE_SIZE;
        let buffer = self.buffers[idx].take()?;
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
        mut buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> core::result::Result<(), SubmitError> {
        if !buffer.belongs_to(&self.dma) || buffer.is_empty() {
            return Err(SubmitError::new(buffer, NetError::InvalidParts));
        }
        if options.tso_mss.is_none() && buffer.len() > MAX_PACKET {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }

        if !self.observe_link_before_tx(buffer.len()) {
            self.link_down_drops = self.link_down_drops.saturating_add(1);
            // Only the first group receives the link-change vector. A
            // second group cannot retain a retry waiting for that IRQ.
            let reason = if self.index == 0 {
                NetError::LinkDown
            } else {
                NetError::IrqUnavailable
            };
            return Err(SubmitError::new(buffer, reason));
        }

        let idx = self.next_submit;
        let next = (idx + 1) % QUEUE_SIZE;
        if self.buffers[idx].is_some() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }

        let ring_end = idx == QUEUE_SIZE - 1;
        let len = buffer.len();
        let descriptor = match (options.tso_mss, options.checksum) {
            (Some(mss), Some(checksum)) if self.tso => {
                TxDesc::giant_send(buffer.bus_addr(), len, ring_end, checksum, mss)
            }
            (Some(_), _) => None,
            (None, checksum) => TxDesc::new_cpu_owned(buffer.bus_addr(), len, ring_end, checksum),
        };
        let Some(desc) = descriptor else {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        };
        if let Some(checksum) = options.checksum
            && checksum.network == TxNetworkProtocol::Ipv6
        {
            buffer.complete_for_cpu(len);
            let ready = buffer.write_with_cpu(|frame| {
                TxDesc::prepare_ipv6(frame, checksum, options.tso_mss.is_some())
            });
            if ready.is_none() {
                return Err(SubmitError::new(buffer, NetError::NotSupported));
            }
            buffer.prepare_for_device();
        }
        self.desc.set_cpu(idx, desc);
        release_dma_descriptor();
        // SAFETY: this CPU still owns the slot. Publish only its aligned
        // first word after the address and offload fields have reached DMA.
        unsafe {
            core::ptr::addr_of_mut!((*self.desc.as_ptr().as_ptr().add(idx)).opts1)
                .write_volatile(desc.release_to_hw().opts1);
        }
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
        self.regs.poll_tx(self.index);
    }

    fn observe_link_before_tx(&self, len: usize) -> bool {
        if self.link_up.load(AtomicOrdering::Acquire) {
            return true;
        }

        if self.link_down_drops == 0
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

        false
    }
}

pub(crate) struct Rtl8125RxQueue {
    pub(crate) dma: dma_api::DeviceDma,
    pub(crate) index: usize,
    pub(crate) regs: Regs,
    pub(crate) desc: crate::descriptor::RxRing,
    pub(crate) dma_mask: u64,
    pub(crate) start: QueueStart,
    pub(crate) filter: Arc<RxFilter>,
    pub(crate) buffers: Box<[Option<DmaBuffer>]>,
    pub(crate) next_submit: usize,
    pub(crate) next_reclaim: usize,
    pub(crate) submitted: usize,
    pub(crate) reclaimed: u64,
    pub(crate) rx_errors: u64,
}

impl IRxQueue for Rtl8125RxQueue {
    fn checksum_enabled(&self) -> bool {
        true
    }

    fn id(&self) -> NetQueueId {
        NetQueueId::new(self.index as u16)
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
        if !buffer.belongs_to(&self.dma) || buffer.len() < RX_BUF_SIZE {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }

        if self.submitted >= RX_START_THRESHOLD {
            return self.submit_buffer(buffer);
        }

        let idx = self.next_submit;
        let next = (idx + 1) % QUEUE_SIZE;
        if self.buffers[idx].is_some() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }

        let ring_end = idx == QUEUE_SIZE - 1;
        let desc = RxDesc::new_cpu_owned(buffer.bus_addr(), RX_BUF_SIZE, ring_end);
        self.desc.set_cpu(idx, desc);
        release_dma_descriptor();
        self.desc.publish(idx, desc.release_to_hw().opts1);
        self.buffers[idx] = Some(buffer);
        self.next_submit = next;
        self.submitted = self.submitted.saturating_add(1);
        if self.submitted >= RX_START_THRESHOLD {
            let was_ready = {
                // SAFETY: queue completion runs with local re-entry excluded;
                // the raw lock serializes concurrent queue state.
                let mut start = unsafe { self.start.lock_raw() };
                let was_ready = start.rx_ready & (1 << self.index) != 0;
                start.rx_ready |= 1 << self.index;
                was_ready
            };
            if !was_ready {
                let last_opts1 = self.desc.status(QUEUE_SIZE - 1).unwrap_or(0);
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
        let opts1 = self.desc.status(idx)?;
        if opts1 & crate::descriptor::DESC_OWN != 0 {
            return None;
        }
        acquire_dma_descriptor();
        let (desc, metadata) = self.desc.read_completion(idx)?;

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
            return Some(RxCompletion::from_dma(buffer, 0));
        }
        let len = desc.packet_len();
        self.reclaimed = self.reclaimed.saturating_add(1);
        if let Some(level) = packet_progress_log_level(self.reclaimed, RX_RECLAIM_LOG_INTERVAL) {
            log::log!(
                level,
                "RTL8125 rx packet: idx={idx}, len={len}, metadata={metadata:?}, submitted={}, \
                 reclaimed={}, status={:?}",
                self.submitted,
                self.reclaimed,
                read_status(self.regs),
            );
        }
        let mut completion = RxCompletion::from_dma(buffer, len);
        completion.metadata = metadata;
        Some(completion)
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

        let ring_end = idx == QUEUE_SIZE - 1;
        let desc = RxDesc::new_cpu_owned(buffer.bus_addr(), RX_BUF_SIZE, ring_end);
        self.desc.set_cpu(idx, desc);
        release_dma_descriptor();
        self.desc.publish(idx, desc.release_to_hw().opts1);
        self.buffers[idx] = Some(buffer);
        self.next_submit = next;
        self.submitted = self.submitted.saturating_add(1);
        Ok(())
    }
}

pub(crate) fn release_dma_descriptor() {
    fence(AtomicOrdering::Release);
    wmb();
}

fn acquire_dma_descriptor() {
    mbarrier::rmb();
    fence(AtomicOrdering::Acquire);
}

pub(crate) fn try_start_queues(regs: Regs, dma_mask: u64, start: &QueueStart, filter: &RxFilter) {
    // SAFETY: serialize the final ring owner with shutdown and rearm.
    let mut start = unsafe { start.lock_raw() };
    let required = if start.rss { 3 } else { 1 };
    if start.started || start.shutdown.is_some() || start.rx_ready != required {
        return;
    }
    let (Some(tx_base), rx_base) = start.bases[0] else {
        return;
    };
    wmb();
    regs.unlock_config();
    regs.write_tx_desc_base(tx_base);
    regs.write_rx_desc_base(rx_base);
    filter.program_start();
    if start.rss {
        let (tx, rx) = start.bases[1];
        regs.configure_rss_pair(tx, rx);
    }
    regs.lock_config();

    info!("RTL8125 queue DMA bases: tx={tx_base:#x}, rx={rx_base:#x}, mask={dma_mask:#x}");
    regs.write_rx_max_size(RX_BUF_SIZE as u16 + 1);
    regs.enable_tx_rx();
    regs.write_default_tx_config();
    if !start.rss {
        regs.write_interrupt_status(u32::MAX);
        regs.write_interrupt_mask(0);
    }
    regs.commit();
    start.started = true;
    info!("RTL8125 queues started: status={:?}", read_status(regs));
}

#[cfg(test)]
mod tests {
    use rdif_eth::TxNotify;

    use super::TxNotificationState;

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
}
