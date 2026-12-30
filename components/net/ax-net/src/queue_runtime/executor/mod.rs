use alloc::{collections::VecDeque, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU8, Ordering};

use ax_sync::RawSpinLock;
use rd_net::{
    DmaBuffer, NetError, NetOwnerStartupProgress, NetRearmResult, PreparedNetPollGroup,
    RxCompletion, TxChecksumCapabilities, TxSubmitOptions,
};

use super::{
    COMMAND_PRUNE, COMMAND_QUARANTINE, COMMAND_RUN, COMMAND_STOP, COMMAND_WAIT, CPU_ROUND_BUDGET,
    PollGroupState, QUEUE_BUDGET, QueueNotification, STATE_MASK, STATE_MISSED, STATE_POLLING,
    STATE_SCHEDULED, STATUS_EMPTY, STATUS_FAILED, STATUS_PENDING, STATUS_READY, SpscConsumer,
    SpscProducer, TxQueueDiscipline,
};
use crate::{
    device::{
        ETH_ZLEN, EthernetFramePort, NetDeviceError, NetDeviceResult, ProtocolEthernetFrame,
        ProtocolRxFrame, RxBufferRecycler,
    },
    observe::{
        QueueBackpressureReason, QueueBackpressureReport, QueueBackpressureStage, QueuePollOutcome,
        QueuePollReport, QueueRearmOutcome, QueueRearmReport, RxPublishReport, TxSubmitReport,
        report_queue_backpressure, report_queue_poll, report_queue_rearm, report_rx_publish,
        report_tx_submit,
    },
};

mod wifi;

#[cfg(test)]
mod queue_tests;

pub(super) use wifi::WifiExecutorSlot;
use wifi::process_wifi_requests;

pub(super) struct TxRequest {
    pub(super) generation: u64,
    pub(super) buffer: DmaBuffer,
    pub(super) options: TxSubmitOptions,
}

struct RxRecycleState {
    producer: SpscProducer<DmaBuffer>,
    overflow: Vec<DmaBuffer>,
}

pub(super) struct RxRecycler {
    state: RawSpinLock<RxRecycleState>,
    shared: Arc<PollGroupState>,
}

impl RxRecycler {
    pub(super) fn new(
        producer: SpscProducer<DmaBuffer>,
        shared: Arc<PollGroupState>,
        capacity: usize,
    ) -> Self {
        Self {
            state: RawSpinLock::new_initialized(RxRecycleState {
                producer,
                overflow: Vec::with_capacity(capacity.max(QUEUE_BUDGET)),
            }),
            shared,
        }
    }

    #[cfg(test)]
    pub(super) fn flush_overflow(&self) {
        let mut state = self.state.lock_irqsave();
        while let Some(buffer) = state.overflow.pop() {
            if let Err(buffer) = state.producer.push(buffer) {
                state.overflow.push(buffer);
                break;
            }
        }
    }

    fn drain_into(
        &self,
        consumer: &mut SpscConsumer<DmaBuffer>,
        spares: &mut Vec<DmaBuffer>,
        budget: usize,
    ) -> usize {
        let mut state = self.state.lock_irqsave();
        let start = spares.len();
        while spares.len() - start < budget {
            if let Some(buffer) = consumer.pop() {
                spares.push(buffer);
            } else if let Some(buffer) = state.overflow.pop() {
                spares.push(buffer);
            } else {
                break;
            }
        }
        spares.len() - start
    }

    #[cfg(test)]
    pub(super) fn overflow_len(&self) -> usize {
        self.state.lock_irqsave().overflow.len()
    }
}

impl RxBufferRecycler for RxRecycler {
    fn recycle(&self, buffer: DmaBuffer) {
        let mut state = self.state.lock_irqsave();
        if let Err(buffer) = state.producer.push(buffer) {
            state.overflow.push(buffer);
        }
        drop(state);
        self.shared.schedule_task();
    }
}

#[derive(Debug)]
pub(super) struct RxDelivery {
    pub(super) generation: u64,
    pub(super) completion: RxCompletion,
}

pub(super) struct ProtocolGroupPort {
    pub(super) wifi_startup_group: Option<Arc<PollGroupState>>,
    pub(super) rx_ready: SpscConsumer<RxDelivery>,
    pub(super) rx_recycler: Arc<RxRecycler>,
    pub(super) tx_ready: SpscProducer<TxRequest>,
    pub(super) tx_free: SpscConsumer<DmaBuffer>,
    pub(super) tx_spares: Vec<DmaBuffer>,
    pub(super) shared: Arc<PollGroupState>,
}

impl ProtocolGroupPort {
    pub(super) fn receive_owned(&mut self) -> NetDeviceResult<ProtocolRxFrame> {
        // Bound stale work even if a producer keeps refilling the ring.
        for _ in 0..QUEUE_BUDGET {
            let RxDelivery {
                generation,
                completion,
            } = self.rx_ready.pop().ok_or(NetDeviceError::Again)?;
            if let Some(control) = &self.wifi_startup_group
                && (generation != control.link_generation.load(Ordering::Acquire)
                    || generation != control.protocol_generation.load(Ordering::Acquire))
            {
                self.shared.record_rx_drop();
                self.rx_recycler.recycle(completion.buffer);
                continue;
            }
            if completion.packet_len > completion.buffer.capacity() {
                self.rx_recycler.recycle(completion.buffer);
                return Err(NetDeviceError::Io);
            }
            // Freeing an RX-ready slot can unblock the queue owner independently
            // of recycling this DMA token. The protocol may retain the frame while
            // waiting for TX space, which itself requires that owner to run.
            self.shared.schedule_task();
            return Ok(ProtocolRxFrame::new(
                completion,
                Arc::clone(&self.rx_recycler) as Arc<dyn RxBufferRecycler>,
            ));
        }
        crate::request_poll();
        Err(NetDeviceError::Again)
    }

