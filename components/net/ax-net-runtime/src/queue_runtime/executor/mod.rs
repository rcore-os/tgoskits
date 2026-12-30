use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicU8, Ordering};

use ax_sync::RawSpinLock;
use rd_net::{
    DmaBuffer, NetError, NetOwnerStartupProgress, NetRearmResult, PreparedNetPollGroup,
    RxCompletion, TxChecksumCapabilities, TxSubmitOptions,
};
use ringbuf::{
    HeapCons, HeapProd,
    traits::{Consumer, Producer},
};

use super::{
    ACK_EMPTY, ACK_FAILED, ACK_PARK_FAILED, COMMAND_PARK, COMMAND_PRUNE, COMMAND_QUARANTINE,
    COMMAND_RUN, COMMAND_START, COMMAND_STOP, COMMAND_WAIT, CPU_ROUND_BUDGET, PollGroupState,
    QUEUE_BUDGET, QueueNotification, STATE_MASK, STATE_MISSED, STATE_POLLING, STATE_SCHEDULED,
    TxQueueDiscipline,
};
use crate::{
    device::{ETH_ZLEN, ETHERNET_FRAME_CAPACITY, NetDeviceError, NetDeviceResult},
    observe::{
        QUEUE_BACKPRESSURE, QUEUE_POLL, QUEUE_REARM, QueueBackpressureReason,
        QueueBackpressureReport, QueueBackpressureStage, QueuePollOutcome, QueuePollReport,
        QueueRearmOutcome, QueueRearmReport, RX_PUBLISH, RxPublishReport, TX_SUBMIT,
        TxSubmitReport,
    },
};

mod wifi;

pub(super) use wifi::WifiExecutorSlot;
use wifi::process_wifi_requests;

pub(super) struct TxRequest {
    pub(super) buffer: DmaBuffer,
    pub(super) options: TxSubmitOptions,
}

pub(super) struct ProtocolGroupPort {
    pub(super) can_tx: bool,
    pub(super) rx_ready: HeapCons<RxCompletion>,
    pub(super) rx_recycle: HeapProd<DmaBuffer>,
    pub(super) tx_ready: HeapProd<TxRequest>,
    pub(super) tx_free: HeapCons<DmaBuffer>,
    pub(super) tx_spare: Option<DmaBuffer>,
    pub(super) shared: Arc<PollGroupState>,
}

impl ProtocolGroupPort {
    pub(super) fn transmit_frame_with_options(
        &mut self,
        frame_len: usize,
        options: TxSubmitOptions,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> NetDeviceResult {
        if self.shared.is_disabled() {
            return Err(NetDeviceError::Stopped);
        }
        let Some(mut buffer) = self.tx_spare.take().or_else(|| self.tx_free.try_pop()) else {
            return Err(NetDeviceError::Again);
        };
        let tx_len = frame_len.max(ETH_ZLEN);
        if buffer.set_len(tx_len).is_err() {
            self.tx_spare = Some(buffer);
            return Err(NetDeviceError::InvalidParam);
        }
        buffer.write_with_cpu(|target| {
            fill(&mut target[..frame_len]);
            target[frame_len..].fill(0);
        });
        if let Err(request) = self.tx_ready.try_push(TxRequest { buffer, options }) {
            self.tx_spare = Some(request.buffer);
            return Err(NetDeviceError::Again);
        }
        self.shared.schedule_task();
        Ok(())
    }
}

pub(super) struct PendingProtocolTx {
    frame: Box<[u8]>,
    options: TxSubmitOptions,
}

pub(crate) struct QueueFramePort {
    pub(crate) name: String,
    pub(crate) mac: [u8; 6],
    pub(super) groups: Vec<ProtocolGroupPort>,
    /// Device-level policy for handling a busy transmit queue.
    pub(super) tx_queue_discipline: TxQueueDiscipline,
    /// Lazily allocated FIFO storage used only by `TxQueueDiscipline::Fifo`.
    pub(super) pending_tx: VecDeque<PendingProtocolTx>,
    pub(super) next_rx: usize,
    pub(super) next_tx: usize,
    pub(crate) checksum_capabilities: TxChecksumCapabilities,
}

impl QueueFramePort {
    pub(crate) fn drain_rx_drops(&mut self) -> u64 {
        self.groups
            .iter()
            .map(|group| group.shared.take_pending_rx_drops())
            .sum()
    }

