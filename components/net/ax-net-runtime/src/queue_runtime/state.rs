use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use rd_net::NetPollGroupId;

use super::{
    QueueNotification, STATE_DISABLED, STATE_IDLE, STATE_MASK, STATE_MISSED, STATE_POLLING,
    STATE_SCHEDULED, STATE_STARTING,
};
use crate::observe::{QUEUE_REARM, QueueRearmOutcome, QueueRearmReport};

/// Immutable identity of one poll group.
///
/// The fields are fixed while the runtime is built and never change afterwards,
/// so a snapshot taken at any time can be attributed to the same queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetQueueIdentity {
    /// Index of the device in the order the runtime was built with, i.e. its
    /// discovery order.  Startup can skip a device, so this index is not the
    /// published interface order that `InterfaceId` and the interface names
    /// follow; the runtime keeps the two apart.
    pub discovery_order: usize,
    /// Queue group id assigned by the device driver.  It is local to its
    /// device, so `(discovery_order, group_id)` is the key that identifies a
    /// poll group.
    pub group_id: NetPollGroupId,
    /// CPU that owns the group's hard IRQ callback and queue executor.
    pub owner_cpu: usize,
}

/// Counters observed for one poll group, captured as a copyable snapshot.
///
/// Every field is read from its own atomic, so the values are independent
/// samples rather than one instant of the group: a single field is monotonic
/// and current, but combinations of fields may not describe the same moment.
/// Consumers must not derive cross-field invariants (for example that
/// `irq_to_poll_remote_wake` never exceeds `irq`) from one snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetQueueStats {
    /// Non-spurious hard-IRQ callbacks observed for this group.
    pub irq: u64,
    /// Transitions from idle to scheduled.
    pub schedule: u64,
    /// Scheduling attempts coalesced into an already scheduled or polling group.
    pub missed: u64,
    /// Poll rounds claimed by the owner CPU.
    pub poll_batches: u64,
    /// Poll rounds that stopped after exhausting the per-class or CPU budget.
    pub budget_exhaustion: u64,
    /// Hard-IRQ callbacks reported as spurious by the driver.
    pub spurious: u64,
    /// Hard-IRQ callbacks where the driver deferred probing for later.
    pub probe_deferred: u64,
    /// Rearm attempts that found work pending instead of entering idle.
    pub rearm_race: u64,
    /// CPU that most recently handled a non-spurious hard IRQ, or `None`
    /// before the first.
    pub last_irq_cpu: Option<usize>,
    /// CPU that most recently claimed a poll round, or `None` before the first.
    pub last_poll_cpu: Option<usize>,
    /// Number of interrupts delivered on a CPU other than the group's owner.
    pub irq_to_poll_remote_wake: u64,
    /// Frames dropped on this group's RX path; never reset.
    ///
    /// The device layer folds the same drops, through a separate increment,
    /// into the interface `rx_dropped` counter; the two count the same events
    /// and must not be added together.
    pub rx_drops: u64,
    /// Published frames with a hardware RSS hash, including zero hashes.
    pub rx_rss: u64,
    /// Published frames with a successful hardware transport checksum report.
    pub rx_checksum_passed: u64,
    /// Published frames with a hardware transport checksum failure.
    pub rx_checksum_failed: u64,
    /// Published frames without a hardware transport checksum verdict.
    pub rx_checksum_unknown: u64,
    /// Accepted TX descriptors requesting checksums, including segmentation.
    pub tx_checksum: u64,
    /// Accepted TCP segmentation submissions, not resulting wire packets.
    pub tx_tso: u64,
    /// Frames accepted by the device, counting a TSO submission once.
    pub tx_submitted: u64,
}