    pub(super) fn receive(&mut self) -> NetDeviceResult<ProtocolEthernetFrame> {
        let frame = self.receive_owned()?;
        frame.read_with(ProtocolEthernetFrame::copy_from_slice)
    }

    pub(super) fn receive_with(
        &mut self,
        consume: &mut dyn FnMut(&[u8]) -> usize,
    ) -> NetDeviceResult<usize> {
        let frame = self.receive_owned()?;
        Ok(frame.read_with(consume))
    }

    pub(super) fn transmit_frame_with_options(
        &mut self,
        generation: u64,
        frame_len: usize,
        options: TxSubmitOptions,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> NetDeviceResult {
        let Some(mut buffer) = self.tx_spares.pop().or_else(|| self.tx_free.pop()) else {
            return Err(NetDeviceError::Again);
        };
        let tx_len = frame_len.max(ETH_ZLEN);
        if buffer.set_len(tx_len).is_err() {
            self.tx_spares.push(buffer);
            return Err(NetDeviceError::InvalidParam);
        }
        buffer.write_with_cpu(|target| {
            fill(&mut target[..frame_len]);
            target[frame_len..].fill(0);
        });
        if let Err(request) = self.tx_ready.push(TxRequest {
            generation,
            buffer,
            options,
        }) {
            self.tx_spares.push(request.buffer);
            return Err(NetDeviceError::Again);
        }
        self.shared.schedule_task();
        Ok(())
    }
}

pub(super) struct PendingProtocolTx {
    generation: u64,
    frame: ProtocolEthernetFrame,
    options: TxSubmitOptions,
}

pub(super) struct QueueFramePort {
    pub(super) name: String,
    pub(super) mac: Arc<RawSpinLock<[u8; 6]>>,
    pub(super) groups: Vec<ProtocolGroupPort>,
    /// Device-level policy for handling a busy transmit queue.
    pub(super) tx_queue_discipline: TxQueueDiscipline,
    /// Lazily allocated FIFO storage used only by `TxQueueDiscipline::Fifo`.
    pub(super) pending_tx: VecDeque<PendingProtocolTx>,
    pub(super) next_rx: usize,
    pub(super) next_tx: usize,
    pub(super) checksum_capabilities: TxChecksumCapabilities,
}

impl EthernetFramePort for QueueFramePort {
    fn drain_rx_drops(&mut self) -> u64 {
        self.groups
            .iter()
            .map(|group| group.shared.take_pending_rx_drops())
            .sum()
    }

    fn device_name(&self) -> &str {
        &self.name
    }

    fn mac_address(&self) -> [u8; 6] {
        *self.mac.lock_irqsave()
    }

    fn checksum_capabilities(&self) -> TxChecksumCapabilities {
        self.checksum_capabilities
    }

    fn transmit(&mut self, frame: &ProtocolEthernetFrame) -> NetDeviceResult {
        self.transmit_frame_with_options(
            frame.packet_len(),
            TxSubmitOptions::default(),
            &mut |target| target.copy_from_slice(frame.packet()),
        )
    }

    fn transmit_frame_with_options(
        &mut self,
        frame_len: usize,
        options: TxSubmitOptions,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> NetDeviceResult {
        if self.groups.is_empty() {
            return Err(NetDeviceError::Stopped);
        }
        let generation = self.groups[0]
            .shared
            .protocol_generation
            .load(Ordering::Acquire);
        let TxQueueDiscipline::Fifo { max_frames } = self.tx_queue_discipline else {
            debug_assert!(self.pending_tx.is_empty());
            return self.try_transmit_with_options(generation, frame_len, options, fill);
        };

        self.flush_pending_tx()?;
        if self.pending_tx.len() >= max_frames.get() {
            return Err(NetDeviceError::Again);
        }
        if self.pending_tx.is_empty() {
            let mut filled = false;
            match self.try_transmit_with_options(generation, frame_len, options, &mut |target| {
                filled = true;
                fill(target);
            }) {
                Ok(()) => return Ok(()),
                Err(NetDeviceError::Again) if !filled => {}
                // A callback may own a one-shot packet builder. If publication
                // failed after filling, leave retry ownership with the caller.
                Err(error) => return Err(error),
            }
        }
        // Only a busy FIFO needs an inline frame. Available DMA tokens use
        // the same direct-fill path as NoQueue devices above.
        let mut frame = ProtocolEthernetFrame::new(frame_len)?;
        fill(frame.packet_mut());
        self.pending_tx.push_back(PendingProtocolTx {
            generation,
            frame,
            options,
        });
        Ok(())
    }

    fn receive(&mut self) -> NetDeviceResult<ProtocolEthernetFrame> {
        if self.groups.is_empty() {
            return Err(NetDeviceError::Stopped);
        }
        // Completion of a DMA TX token requests another protocol poll. Flush
        // the retained qdisc-like backlog before consuming RX work so a busy
        // TX queue cannot remain stranded while the link is otherwise live.
        self.flush_pending_tx()?;
        for offset in 0..self.groups.len() {
            let index = (self.next_rx + offset) % self.groups.len();
            match self.groups[index].receive() {
                Ok(frame) => {
                    self.next_rx = (index + 1) % self.groups.len();
                    return Ok(frame);
                }
                Err(NetDeviceError::Again) => {}
                Err(error) => return Err(error),
            }
        }
        Err(NetDeviceError::Again)
    }
    fn receive_owned(&mut self) -> NetDeviceResult<Option<ProtocolRxFrame>> {
        if self.groups.is_empty() {
            return Err(NetDeviceError::Stopped);
        }
        self.flush_pending_tx()?;
        for offset in 0..self.groups.len() {
            let index = (self.next_rx + offset) % self.groups.len();
            match self.groups[index].receive_owned() {
                Ok(frame) => {
                    self.next_rx = (index + 1) % self.groups.len();
                    return Ok(Some(frame));
                }
                Err(NetDeviceError::Again) => {}
                Err(error) => return Err(error),
            }
        }
        Err(NetDeviceError::Again)
    }

    fn receive_with(&mut self, consume: &mut dyn FnMut(&[u8]) -> usize) -> NetDeviceResult<usize> {
        if self.groups.is_empty() {
            return Err(NetDeviceError::Stopped);
        }
        self.flush_pending_tx()?;
        for offset in 0..self.groups.len() {
            let index = (self.next_rx + offset) % self.groups.len();
            match self.groups[index].receive_with(consume) {
                Ok(consumed) => {
                    self.next_rx = (index + 1) % self.groups.len();
                    return Ok(consumed);
                }
                Err(NetDeviceError::Again) => {}
                Err(error) => return Err(error),
            }
        }
        Err(NetDeviceError::Again)
    }
}

impl QueueFramePort {
    pub(super) fn retain_started_groups(&mut self) -> bool {
        self.groups.retain(|group| !group.shared.startup_absent());
        !self.groups.is_empty()
    }

