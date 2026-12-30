//! Typed network trace events shared by queue and protocol executors.
//!
//! The OS installs one permanent consumer per event and mirrors the active
//! tracepoint state here. Disabled events skip report construction. A consumer
//! racing with disable must still check its own tracepoint state.

use core::sync::atomic::{AtomicBool, Ordering};

use ax_lazyinit::OnceLock;

use crate::NetQueueIdentity;

/// Result of one queue executor poll round.
///
/// The discriminants are the reported codes and are part of the event
/// contract: they must not be reordered.  The assertion below pins them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum QueuePollOutcome {
    /// The round found no further work.
    Idle    = 0,
    /// Work remains: a budget was exhausted or retryable RX work is pending.
    More    = 1,
    /// The round stopped because an SPSC ring could not accept a produced
    /// token.
    Blocked = 2,
    /// The round failed; the group is disabled.
    Failed  = 3,
}

const _: () = assert!(
    QueuePollOutcome::Idle as u32 == 0
        && QueuePollOutcome::More as u32 == 1
        && QueuePollOutcome::Blocked as u32 == 2
        && QueuePollOutcome::Failed as u32 == 3,
    "the reported outcome codes are part of the event contract"
);

/// One completed queue executor poll round.
///
/// The identity is the one fixed when the group was built, so `owner_cpu` is
/// the group's owner rather than a CPU sampled at report time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueuePollReport {
    /// Identity of the queue group that completed this poll round.
    pub identity: NetQueueIdentity,
    /// CPU work budget handed to this poll call.  It is the round's remaining
    /// budget, so it shrinks as the round serves earlier groups.
    pub budget: usize,
    /// Executor work units completed by this call.  A unit is one completed
    /// TX reclaim, TX submit, RX recycle, RX refill or RX reclaim; it is not a
    /// frame count.
    pub work_units: usize,
    /// Classification of how the poll round ended.
    pub outcome: QueuePollOutcome,
}

/// How a queue rearm ended, when it did not end in the plain idle case.
///
/// The discriminants are the reported codes and are part of the event
/// contract: they must not be reordered.  The assertion below pins them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum QueueRearmOutcome {
    /// An IRQ arrived while the round was polling, so rearm was skipped and
    /// the group was rescheduled.
    Race        = 0,
    /// Rearm found work already pending; the group is rescheduled.  This is
    /// the reported form of the group's `rearm_race` counter.
    WorkPending = 1,
    /// The device asked for a deferred retry instead of accepting rearm.
    RetryAt     = 2,
    /// Rearm failed; the group is disabled.
    Failed      = 3,
}

const _: () = assert!(
    QueueRearmOutcome::Race as u32 == 0
        && QueueRearmOutcome::WorkPending as u32 == 1
        && QueueRearmOutcome::RetryAt as u32 == 2
        && QueueRearmOutcome::Failed as u32 == 3,
    "the reported rearm codes are part of the event contract"
);

/// One queue rearm that did not end in the plain idle case.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueueRearmReport {
    /// Identity of the queue group whose rearm produced this event.
    pub identity: NetQueueIdentity,
    /// Non-idle outcome of the rearm attempt.
    pub outcome: QueueRearmOutcome,
}

/// Where the queue executor could not proceed because the device asked to
/// wait for a hardware event.
///
/// The discriminants are the reported codes and are part of the event
/// contract: they must not be reordered.  The assertion below pins them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum QueueBackpressureStage {
    /// A frame was retained because the driver would not accept it yet.
    TxSubmit = 0,
    /// A replacement completion was retained because the device would not
    /// accept it yet.
    RxRefill = 1,
}

const _: () = assert!(
    QueueBackpressureStage::TxSubmit as u32 == 0 && QueueBackpressureStage::RxRefill as u32 == 1,
    "the reported backpressure stages are part of the event contract"
);

/// The retryable device outcomes a backpressure report can carry.
///
/// The discriminants are the reported codes and are part of the event
/// contract: they must not be reordered.  The assertion below pins them.
/// Not every reason is reachable from every stage: a link-down during RX
/// refill fails the round instead of retaining the replacement, so
/// [`QueueBackpressureStage::RxRefill`] only ever reports `Retry`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum QueueBackpressureReason {
    /// The device asked to be retried later.
    Retry    = 0,
    /// The device reported the link down; the frame stays retained.
    LinkDown = 1,
}

const _: () = assert!(
    QueueBackpressureReason::Retry as u32 == 0 && QueueBackpressureReason::LinkDown as u32 == 1,
    "the reported backpressure reasons are part of the event contract"
);