    pub(crate) fn transmit(
        &mut self,
        frame_len: usize,
        options: TxSubmitOptions,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> NetDeviceResult {
        if !self
            .groups
            .iter()
            .any(|g| g.can_tx && !g.shared.is_disabled())
        {
            return Err(NetDeviceError::Stopped);
        }
        let TxQueueDiscipline::Fifo { max_frames } = self.tx_queue_discipline else {
            debug_assert!(self.pending_tx.is_empty());
            return self.try_transmit_with_options(frame_len, options, fill);
        };

        self.flush_pending_tx()?;
        if self.pending_tx.len() >= max_frames.get() {
            return Err(NetDeviceError::Again);
        }
        if self.pending_tx.is_empty() {
            let mut filled = false;
            match self.try_transmit_with_options(frame_len, options, &mut |target| {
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
        // Allocate only for a busy FIFO. Superpackets must stay in DMA
        // storage, so leave them with the producer under pressure.
        if options.tso_mss.is_some() {
            return Err(NetDeviceError::Again);
        }
        if frame_len > ETHERNET_FRAME_CAPACITY {
            return Err(NetDeviceError::InvalidParam);
        }
        let mut frame = vec![0; frame_len].into_boxed_slice();
        fill(&mut frame);
        self.pending_tx
            .push_back(PendingProtocolTx { frame, options });
        Ok(())
    }

    /// The link consumes bytes synchronously. The sole producer returns the
    /// detached token on its own SPSC ring before dispatching another frame.
    pub(crate) fn receive(
        &mut self,
        consume: impl FnOnce(&[u8], rd_net::RxChecksum),
    ) -> NetDeviceResult<usize> {
        self.flush_pending_tx()?;
        let count = self.groups.len();
        for offset in 0..count {
            let index = (self.next_rx + offset) % count;
            let group = &mut self.groups[index];
            let Some(completion) = group.rx_ready.try_pop() else {
                continue;
            };
            self.next_rx = (index + 1) % count;
            let RxCompletion {
                buffer,
                packet_len,
                metadata,
                ..
            } = completion;
            let result = if packet_len <= buffer.capacity() {
                buffer.read_with_cpu(packet_len, |bytes| consume(bytes, metadata.checksum));
                Ok(packet_len)
            } else {
                Err(NetDeviceError::Io)
            };
            // Each published RX consumed a replacement. The return ring
            // holds the entire replacement budget, including tiny NIC rings.
            let recycled = group.rx_recycle.try_push(buffer);
            group.shared.schedule_task();
            recycled.map_err(|_| NetDeviceError::Io)?;
            return result;
        }
        Err(NetDeviceError::Again)
    }

    pub(super) fn retain_started_groups(&mut self) -> bool {
        self.groups.retain(|group| !group.shared.startup_absent());
        !self.groups.is_empty()
    }

    fn try_transmit_with_options(
        &mut self,
        frame_len: usize,
        options: TxSubmitOptions,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> NetDeviceResult {
        if let Some(hash) = options.flow_hash {
            let count = self.groups.iter().filter(|g| g.can_tx).count();
            if count == 0 {
                return Err(NetDeviceError::Stopped);
            }
            let group = self
                .groups
                .iter_mut()
                .filter(|g| g.can_tx)
                .nth(hash as usize % count)
                .ok_or(NetDeviceError::Stopped)?;
            return group.transmit_frame_with_options(frame_len, options, fill);
        }
        for offset in 0..self.groups.len() {
            let index = (self.next_tx + offset) % self.groups.len();
            let mut filled = false;
            if !self.groups[index].can_tx || self.groups[index].shared.is_disabled() {
                continue;
            }
            let mut fill_once = |target: &mut [u8]| {
                filled = true;
                fill(target);
            };
            match self.groups[index].transmit_frame_with_options(frame_len, options, &mut fill_once)
            {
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
            match self.try_transmit_with_options(
                request.frame.len(),
                request.options,
                &mut |target| target.copy_from_slice(&request.frame),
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
    completion: Option<RxCompletion>,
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
    pub(super) rx_ready: HeapProd<RxCompletion>,
    pub(super) rx_recycle: HeapCons<DmaBuffer>,
    pub(super) rx_spares: Vec<DmaBuffer>,
    pub(super) rx_extra_buffers: usize,
    pub(super) tx_ready: HeapCons<TxRequest>,
    pub(super) tx_free: HeapProd<DmaBuffer>,
    pub(super) pending_rx: Option<RxCompletion>,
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
        self.group.owner.control().quiesce()?;
        stop_dma(self.group.owner.control())?;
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

    fn take_rx_replacement(
        rx: &rd_net::RxBuffers,
        spares: &mut Vec<DmaBuffer>,
        extra: &mut usize,
    ) -> Option<DmaBuffer> {
        if let Some(buffer) = spares.pop() {
            return Some(buffer);
        }
        // In addition to the hardware ring, allow one ring/batch of detached
        // tokens. Protocol consumers cannot cause unbounded DMA allocation by
        // retaining received packets; reaching the limit uses the drop path.
        if *extra >= rx.capacity().max(QUEUE_BUDGET) {
            return None;
        }
        let buffer = rx.allocate_replacement().ok()?;
        *extra += 1;
        Some(buffer)
    }

    fn initialize(
        &mut self,
        waiter: &ax_task::sync::irq::IrqWorkerWaiter,
        command: &AtomicU8,
    ) -> Result<(), NetError> {
        let control = self.group.owner.control();
        loop {
            if command.load(Ordering::Acquire) != COMMAND_START {
                return Err(NetError::Stopped);
            }
            match control.poll_start(ax_time::monotonic_time_nanos()) {
                Ok(NetOwnerStartupProgress::Ready) => break,
                Ok(NetOwnerStartupProgress::Pending) => crate::yield_network_thread(),
                Ok(NetOwnerStartupProgress::WaitForInterrupt) => {
                    self.shared.wait_startup_irq(waiter);
                }
                Ok(
                    NetOwnerStartupProgress::WaitForInterruptUntil { deadline_nanos }
                    | NetOwnerStartupProgress::RetryAt { deadline_nanos },
                ) => {
                    self.shared.wait_startup_deadline(waiter, deadline_nanos);
                }
                Err(NetError::DeviceNotPresent) => {
                    stop_dma(control)?;
                    self.shared.mark_startup_absent();
                    return Ok(());
                }
                // The executor waits for IRQ synchronization before unwinding
                // all groups, including one that only partially started.
                Err(error) => return Err(error),
            }
        }
        if let Some(pool) = &self.group.tx_pool {
            for _ in 0..pool.capacity() {
                let buffer = pool.allocate(pool.buffer_size())?;
                self.tx_free
                    .try_push(buffer)
                    .map_err(|_| NetError::InvalidParts)?;
            }
        }
        if let Some(rx) = &mut self.group.rx_buffers {
            let queue = self.group.owner.rx().ok_or(NetError::InvalidParts)?;
            rx.initial_refill(queue, rx.capacity())?;
        }
        self.shared.activate()?;
        self.rearm()
    }

    /// Runs one poll round and reports it exactly once.
    fn poll(&mut self, cpu_budget: usize) -> GroupPollOutcome {
        let outcome = self.poll_inner(cpu_budget);
        QUEUE_POLL.report(|| QueuePollReport {
            identity: self.shared.identity,
            budget: cpu_budget,
            work_units: outcome.work(),
            outcome: outcome.kind(),
        });
        outcome
    }

    fn publish_rx(
        shared: &PollGroupState,
        ready: &mut HeapProd<RxCompletion>,
        completion: RxCompletion,
    ) -> Result<(), RxCompletion> {
        let len = completion.packet_len;
        let metadata = completion.metadata;
        #[cfg(feature = "irq-test")]
        let matched = shared.probe.match_frame(&completion);
        ready.try_push(completion)?;
        #[cfg(feature = "irq-test")]
        {
            shared.probe.issued();
            if let Some(word) = matched {
                shared.probe.published(word);
            }
        }
        shared.stats.record_rx_publish(metadata);
        RX_PUBLISH.report(|| RxPublishReport {
            metadata,
            identity: shared.identity,
            len,
        });
        shared.request_protocol();
        Ok(())
    }

    fn poll_inner(&mut self, cpu_budget: usize) -> GroupPollOutcome {
        if self.shared.is_disabled() {
            return GroupPollOutcome::Failed(0);
        }
        if let Err(error) = self.group.owner.control().quiesce() {
            self.disable_after_error("IRQ quiesce", &error);
            return GroupPollOutcome::Failed(0);
        }

        let mut work = 0;
        if let Some(buffer) = self.pending_tx_free.take() {
            if let Err(buffer) = self.tx_free.try_push(buffer) {
                self.pending_tx_free = Some(buffer);
                return GroupPollOutcome::Blocked(work);
            }
            self.shared.request_protocol();
        }

        let tx_completion_budget = QUEUE_BUDGET.min(cpu_budget.saturating_sub(work));
        let mut tx_completed = 0;
        if let Some(tx) = self.group.owner.tx() {
            while tx_completed < tx_completion_budget {
                let Some(buffer) = tx.reclaim() else {
                    break;
                };
                #[cfg(feature = "irq-test")]
                self.shared.probe.retired(1);
                tx_completed += 1;
                work += 1;
                if let Err(buffer) = self.tx_free.try_push(buffer) {
                    self.pending_tx_free = Some(buffer);
                    return GroupPollOutcome::Blocked(work);
                }
                self.shared.request_protocol();
            }
        }
        let tx_submit_budget = QUEUE_BUDGET.min(cpu_budget.saturating_sub(work));
        let mut submitted = 0;
        if let Some(tx) = self.group.owner.tx() {
            while submitted < tx_submit_budget {
                let request = match self.pending_tx.take().or_else(|| self.tx_ready.try_pop()) {
                    Some(request) => request,
                    None => break,
                };
                // The protocol sets the buffer length to the frame length before
                // queueing the request, so this is what the driver receives.
                let frame_len = request.buffer.len();
                request.buffer.prepare_for_device();
                match tx.submit_with_options(request.buffer, request.options) {
                    Ok(()) => {
                        #[cfg(feature = "irq-test")]
                        self.shared.probe.issued();
                        submitted += 1;
                        work += 1;
                        self.shared.stats.record_tx_submit(request.options);
                        TX_SUBMIT.report(|| TxSubmitReport {
                            checksum: request.options.checksum,
                            tso_mss: request.options.tso_mss,
                            identity: self.shared.identity,
                            len: frame_len,
                        });
                    }
                    Err(error) => {
                        let (buffer, reason) = error.into_parts();
                        if let Some(reported) = backpressure_reason(&reason) {
                            QUEUE_BACKPRESSURE.report(|| QueueBackpressureReport {
                                identity: self.shared.identity,
                                stage: QueueBackpressureStage::TxSubmit,
                                reason: reported,
                            });
                            self.pending_tx = Some(TxRequest {
                                buffer,
                                options: request.options,
                            });
                            // RX completion and refill may release resources
                            // needed by a busy software-backed TX queue. Retain
                            // this request, but service RX before rearming IRQs.
                            break;
                        }
                        if let Err(buffer) = self.tx_free.try_push(buffer) {
                            self.pending_tx_free = Some(buffer);
                            if submitted > 0 {
                                tx.flush();
                            }
                            return GroupPollOutcome::Blocked(work);
                        }
                    }
                }
            }
            if submitted > 0 {
                tx.flush();
            }
        }
        if let Some(completion) = self.pending_rx.take()
            && let Err(completion) = Self::publish_rx(&self.shared, &mut self.rx_ready, completion)
        {
            self.pending_rx = Some(completion);
            return GroupPollOutcome::Blocked(work);
        }

        let per_class = QUEUE_BUDGET.min(cpu_budget.saturating_sub(work));
        let mut recycled = 0;
        while recycled < per_class {
            let Some(buffer) = self.rx_recycle.try_pop() else {
                break;
            };
            self.rx_spares.push(buffer);
            recycled += 1;
        }
        #[cfg(feature = "irq-test")]
        self.shared.probe.retired(recycled);
        work += recycled;

        let rx_budget = QUEUE_BUDGET.min(cpu_budget.saturating_sub(work));
        let mut received = 0;
        let mut rx_refill_blocked = false;
        if let (Some(rx), Some(queue)) = (&mut self.group.rx_buffers, self.group.owner.rx()) {
            loop {
                while !rx_refill_blocked && work < cpu_budget {
                    let Some(pending) = self.pending_rx_refill.pop_front() else {
                        break;
                    };
                    match rx.recycle(queue, pending.replacement) {
                        Ok(()) => {
                            work += 1;
                            if let Some(completion) = pending.completion
                                && let Err(completion) =
                                    Self::publish_rx(&self.shared, &mut self.rx_ready, completion)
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
                            QUEUE_BACKPRESSURE.report(|| QueueBackpressureReport {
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
                    || self.pending_rx_refill.len() >= rx.capacity()
                {
                    break;
                }
                let Some(completion) = rx.reclaim(queue) else {
                    break;
                };
                received += 1;
                work += 1;
                let replacement = match Self::take_rx_replacement(
                    rx,
                    &mut self.rx_spares,
                    &mut self.rx_extra_buffers,
                ) {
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
                        self.shared.request_protocol();
                        continue;
                    }
                };
                // Retain completion ownership until its replacement is submitted.
                // Reclaim remains allowed while refill is blocked: software-backed
                // queues may need completion-ring space before they accept buffers.
                // The retained queue is bounded by the hardware RX capacity.
                self.pending_rx_refill.push_back(PendingRxRefill {
                    completion: Some(completion),
                    replacement,
                });
            }
        }

        if rx_refill_blocked {
            return rx_refill_retry_outcome(work, received);
        }

        let exhausted = budget_was_exhausted(received, rx_budget)
            || budget_was_exhausted(tx_completed, tx_completion_budget)
            || budget_was_exhausted(submitted, tx_submit_budget)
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
        if let Err(error) = self.rearm() {
            self.disable_after_error("IRQ rearm", &error);
            QUEUE_REARM.report(|| QueueRearmReport {
                identity: self.shared.identity,
                outcome: QueueRearmOutcome::Failed,
            });
        }
    }

    fn rearm(&mut self) -> Result<(), NetError> {
        match self
            .group
            .owner
            .control()
            .rearm_and_check(ax_time::monotonic_time_nanos())?
        {
            NetRearmResult::Idle => {
                #[cfg(feature = "irq-test")]
                if self.shared.state.load(Ordering::Acquire) == super::STATE_IDLE {
                    self.shared.probe.rearmed();
                }
            }
            NetRearmResult::WorkPending(_) => {
                self.shared.stats.rearm_race.fetch_add(1, Ordering::Relaxed);
                self.shared.schedule_task();
                QUEUE_REARM.report(|| QueueRearmReport {
                    identity: self.shared.identity,
                    outcome: QueueRearmOutcome::WorkPending,
                });
            }
            NetRearmResult::RetryAt { deadline_nanos } => {
                self.retry_at = Some(deadline_nanos);
                QUEUE_REARM.report(|| QueueRearmReport {
                    identity: self.shared.identity,
                    outcome: QueueRearmOutcome::RetryAt,
                });
            }
        }
        Ok(())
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
    pub(super) reply: AtomicU8,
    pub(super) coordinator: Arc<ax_task::sync::WaitQueue>,
    pub(super) startup_error: RawSpinLock<Option<NetError>>,
    pub(super) notify: Arc<QueueNotification>,
}

impl ExecutorControl {
    fn acknowledge(&self, reply: u8) {
        self.reply.store(reply, Ordering::Release);
        self.coordinator.notify_all();
    }

    fn complete(&self, command: u8, result: Result<(), NetError>) {
        if let Err(error) = result {
            *self.startup_error.lock_irqsave() = Some(error);
            self.acknowledge(ACK_FAILED);
        } else {
            self.acknowledge(command);
        }
    }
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
        if self.control.reply.load(Ordering::Acquire) != COMMAND_STOP {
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
        control.acknowledge(ACK_FAILED);
        quarantine_executor_resources(groups, wifi);
        return;
    }
    control.acknowledge(COMMAND_WAIT);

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
        .try_for_each(|group| group.initialize(&waiter, &control.command));
    control.complete(COMMAND_START, initialization);

    loop {
        let command = control.command.load(Ordering::Acquire);
        if command == COMMAND_PARK {
            park_and_release(groups, wifi, &control, &waiter);
            return;
        }
        if let Some(synchronized) = requested_irq_synchronization(command) {
            release_executor_resources(groups, wifi, synchronized, &control);
            return;
        }
        if command == COMMAND_PRUNE && control.reply.load(Ordering::Acquire) == COMMAND_START {
            let result = groups
                .iter_mut()
                .try_for_each(QueueGroupExecutor::stop_if_wifi_absent);
            control.complete(COMMAND_PRUNE, result);
        }
        if command == COMMAND_RUN {
            retain_started_executor_groups(&mut groups, &mut wifi);
            if groups.is_empty() {
                control.acknowledge(ACK_EMPTY);
                return;
            }
            control.acknowledge(COMMAND_RUN);
            break;
        }
        control.notify.wait(&waiter);
    }

    loop {
        if control.command.load(Ordering::Acquire) == COMMAND_PARK {
            park_and_release(groups, wifi, &control, &waiter);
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
) {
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
}

fn park_and_release(
    mut groups: Vec<QueueGroupExecutor>,
    wifi: Vec<WifiExecutorSlot>,
    control: &ExecutorControl,
    waiter: &ax_task::sync::irq::IrqWorkerWaiter,
) {
    let mut parked = true;
    for group in &mut groups {
        group.shared.disable();
        if !group.shared.startup_absent()
            && let Err(error) = group.group.owner.control().quiesce()
        {
            log::error!("network owner failed to quiesce: {error}");
            parked = false;
        }
    }
    // No worker may reset a shared device until all owners have stopped
    // publishing descriptors and the coordinator has fenced its IRQ routes.
    control.acknowledge(if parked {
        COMMAND_PARK
    } else {
        ACK_PARK_FAILED
    });
    loop {
        if let Some(synchronized) =
            requested_irq_synchronization(control.command.load(Ordering::Acquire))
        {
            release_executor_resources(groups, wifi, synchronized && parked, control);
            return;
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
        shutdown_queue_groups(groups)
    } else {
        quarantine_executor_resources(groups, wifi);
        false
    };
    control.acknowledge(if stopped { COMMAND_STOP } else { ACK_FAILED });
}

/// Poll without holding a queue or register lock between attempts. The
/// executor owns the clock and waiting policy; the device owns reset proof.
fn stop_dma(control: &mut dyn rd_net::NetPollControl) -> Result<(), NetError> {
    while control
        .poll_shutdown(ax_time::monotonic_time_nanos())?
        .is_pending()
    {
        crate::yield_network_thread();
    }
    Ok(())
}

fn shutdown_queue_groups(mut groups: Vec<QueueGroupExecutor>) -> bool {
    let mut dma_stopped = true;
    for group in &mut groups {
        group.shared.disable();
        if group.shared.startup_absent() {
            // Startup cancellation or shutdown completed before this marker was
            // published, so no control endpoint owns live DMA to shut down.
            continue;
        }
        if let Err(error) = stop_dma(group.group.owner.control()) {
            log::error!("network owner failed to stop DMA: {error}");
            dma_stopped = false;
        }
    }
    if !dma_stopped {
        log::warn!(
            "quarantining {} network poll groups because DMA shutdown was not confirmed",
            groups.len()
        );
    }
    release_or_quarantine(groups, dma_stopped);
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

const fn requested_irq_synchronization(command: u8) -> Option<bool> {
    match command {
        COMMAND_STOP => Some(true),
        COMMAND_QUARANTINE => Some(false),
        _ => None,
    }
}