pub(super) struct QueueStatsAtomic {
    pub(super) irq: AtomicU64,
    pub(super) schedule: AtomicU64,
    pub(super) missed: AtomicU64,
    pub(super) poll_batches: AtomicU64,
    pub(super) budget_exhaustion: AtomicU64,
    pub(super) spurious: AtomicU64,
    pub(super) probe_deferred: AtomicU64,
    pub(super) rearm_race: AtomicU64,
    pub(super) last_irq_cpu: AtomicUsize,
    pub(super) last_poll_cpu: AtomicUsize,
    pub(super) irq_to_poll_remote_wake: AtomicU64,
    pub(super) rx_drops: AtomicU64,
    pub(super) rx_rss: AtomicU64,
    pub(super) rx_checksum_passed: AtomicU64,
    pub(super) rx_checksum_failed: AtomicU64,
    pub(super) rx_checksum_unknown: AtomicU64,
    pub(super) tx_checksum: AtomicU64,
    pub(super) tx_tso: AtomicU64,
    tx_submitted: AtomicU64,
}

impl QueueStatsAtomic {
    const fn new() -> Self {
        Self {
            irq: AtomicU64::new(0),
            schedule: AtomicU64::new(0),
            missed: AtomicU64::new(0),
            poll_batches: AtomicU64::new(0),
            budget_exhaustion: AtomicU64::new(0),
            spurious: AtomicU64::new(0),
            probe_deferred: AtomicU64::new(0),
            rearm_race: AtomicU64::new(0),
            last_irq_cpu: AtomicUsize::new(usize::MAX),
            last_poll_cpu: AtomicUsize::new(usize::MAX),
            irq_to_poll_remote_wake: AtomicU64::new(0),
            rx_drops: AtomicU64::new(0),
            rx_rss: AtomicU64::new(0),
            rx_checksum_passed: AtomicU64::new(0),
            rx_checksum_failed: AtomicU64::new(0),
            rx_checksum_unknown: AtomicU64::new(0),
            tx_checksum: AtomicU64::new(0),
            tx_tso: AtomicU64::new(0),
            tx_submitted: AtomicU64::new(0),
        }
    }