/// One retryable refusal to proceed, reported once per occurrence.
///
/// `reason` is the classified device outcome, not an accumulated cause code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueueBackpressureReport {
    /// Identity of the queue group that encountered backpressure.
    pub identity: NetQueueIdentity,
    /// Queue stage whose work was retained for retry.
    pub stage: QueueBackpressureStage,
    /// Device outcome that caused the stage to retain work.
    pub reason: QueueBackpressureReason,
}

/// One frame accepted by the device.
///
/// Acceptance is not transmission: the driver took ownership of the frame,
/// and neither a completion nor a hardware send is implied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxSubmitReport {
    /// Identity of the queue group that accepted the frame.
    pub identity: NetQueueIdentity,
    /// Checksum operation accepted by the queue, if requested.
    pub checksum: Option<rd_net::TxChecksumOffload>,
    /// Segment size of an accepted TCP segmentation request.
    pub tso_mss: Option<u16>,
    /// Frame length in bytes, as handed to the driver.
    pub len: usize,
}

/// One received frame published to the protocol-side ring.
///
/// Publication means the protocol side can now observe the frame; a failed
/// push keeps the frame on the executor side and is not reported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RxPublishReport {
    /// Advisory descriptor status for this publication.
    pub metadata: rd_net::RxMetadata,
    /// Identity of the queue group that published the frame.
    pub identity: NetQueueIdentity,
    /// Frame length in bytes.
    pub len: usize,
}

/// Why the protocol executor's poll budget asked it to give up the CPU.
///
/// The discriminants are the reported codes and are part of the event
/// contract: they must not be reordered.  The assertion below pins them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum ProtoYieldReason {
    /// The poll-count limit was reached.
    PollCount = 0,
    /// The elapsed-time limit was reached.
    Deadline  = 1,
    /// Both limits were reached at the same check.
    Both      = 2,
}

const _: () = assert!(
    ProtoYieldReason::PollCount as u32 == 0
        && ProtoYieldReason::Deadline as u32 == 1
        && ProtoYieldReason::Both as u32 == 2,
    "the reported yield reasons are part of the event contract"
);

/// One protocol executor yield.
///
/// The yield is a transition of the executor's own scheduling loop, not a
/// protocol poll round: the executor releases CPU ownership because its budget
/// asked for it, and it yields again on the next budget exhaustion whether or
/// not the previous work finished.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProtoYieldReport {
    /// CPU the protocol executor runs on.  The executor is pinned to the
    /// protocol owner CPU, so this is its fixed owner rather than a CPU
    /// sampled at report time.
    pub owner_cpu: usize,
    /// Budget limit that requested the yield.
    pub reason: ProtoYieldReason,
    /// Whether protocol work was still pending when the budget asked for the
    /// yield.
    pub work_pending: bool,
}

/// A process-wide, independently enabled event with one fixed callback.
pub struct Event<T> {
    observer: OnceLock<fn(T)>,
    enabled: AtomicBool,
}

impl<T> Event<T> {
    const fn new() -> Self {
        Self {
            observer: OnceLock::new(),
            enabled: AtomicBool::new(false),
        }
    }

    /// Installs the OS consumer during setup. Replacing it would race emitters.
    ///
    /// # Panics
    ///
    /// Panics if a different function was already installed.
    pub fn install(&'static self, observer: fn(T)) {
        let installed = *self.observer.call_once(|| observer);
        assert!(
            core::ptr::fn_addr_eq(installed, observer),
            "network event already has a consumer"
        );
    }

    /// Mirrors the OS tracepoint's current subscription state.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    #[inline]
    pub(crate) fn report(&self, build: impl FnOnce() -> T) {
        if self.enabled.load(Ordering::Acquire)
            && let Some(observer) = self.observer.get()
        {
            observer(build());
        }
    }
}

/// Completed queue poll rounds.
pub static QUEUE_POLL: Event<QueuePollReport> = Event::new();
/// Queue interrupt rearm decisions.
pub static QUEUE_REARM: Event<QueueRearmReport> = Event::new();
/// Queue admission and completion pressure.
pub static QUEUE_BACKPRESSURE: Event<QueueBackpressureReport> = Event::new();
/// Accepted transmissions.
pub static TX_SUBMIT: Event<TxSubmitReport> = Event::new();
/// Frames handed to the protocol executor.
pub static RX_PUBLISH: Event<RxPublishReport> = Event::new();
/// Protocol executor budget exhaustion.
pub static PROTO_YIELD: Event<ProtoYieldReport> = Event::new();