    fn try_transmit_with_options(
        &mut self,
        generation: u64,
        frame_len: usize,
        options: TxSubmitOptions,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> NetDeviceResult {
        for offset in 0..self.groups.len() {
            let index = (self.next_tx + offset) % self.groups.len();
            let mut filled = false;
            let mut fill_once = |target: &mut [u8]| {
                filled = true;
                fill(target);
            };
            match self.groups[index].transmit_frame_with_options(
                generation,
                frame_len,
                options,
                &mut fill_once,
            ) {
                Ok(()) => {
                    self.next_tx = (index + 1) % self.groups.len();
                    return Ok(());
                }
                Err(NetDeviceError::Again) if !filled => {}
                Err(error) => return Err(error),
            }
        }
        Err(NetDeviceError::Again)
    }

    fn flush_pending_tx(&mut self) -> NetDeviceResult {
        while let Some(request) = self.pending_tx.pop_front() {
            if request.generation
                != self.groups[0]
                    .shared
                    .protocol_generation
                    .load(Ordering::Acquire)
            {
                continue;
            }
            match self.try_transmit_with_options(
                request.generation,
                request.frame.packet_len(),
                request.options,
                &mut |target| target.copy_from_slice(request.frame.packet()),
            ) {
                Ok(()) => {}
                Err(NetDeviceError::Again) => {
                    self.pending_tx.push_front(request);
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GroupPollOutcome {
    Idle(usize),
    More(usize),
    Blocked(usize),
    /// A failed round still carries the work completed before the failure, so
    /// the report never claims that no work happened.
    Failed(usize),
}

impl GroupPollOutcome {
    /// Executor work units completed by the round.
    fn work(&self) -> usize {
        match self {
            Self::Idle(work) | Self::More(work) | Self::Blocked(work) | Self::Failed(work) => *work,
        }
    }

    /// Reported result code for the round.
    fn kind(&self) -> QueuePollOutcome {
        match self {
            Self::Idle(_) => QueuePollOutcome::Idle,
            Self::More(_) => QueuePollOutcome::More,
            Self::Blocked(_) => QueuePollOutcome::Blocked,
            Self::Failed(_) => QueuePollOutcome::Failed,
        }
    }
}

pub(super) struct PendingRxRefill {
    // None means the packet was dropped and its original buffer is reposted.
    completion: Option<RxDelivery>,
    replacement: DmaBuffer,
}

pub(super) const fn hardware_retry_outcome(work: usize) -> GroupPollOutcome {
    // The driver returned the token because only a future device event can
    // make progress.  Rearm the IRQ before sleeping instead of spinning on
    // the same token with the source masked.
    GroupPollOutcome::Idle(work)
}

/// Classifies a device refusal as a backpressure reason, if it is retryable.
///
/// This is the single decision behind both the admission check and the
/// reported reason code: an outcome that is not classified here takes the
/// permanent-failure path and is never reported as backpressure.
pub(super) const fn backpressure_reason(reason: &NetError) -> Option<QueueBackpressureReason> {
    match reason {
        NetError::Retry => Some(QueueBackpressureReason::Retry),
        NetError::LinkDown => Some(QueueBackpressureReason::LinkDown),
        _ => None,
    }
}

pub(super) const fn rx_refill_retry_outcome(work: usize, received: usize) -> GroupPollOutcome {
    if received == 0 {
        hardware_retry_outcome(work)
    } else {
        // Reclaiming an RX descriptor can make the retained refill token
        // immediately submittable, so retry only after observable progress.
        GroupPollOutcome::More(work)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExecutorWait {
    Notification,
    Deadline(core::time::Duration),
    Ready,
}

const fn executor_wait(now_nanos: u64, deadline_nanos: Option<u64>) -> ExecutorWait {
    match deadline_nanos {
        None => ExecutorWait::Notification,
        Some(deadline_nanos) if deadline_nanos <= now_nanos => ExecutorWait::Ready,
        Some(deadline_nanos) => {
            ExecutorWait::Deadline(core::time::Duration::from_nanos(deadline_nanos - now_nanos))
        }
    }
}

pub(super) struct QueueGroupExecutor {
    pub(super) wifi_startup_group: Option<Arc<PollGroupState>>,
    pub(super) group: PreparedNetPollGroup,
    pub(super) rx_ready: SpscProducer<RxDelivery>,
    pub(super) rx_recycle: SpscConsumer<DmaBuffer>,
    pub(super) rx_recycler: Arc<RxRecycler>,
    pub(super) rx_spares: Vec<DmaBuffer>,
    pub(super) rx_extra_buffers: usize,
    pub(super) tx_ready: SpscConsumer<TxRequest>,
    pub(super) tx_free: SpscProducer<DmaBuffer>,
    pub(super) pending_rx: Option<RxDelivery>,
    pub(super) pending_rx_refill: VecDeque<PendingRxRefill>,
    pub(super) pending_tx: Option<TxRequest>,
    pub(super) pending_tx_free: Option<DmaBuffer>,
    pub(super) retry_at: Option<u64>,
    pub(super) shared: Arc<PollGroupState>,
}

impl QueueGroupExecutor {
    fn stop_if_wifi_absent(&mut self) -> Result<(), NetError> {
        if self.shared.startup_absent()
            || !self
                .wifi_startup_group
                .as_ref()
                .is_some_and(|group| group.startup_absent())
        {
            return Ok(());
        }
        self.shared.disable();
        self.group.irq_control.quiesce()?;
        self.group.irq_control.shutdown()?;
        self.shared.mark_startup_absent();
        Ok(())
    }

    fn disable_after_error(&self, operation: &str, error: &NetError) {
        log::error!(
            "network poll group {} on CPU {} disabled during {operation}: {error}",
            self.group.id.get(),
            self.shared.identity.owner_cpu,
        );
        self.shared.disable();
    }

    fn take_rx_replacement(&mut self) -> Option<DmaBuffer> {
        if let Some(buffer) = self.rx_spares.pop() {
            return Some(buffer);
        }
        // In addition to the hardware ring, allow one ring/batch of detached
        // tokens. Protocol consumers cannot cause unbounded DMA allocation by
        // retaining received packets; reaching the limit uses the drop path.
        if self.rx_extra_buffers >= self.group.rx.capacity().max(QUEUE_BUDGET) {
            return None;
        }
        let buffer = self.group.rx.allocate_replacement().ok()?;
        self.rx_extra_buffers += 1;
        Some(buffer)
    }

    fn initialize<'waiter>(
        &mut self,
        waiter: impl Fn() -> &'waiter ax_task::sync::irq::IrqWorkerWaiter,
    ) -> Result<(), NetError> {
        if let Some(mut startup) = self.group.owner_startup.take() {
            let mut progress = startup.start(ax_time::monotonic_time_nanos());
            loop {
                progress = match progress {
                    Ok(NetOwnerStartupProgress::Ready) => break,
                    Ok(NetOwnerStartupProgress::WaitForInterrupt) => {
                        self.shared.wait_startup_irq(waiter());
                        startup.advance(ax_time::monotonic_time_nanos())
                    }
                    Ok(NetOwnerStartupProgress::WaitForInterruptUntil { deadline_nanos }) => {
                        self.shared.wait_startup_deadline(waiter(), deadline_nanos);
                        startup.advance(ax_time::monotonic_time_nanos())
                    }
                    Ok(NetOwnerStartupProgress::RetryAt { deadline_nanos }) => {
                        self.shared.wait_startup_deadline(waiter(), deadline_nanos);
                        startup.advance(ax_time::monotonic_time_nanos())
                    }
                    Err(NetError::DeviceNotPresent) => {
                        startup.cancel()?;
                        self.shared.mark_startup_absent();
                        return Ok(());
                    }
                    Err(error) => {
                        let _ = startup.cancel();
                        return Err(error);
                    }
                };
            }
        }
        let tx_capacity = self.group.tx.capacity();
        for _ in 0..tx_capacity {
            let buffer = self
                .group
                .tx_pool
                .allocate(self.group.tx_pool.buffer_size())?;
            self.tx_free
                .push(buffer)
                .map_err(|_| NetError::InvalidParts)?;
        }
        self.group.rx.initial_refill(self.group.rx.capacity())?;
        let pending = matches!(self.rearm()?, NetRearmResult::WorkPending(_));
        self.shared.activate(pending);
        Ok(())
    }

    // Only the owner sets this timer. A completed rearm supersedes the
    // previous watchdog even if an IRQ drained the queue before expiry.
    fn rearm(&mut self) -> Result<NetRearmResult, NetError> {
        let result = self
            .group
            .irq_control
            .rearm_and_check(ax_time::monotonic_time_nanos());
        self.retry_at = match result {
            Ok(NetRearmResult::RetryAt { deadline_nanos }) => Some(deadline_nanos),
            _ => None,
        };
        result
    }

    /// Runs one poll round and reports it exactly once.
    fn poll(&mut self, cpu_budget: usize) -> GroupPollOutcome {
        let outcome = self.poll_inner(cpu_budget);
        report_queue_poll(QueuePollReport {
            identity: self.shared.identity,
            budget: cpu_budget,
            work_units: outcome.work(),
            outcome: outcome.kind(),
        });
        outcome
    }

    fn publish_rx(&mut self, delivery: RxDelivery) -> Result<(), RxDelivery> {
        let len = delivery.completion.packet_len;
        #[cfg(feature = "irq-test")]
        let matched = self.shared.probe.match_frame(&delivery.completion);
        self.rx_ready.push(delivery)?;
        #[cfg(feature = "irq-test")]
        {
            self.shared.probe.issued();
            if let Some(word) = matched {
                self.shared.probe.published(word);
            }
        }
        report_rx_publish(RxPublishReport {
            identity: self.shared.identity,
            len,
        });
        crate::request_poll();
        Ok(())
    }

    fn poll_inner(&mut self, cpu_budget: usize) -> GroupPollOutcome {
        if self.shared.is_disabled() {
            return GroupPollOutcome::Failed(0);
        }
        if let Err(error) = self.group.irq_control.quiesce() {
            self.disable_after_error("IRQ quiesce", &error);
            return GroupPollOutcome::Failed(0);
        }

        let mut work = 0;
        if let Some(buffer) = self.pending_tx_free.take() {
            if let Err(buffer) = self.tx_free.push(buffer) {
                self.pending_tx_free = Some(buffer);
                return GroupPollOutcome::Blocked(work);
            }
            crate::request_poll();
        }

        let tx_completion_budget = QUEUE_BUDGET.min(cpu_budget.saturating_sub(work));
        let mut tx_completed = 0;
        while tx_completed < tx_completion_budget {
            let Some(buffer) = self.group.tx.reclaim() else {
                break;
            };
            #[cfg(feature = "irq-test")]
            self.shared.probe.retired(1);
            tx_completed += 1;
            work += 1;
            if let Err(buffer) = self.tx_free.push(buffer) {
                self.pending_tx_free = Some(buffer);
                return GroupPollOutcome::Blocked(work);
            }
            crate::request_poll();
        }

        let tx_submit_budget = QUEUE_BUDGET.min(cpu_budget.saturating_sub(work));
        let mut submitted = 0;
        let mut discarded = 0;
        while submitted + discarded < tx_submit_budget {
            let request = match self.pending_tx.take().or_else(|| self.tx_ready.pop()) {
                Some(request) => request,
                None => break,
            };
            if let Some(control) = &self.wifi_startup_group
                && request.generation != control.link_generation.load(Ordering::Acquire)
            {
                discarded += 1;
                work += 1;
                if let Err(buffer) = self.tx_free.push(request.buffer) {
                    self.pending_tx_free = Some(buffer);
                    if submitted > 0 {
                        self.group.tx.flush();
                    }
                    return GroupPollOutcome::Blocked(work);
                }
                crate::request_poll();
                continue;
            }
            // The protocol sets the buffer length to the frame length before
            // queueing the request, so this is what the driver receives.
            let frame_len = request.buffer.len();
            match self
                .group
                .tx
                .submit_with_options(request.buffer, request.options)
            {
                Ok(()) => {
                    #[cfg(feature = "irq-test")]
                    self.shared.probe.issued();
                    submitted += 1;
                    work += 1;
                    report_tx_submit(TxSubmitReport {
                        identity: self.shared.identity,
                        len: frame_len,
                    });
                }
                Err(error) => {
                    let (buffer, reason) = error.into_parts();
                    if let Some(reported) = backpressure_reason(&reason) {
                        report_queue_backpressure(QueueBackpressureReport {
                            identity: self.shared.identity,
                            stage: QueueBackpressureStage::TxSubmit,
                            reason: reported,
                        });
                        self.pending_tx = Some(TxRequest {
                            generation: request.generation,
                            buffer,
                            options: request.options,
                        });
                        // RX completion and refill may release resources
                        // needed by a busy software-backed TX queue. Retain
                        // this request, but service RX before rearming IRQs.
                        break;
                    }
                    // A permanent refusal consumes the request just like a
                    // stale Wi-Fi generation. Charge the budget and publish
                    // the returned buffer before waking the protocol owner.
                    discarded += 1;
                    work += 1;
                    if let Err(buffer) = self.tx_free.push(buffer) {
                        self.pending_tx_free = Some(buffer);
                        if submitted > 0 {
                            self.group.tx.flush();
                        }
                        return GroupPollOutcome::Blocked(work);
                    }
                    crate::request_poll();
                }
            }
        }
        if submitted > 0 {
            self.group.tx.flush();
        }

        if let Some(completion) = self.pending_rx.take()
            && let Err(completion) = self.publish_rx(completion)
        {
            self.pending_rx = Some(completion);
            return GroupPollOutcome::Blocked(work);
        }

        let per_class = QUEUE_BUDGET.min(cpu_budget.saturating_sub(work));
        let recycled =
            self.rx_recycler
                .drain_into(&mut self.rx_recycle, &mut self.rx_spares, per_class);
        #[cfg(feature = "irq-test")]
        self.shared.probe.retired(recycled);
        work += recycled;

        let rx_budget = QUEUE_BUDGET.min(cpu_budget.saturating_sub(work));
        let mut received = 0;
        let mut rx_refill_blocked = false;
        loop {
            while !rx_refill_blocked && work < cpu_budget {
                let Some(pending) = self.pending_rx_refill.pop_front() else {
                    break;
                };
                match self.group.rx.recycle(pending.replacement) {
                    Ok(()) => {
                        work += 1;
                        if let Some(completion) = pending.completion
                            && let Err(completion) = self.publish_rx(completion)
                        {
                            self.pending_rx = Some(completion);
                            return GroupPollOutcome::Blocked(work);
                        }
                    }
                    Err(error) => {
                        let (replacement, reason) = error.into_parts();
                        self.pending_rx_refill.push_front(PendingRxRefill {
                            completion: pending.completion,
                            replacement,
                        });
                        if !matches!(reason, NetError::Retry) {
                            self.disable_after_error("RX refill", &reason);
                            return GroupPollOutcome::Failed(work);
                        }
                        // The device asked to wait; the token stays retained.
                        // Only a retry is retryable here: a link-down during
                        // RX refill fails the round above instead.
                        report_queue_backpressure(QueueBackpressureReport {
                            identity: self.shared.identity,
                            stage: QueueBackpressureStage::RxRefill,
                            reason: QueueBackpressureReason::Retry,
                        });
                        rx_refill_blocked = true;
                    }
                }
            }
            if work >= cpu_budget
                || received >= rx_budget
                || self.pending_rx_refill.len() >= self.group.rx.capacity()
            {
                break;
            }
            // Capture the association before reclaim. Refill and protocol
            // backpressure can delay publication across a Wi-Fi transition.
            let generation = self
                .wifi_startup_group
                .as_ref()
                .map_or(0, |control| control.link_generation.load(Ordering::Acquire));
            let Some(completion) = self.group.rx.reclaim() else {
                break;
            };
            received += 1;
            work += 1;
            let replacement = match self.take_rx_replacement() {
                Some(buffer) => buffer,
                None => {
                    // Memory pressure is recoverable. Drop this packet
                    // and repost its token, retaining ownership across
                    // Retry just like a normal replacement. Completion
                    // progress or the rearmed device IRQ drives retries;
                    // neither RX nor TX waits for an allocator wakeup.
                    self.pending_rx_refill.push_back(PendingRxRefill {
                        completion: None,
                        replacement: completion.buffer,
                    });
                    self.shared.record_rx_drop();
                    crate::request_poll();
                    continue;
                }
            };
            // Retain completion ownership until its replacement is submitted.
            // Reclaim remains allowed while refill is blocked: software-backed
            // queues may need completion-ring space before they accept buffers.
            // The retained queue is bounded by the hardware RX capacity.
            self.pending_rx_refill.push_back(PendingRxRefill {
                completion: Some(RxDelivery {
                    generation,
                    completion,
                }),
                replacement,
            });
        }

        if rx_refill_blocked {
            return rx_refill_retry_outcome(work, received);
        }

        let exhausted = budget_was_exhausted(received, rx_budget)
            || budget_was_exhausted(tx_completed, tx_completion_budget)
            || budget_was_exhausted(submitted + discarded, tx_submit_budget)
            || budget_was_exhausted(recycled, per_class);
        if exhausted || work >= cpu_budget {
            self.shared
                .stats
                .budget_exhaustion
                .fetch_add(1, Ordering::Relaxed);
            GroupPollOutcome::More(work)
        } else {
            GroupPollOutcome::Idle(work)
        }
    }

    fn finish_idle(&mut self) {
        if !self.shared.begin_rearm() {
            // No rearm happens here, so this path reports nothing: the group
            // left polling, or an IRQ arrived during the round and
            // `begin_rearm` already reported the race from the transition
            // itself.
            return;
        }
        match self.rearm() {
            Ok(NetRearmResult::Idle) => {
                #[cfg(feature = "irq-test")]
                if self.shared.state.load(Ordering::Acquire) == super::STATE_IDLE {
                    self.shared.probe.rearmed();
                }
            }
            Ok(NetRearmResult::WorkPending(_)) => {
                self.shared.stats.rearm_race.fetch_add(1, Ordering::Relaxed);
                self.shared.schedule_task();
                report_queue_rearm(QueueRearmReport {
                    identity: self.shared.identity,
                    outcome: QueueRearmOutcome::WorkPending,
                });
            }
            Ok(NetRearmResult::RetryAt { .. }) => {
                report_queue_rearm(QueueRearmReport {
                    identity: self.shared.identity,
                    outcome: QueueRearmOutcome::RetryAt,
                });
            }
            Err(error) => {
                self.disable_after_error("IRQ rearm", &error);
                report_queue_rearm(QueueRearmReport {
                    identity: self.shared.identity,
                    outcome: QueueRearmOutcome::Failed,
                });
            }
        }
    }

    fn schedule_elapsed_retry(&mut self, now_nanos: u64) {
        if self.retry_at.is_some_and(|deadline| now_nanos >= deadline) {
            self.retry_at = None;
            self.shared.schedule_task();
        }
    }
}

pub(super) const fn budget_was_exhausted(processed: usize, budget: usize) -> bool {
    budget != 0 && processed == budget
}

pub(super) struct ExecutorControl {
    pub(super) owner_cpu: usize,
    pub(super) command: AtomicU8,
    pub(super) affinity_status: AtomicU8,
    pub(super) startup_status: AtomicU8,
    pub(super) shutdown_status: AtomicU8,
    pub(super) prune_status: AtomicU8,
    pub(super) publication_status: AtomicU8,
    pub(super) startup_error: RawSpinLock<Option<NetError>>,
    pub(super) notify: Arc<QueueNotification>,
}

pub(super) struct ExecutorLease {
    pub(super) control: Arc<ExecutorControl>,
    pub(super) task: ax_task::thread::ThreadHandle,
}

impl ExecutorLease {
    pub(super) fn join(self) {
        if let Err(error) = self.task.join() {
            log::error!(
                "failed to join network queue executor for CPU {}: {error}",
                self.control.owner_cpu
            );
        }
    }

    pub(super) fn join_stopped(self) -> Result<(), super::NetworkRuntimeError> {
        self.task
            .join()
            .map_err(super::NetworkRuntimeError::WorkerJoin)?;
        if self.control.shutdown_status.load(Ordering::Acquire) != STATUS_READY {
            return Err(super::NetworkRuntimeError::DmaShutdownUnconfirmed);
        }
        Ok(())
    }

    pub(super) fn stop(&self, irq_synchronized: bool) {
        self.control.command.store(
            if irq_synchronized {
                COMMAND_STOP
            } else {
                COMMAND_QUARANTINE
            },
            Ordering::Release,
        );
        self.control.notify.notify();
    }
}

pub(super) fn queue_executor_main(
    mut groups: Vec<QueueGroupExecutor>,
    mut wifi: Vec<WifiExecutorSlot>,
    control: Arc<ExecutorControl>,
) {
    let current = ax_task::thread::current::current_thread_handle()
        .unwrap_or_else(|error| panic!("network queue executor has no scheduler thread: {error}"));
    let waiter = ax_task::sync::irq::IrqWorkerWaiter::new(current.wake_handle());
    if ax_percpu::this_cpu_id() != control.owner_cpu {
        control
            .affinity_status
            .store(STATUS_FAILED, Ordering::Release);
        control.notify.notify();
        quarantine_executor_resources(groups, wifi);
        return;
    }
    control
        .affinity_status
        .store(STATUS_READY, Ordering::Release);
    control.notify.notify();

    while control.command.load(Ordering::Acquire) == COMMAND_WAIT {
        control.notify.wait(&waiter);
    }
    if let Some(irq_synchronized) =
        requested_irq_synchronization(control.command.load(Ordering::Acquire))
    {
        release_executor_resources(groups, wifi, irq_synchronized, &control);
        return;
    }

    let initialization = groups
        .iter_mut()
        .try_for_each(|group| group.initialize(|| &waiter));
    if let Err(error) = initialization {
        *control.startup_error.lock_irqsave() = Some(error);
    }
    control.startup_status.store(
        if control.startup_error.lock_irqsave().is_none() {
            STATUS_READY
        } else {
            STATUS_FAILED
        },
        Ordering::Release,
    );
    control.notify.notify();
    if control.startup_error.lock_irqsave().is_some() {
        let irq_synchronized = wait_for_cleanup_command(&control, &waiter);
        release_executor_resources(groups, wifi, irq_synchronized, &control);
        return;
    }

    loop {
        let command = control.command.load(Ordering::Acquire);
        if let Some(irq_synchronized) = requested_irq_synchronization(command) {
            release_executor_resources(groups, wifi, irq_synchronized, &control);
            return;
        }
        if command == COMMAND_PRUNE
            && control.prune_status.load(Ordering::Acquire) == STATUS_PENDING
        {
            let result = groups
                .iter_mut()
                .try_for_each(QueueGroupExecutor::stop_if_wifi_absent);
            if let Err(error) = result {
                *control.startup_error.lock_irqsave() = Some(error);
                control.prune_status.store(STATUS_FAILED, Ordering::Release);
                control.notify.notify();
                let irq_synchronized = wait_for_cleanup_command(&control, &waiter);
                release_executor_resources(groups, wifi, irq_synchronized, &control);
                return;
            }
            control.prune_status.store(STATUS_READY, Ordering::Release);
            control.notify.notify();
        }
        if let Some(status) = retain_started_executor_groups(&mut groups, &mut wifi, command) {
            control.publication_status.store(status, Ordering::Release);
            control.notify.notify();
            if status == STATUS_EMPTY {
                return;
            }
            break;
        }
        control.notify.wait(&waiter);
    }

    loop {
        if let Some(irq_synchronized) =
            requested_irq_synchronization(control.command.load(Ordering::Acquire))
        {
            release_executor_resources(groups, wifi, irq_synchronized, &control);
            return;
        }

        let now_nanos = ax_time::monotonic_time_nanos();
        for group in &mut groups {
            group.schedule_elapsed_retry(now_nanos);
        }
        let mut cpu_work = 0;
        let mut runnable = process_wifi_requests(&mut groups, &mut wifi);
        for group in &mut groups {
            if cpu_work >= CPU_ROUND_BUDGET || !group.shared.claim() {
                continue;
            }
            runnable = true;
            match group.poll(CPU_ROUND_BUDGET - cpu_work) {
                GroupPollOutcome::Idle(work) => {
                    cpu_work += work;
                    group.finish_idle();
                }
                GroupPollOutcome::More(work) => {
                    cpu_work += work;
                    group.shared.finish_more();
                }
                GroupPollOutcome::Blocked(work) => {
                    cpu_work += work;
                }
                // A failed round reports its work through the event port, but
                // the round budget keeps the previous accounting and does not
                // charge it.
                GroupPollOutcome::Failed(_) => {}
            }
        }
        for slot in &mut wifi {
            if groups[slot.group_index].shared.is_disabled() {
                slot.fail_link();
            } else {
                slot.observe_link_loss();
            }
        }
        if runnable && cpu_work >= CPU_ROUND_BUDGET {
            crate::yield_network_thread();
            continue;
        }
        let now_nanos = ax_time::monotonic_time_nanos();
        if !wifi
            .iter()
            .any(|slot| slot.has_runnable_work(&groups, now_nanos))
            && !groups.iter().any(|group| {
                let state = group.shared.state.load(Ordering::Acquire);
                state & STATE_MASK == STATE_SCHEDULED
                    || (state & STATE_MASK == STATE_POLLING && state & STATE_MISSED != 0)
            })
        {
            let deadline_nanos = wifi
                .iter()
                .filter_map(WifiExecutorSlot::deadline)
                .chain(groups.iter().filter_map(|group| group.retry_at))
                .min();
            match executor_wait(ax_time::monotonic_time_nanos(), deadline_nanos) {
                ExecutorWait::Notification => control.notify.wait(&waiter),
                ExecutorWait::Deadline(duration) => {
                    control.notify.wait_timeout(&waiter, duration);
                }
                ExecutorWait::Ready => {}
            }
        }
    }
}

fn retain_started_executor_groups(
    groups: &mut Vec<QueueGroupExecutor>,
    wifi: &mut Vec<WifiExecutorSlot>,
    command: u8,
) -> Option<u8> {
    if command != COMMAND_RUN {
        return None;
    }
    let mut next_index = 0;
    let group_indices = groups
        .iter()
        .map(|group| {
            if group.shared.startup_absent() {
                None
            } else {
                let index = next_index;
                next_index += 1;
                Some(index)
            }
        })
        .collect::<Vec<_>>();
    wifi.retain_mut(|slot| {
        if let Some(index) = group_indices[slot.group_index] {
            slot.group_index = index;
            true
        } else {
            false
        }
    });
    groups.retain(|group| !group.shared.startup_absent());
    Some(if groups.is_empty() {
        STATUS_EMPTY
    } else {
        STATUS_READY
    })
}

fn wait_for_cleanup_command(
    control: &ExecutorControl,
    waiter: &ax_task::sync::irq::IrqWorkerWaiter,
) -> bool {
    loop {
        if let Some(irq_synchronized) =
            requested_irq_synchronization(control.command.load(Ordering::Acquire))
        {
            return irq_synchronized;
        }
        control.notify.wait(waiter);
    }
}

fn release_executor_resources(
    groups: Vec<QueueGroupExecutor>,
    mut wifi: Vec<WifiExecutorSlot>,
    irq_synchronized: bool,
    control: &ExecutorControl,
) {
    let stopped = if irq_synchronized {
        for slot in &mut wifi {
            slot.cancel_active();
        }
        drop(wifi);
        shutdown_queue_groups(groups, true)
    } else {
        quarantine_executor_resources(groups, wifi);
        false
    };
    // Release publishes the device stop proof before the joining owner reads it.
    control.shutdown_status.store(
        if stopped { STATUS_READY } else { STATUS_FAILED },
        Ordering::Release,
    );
}

fn shutdown_queue_groups(mut groups: Vec<QueueGroupExecutor>, irq_synchronized: bool) -> bool {
    debug_assert!(irq_synchronized);
    let mut dma_stopped = true;
    for group in &mut groups {
        group.shared.disable();
        if group.shared.startup_absent() {
            // Startup cancellation or shutdown completed before this marker was
            // published, so no control endpoint owns live DMA to shut down.
            continue;
        }
        let _ = group.group.irq_control.quiesce();
        if group.group.irq_control.shutdown().is_err() {
            dma_stopped = false;
        }
    }
    if !dma_stopped {
        log::warn!(
            "quarantining {} network poll groups because DMA shutdown was not confirmed",
            groups.len()
        );
    }
    release_or_quarantine(
        groups,
        backing_can_be_released(irq_synchronized, dma_stopped),
    );
    dma_stopped
}

fn quarantine_executor_resources(groups: Vec<QueueGroupExecutor>, wifi: Vec<WifiExecutorSlot>) {
    for group in &groups {
        group.shared.disable();
    }
    for slot in &wifi {
        slot.abandon_active();
    }
    log::warn!(
        "quarantining {} network poll groups because IRQ callback synchronization was not \
         confirmed",
        groups.len()
    );
    core::mem::forget(groups);
    core::mem::forget(wifi);
}

pub(super) fn release_or_quarantine<T>(resource: T, dma_stopped: bool) {
    if dma_stopped {
        drop(resource);
    } else {
        core::mem::forget(resource);
    }
}

pub(super) const fn backing_can_be_released(irq_synchronized: bool, dma_stopped: bool) -> bool {
    irq_synchronized && dma_stopped
}

pub(super) const fn requested_irq_synchronization(command: u8) -> Option<bool> {
    match command {
        COMMAND_STOP => Some(true),
        COMMAND_QUARANTINE => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_executor_waits_only_for_notification_without_a_deadline() {
        assert_eq!(executor_wait(100, None), ExecutorWait::Notification);
    }

    #[test]
    fn retry_deadline_waits_for_exact_remaining_duration() {
        assert_eq!(
            executor_wait(100, Some(175)),
            ExecutorWait::Deadline(core::time::Duration::from_nanos(75))
        );
        assert_eq!(executor_wait(175, Some(175)), ExecutorWait::Ready);
    }
}