    pub(super) fn record_rx_publish(&self, metadata: rd_net::RxMetadata) {
        if metadata.hash.is_some() {
            self.rx_rss.fetch_add(1, Ordering::Relaxed);
        }
        let counter = match metadata.checksum {
            rd_net::RxChecksum::Passed => &self.rx_checksum_passed,
            rd_net::RxChecksum::Failed => &self.rx_checksum_failed,
            rd_net::RxChecksum::Unknown => &self.rx_checksum_unknown,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_tx_submit(&self, options: rd_net::TxSubmitOptions) {
        self.tx_submitted.fetch_add(1, Ordering::Relaxed);
        if options.checksum.is_some() {
            self.tx_checksum.fetch_add(1, Ordering::Relaxed);
        }
        if options.tso_mss.is_some() {
            self.tx_tso.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn snapshot(&self) -> NetQueueStats {
        let optional_cpu = |cpu| (cpu != usize::MAX).then_some(cpu);
        NetQueueStats {
            irq: self.irq.load(Ordering::Relaxed),
            schedule: self.schedule.load(Ordering::Relaxed),
            missed: self.missed.load(Ordering::Relaxed),
            poll_batches: self.poll_batches.load(Ordering::Relaxed),
            budget_exhaustion: self.budget_exhaustion.load(Ordering::Relaxed),
            spurious: self.spurious.load(Ordering::Relaxed),
            probe_deferred: self.probe_deferred.load(Ordering::Relaxed),
            rearm_race: self.rearm_race.load(Ordering::Relaxed),
            last_irq_cpu: optional_cpu(self.last_irq_cpu.load(Ordering::Acquire)),
            last_poll_cpu: optional_cpu(self.last_poll_cpu.load(Ordering::Acquire)),
            irq_to_poll_remote_wake: self.irq_to_poll_remote_wake.load(Ordering::Relaxed),
            rx_drops: self.rx_drops.load(Ordering::Relaxed),
            rx_rss: self.rx_rss.load(Ordering::Relaxed),
            rx_checksum_passed: self.rx_checksum_passed.load(Ordering::Relaxed),
            rx_checksum_failed: self.rx_checksum_failed.load(Ordering::Relaxed),
            rx_checksum_unknown: self.rx_checksum_unknown.load(Ordering::Relaxed),
            tx_checksum: self.tx_checksum.load(Ordering::Relaxed),
            tx_tso: self.tx_tso.load(Ordering::Relaxed),
            tx_submitted: self.tx_submitted.load(Ordering::Relaxed),
        }
    }
}

/// Shared atomic state for one poll group.
pub(super) struct PollGroupState {
    pub(super) identity: NetQueueIdentity,
    pub(super) rx_checksum: Option<bool>,
    pub(super) tx_features: Option<rd_net::TxChecksumCapabilities>,
    pub(super) state: AtomicU8,
    #[cfg(feature = "irq-test")]
    pub(super) probe: super::irq_probe::Observation,
    startup_absent: AtomicBool,
    protocol_owner: AtomicUsize,
    notify: Arc<QueueNotification>,
    pub(super) stats: QueueStatsAtomic,
    /// RX drops not yet folded into the interface counter.  The device layer
    /// drains this increment while `stats.rx_drops` keeps the cumulative value.
    rx_drops_pending: AtomicU64,
}

impl PollGroupState {
    pub(super) fn new(
        identity: NetQueueIdentity,
        notify: Arc<QueueNotification>,
        rx_checksum: Option<bool>,
        tx_features: Option<rd_net::TxChecksumCapabilities>,
    ) -> Self {
        Self {
            state: AtomicU8::new(STATE_STARTING),
            #[cfg(feature = "irq-test")]
            probe: Default::default(),
            startup_absent: AtomicBool::new(false),
            protocol_owner: AtomicUsize::new(0),
            identity,
            rx_checksum,
            tx_features,
            notify,
            stats: QueueStatsAtomic::new(),
            rx_drops_pending: AtomicU64::new(0),
        }
    }

    pub(super) fn bind_protocol_owner(&self, owner: usize) {
        // Registration of the service also requests a poll, including any
        // frames delivered to the initial owner before publication.
        self.protocol_owner.store(owner, Ordering::Release);
    }

    pub(super) fn request_protocol(&self) {
        crate::namespace::schedule(self.protocol_owner.load(Ordering::Acquire));
    }

    pub(super) fn mark_startup_absent(&self) {
        // The owner publishes this only after startup cancellation or shutdown has proved
        // that the unpublished group can be released. The builder's acquire
        // load precedes IRQ synchronization and removal of protocol endpoints.
        self.startup_absent.store(true, Ordering::Release);
    }

    pub(super) fn startup_absent(&self) -> bool {
        self.startup_absent.load(Ordering::Acquire)
    }

    pub(super) fn record_rx_drop(&self) {
        // Statistics only; packet ownership is published through the queues.
        // The cumulative value stays with the group while the pending
        // increment is what the device layer folds into the interface counter.
        self.stats.rx_drops.fetch_add(1, Ordering::Relaxed);
        self.rx_drops_pending.fetch_add(1, Ordering::Relaxed);
    }

    /// Takes the RX drops observed since the previous call.  The cumulative
    /// value reported by `stats.rx_drops` is left untouched.
    pub(super) fn take_pending_rx_drops(&self) -> u64 {
        self.rx_drops_pending.swap(0, Ordering::Relaxed)
    }

    /// Publish the owner before the first hardware arm. An IRQ that wins
    /// the subsequent enable/recheck race must leave the owner scheduled.
    pub(super) fn activate(&self) -> Result<(), rd_net::NetError> {
        self.state
            .compare_exchange(
                STATE_STARTING,
                STATE_IDLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| rd_net::NetError::IrqUnavailable)
    }

    pub(super) fn schedule_irq(&self, snapshot: Option<rd_net::NetIrqSnapshot>) {
        if snapshot.is_none() {
            self.stats.probe_deferred.fetch_add(1, Ordering::Relaxed);
        }
        let cpu = ax_percpu::this_cpu_id();
        self.stats.irq.fetch_add(1, Ordering::Relaxed);
        self.stats.last_irq_cpu.store(cpu, Ordering::Release);
        if self.startup_absent() {
            return;
        }
        if cpu != self.identity.owner_cpu {
            self.stats
                .irq_to_poll_remote_wake
                .fetch_add(1, Ordering::Relaxed);
            self.disable();
            return;
        }
        if self.state.load(Ordering::Acquire) == STATE_STARTING {
            // The startup state machine owns the source until activation.
            self.notify.notify();
        } else if self.publish_schedule() {
            #[cfg(feature = "irq-test")]
            if snapshot.is_some_and(|work| work.contains(rd_net::NetIrqSnapshot::RX)) {
                self.probe.scheduled_rx();
            }
            self.notify.notify();
        }
    }

    pub(super) fn wait_startup_irq(&self, waiter: &ax_task::sync::irq::IrqWorkerWaiter) {
        self.notify.wait(waiter);
    }

    pub(super) fn wait_startup_deadline(
        &self,
        waiter: &ax_task::sync::irq::IrqWorkerWaiter,
        deadline_nanos: u64,
    ) {
        let now = ax_time::monotonic_time_nanos();
        if deadline_nanos > now {
            let duration = core::time::Duration::from_nanos(deadline_nanos - now);
            self.notify.wait_timeout(waiter, duration);
        }
    }

    pub(super) fn schedule_task(&self) {
        self.publish_schedule();
        // A task-side publication can be what releases a queue executor that
        // stopped on RX/TX ring backpressure. In that case the state is
        // POLLING|MISSED rather than a fresh IDLE->SCHEDULED transition, but
        // the sleeping owner still needs a precise wakeup.
        if !self.is_disabled() {
            self.notify.notify();
        }
    }

    fn publish_schedule(&self) -> bool {
        loop {
            let old = self.state.load(Ordering::Acquire);
            match old & STATE_MASK {
                STATE_DISABLED | STATE_STARTING => return false,
                STATE_IDLE => {
                    if self
                        .state
                        .compare_exchange(old, STATE_SCHEDULED, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        self.stats.schedule.fetch_add(1, Ordering::Relaxed);
                        return true;
                    }
                }
                STATE_SCHEDULED | STATE_POLLING => {
                    if old & STATE_MISSED != 0 {
                        return false;
                    }
                    if self
                        .state
                        .compare_exchange(
                            old,
                            old | STATE_MISSED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        self.stats.missed.fetch_add(1, Ordering::Relaxed);
                        return false;
                    }
                }
                _ => return false,
            }
        }
    }

    pub(super) fn claim(&self) -> bool {
        let current_cpu = ax_percpu::this_cpu_id();
        if current_cpu != self.identity.owner_cpu {
            self.disable();
            return false;
        }
        loop {
            let old = self.state.load(Ordering::Acquire);
            let claimable = (old & STATE_MASK == STATE_SCHEDULED)
                || (old & STATE_MASK == STATE_POLLING && old & STATE_MISSED != 0);
            if !claimable {
                return false;
            }
            if self
                .state
                .compare_exchange(old, STATE_POLLING, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.stats
                    .last_poll_cpu
                    .store(current_cpu, Ordering::Release);
                self.stats.poll_batches.fetch_add(1, Ordering::Relaxed);
                #[cfg(feature = "irq-test")]
                self.probe.claimed();
                return true;
            }
        }
    }

    pub(super) fn finish_more(&self) {
        loop {
            let old = self.state.load(Ordering::Acquire);
            if old & STATE_MASK != STATE_POLLING {
                return;
            }
            if self
                .state
                .compare_exchange(old, STATE_SCHEDULED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }

    pub(super) fn begin_rearm(&self) -> bool {
        loop {
            let old = self.state.load(Ordering::Acquire);
            if old & STATE_MASK != STATE_POLLING {
                return false;
            }
            if old & STATE_MISSED != 0 {
                if self
                    .state
                    .compare_exchange(old, STATE_SCHEDULED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    // An IRQ arrived while the round was polling: the group
                    // goes straight back to scheduled and the hardware rearm
                    // is skipped.  This is the only place the race outcome is
                    // observable, so the event is reported from the
                    // transition itself.
                    QUEUE_REARM.report(|| QueueRearmReport {
                        identity: self.identity,
                        outcome: QueueRearmOutcome::Race,
                    });
                    return false;
                }
                continue;
            }
            if self
                .state
                .compare_exchange(old, STATE_IDLE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }

    pub(super) fn disable(&self) {
        self.state.store(STATE_DISABLED, Ordering::Release);
        self.notify.notify();
    }

    pub(super) fn is_disabled(&self) -> bool {
        self.state.load(Ordering::Acquire) & STATE_MASK == STATE_DISABLED
    }
}
