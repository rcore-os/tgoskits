//! Bounded single-producer, single-consumer byte streams with a trigger level.
//!
//! A [`StreamBuffer`] owns a fixed byte ring and one close flag per direction.
//! It publishes exactly one [`StreamProducer`] and one [`StreamConsumer`];
//! neither endpoint can be cloned into a same-direction concurrent capability,
//! and every endpoint operation takes `&mut self`.
//!
//! Synchronization model:
//!
//! - One [`RawSpinLock`] serializes capacity checks, wrap-crossing copies,
//!   commits, and peer-close arbitration into a single decision point. Task
//!   context holds it with IRQs saved so a same-CPU hard IRQ never observes a
//!   half-committed stream; the hard-IRQ path takes it with one
//!   `try_lock_irqsave()` attempt and reports [`IrqSendOutcome::Busy`] on
//!   contention instead of spinning.
//! - Notification always happens outside that lock. Producers ring the
//!   consumer doorbell ([`IrqWaitCell`], hard-IRQ safe) when a commit reaches
//!   the trigger level and when the producer direction closes. The consumer
//!   notifies the producer wait queue (task context only) after freeing space
//!   and when the consumer direction closes.
//!
//! Receive semantics: a receive that enters on a non-empty buffer reads
//! immediately, even below the trigger level. Only an empty read enters the
//! trigger wait; there the trigger level gates completion, unrelated wakes
//! neither consume below-trigger bytes nor extend the wait, and deadline
//! expiry rechecks and returns whatever is visible.
//!
//! Cost notes: creation stores `capacity` initialized bytes and the ring
//! storage never grows afterwards; one send or receive copies at most two ring
//! segments, so its critical section grows with the requested byte count; a
//! full buffer accepts nothing and a contended hard-IRQ send accepts nothing.
//! The hard-IRQ send path never allocates; a task-context wait lazily
//! allocates its fixed wait registration on first use, then reuses it across
//! rechecks by parking directly on the scheduler without building a task
//! wait queue.
//!
//! [`RawSpinLock`]: crate::sync::RawSpinLock

use alloc::{boxed::Box, sync::Arc, vec::Vec};
#[cfg(feature = "fault-injection")]
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use core::{cell::OnceCell, time::Duration};

#[cfg(feature = "fault-injection")]
use crate::sync::spin::RawSpinLockIrqSaveGuard;
use crate::{
    runtime::task_runtime,
    sync::{
        WaitQueue,
        irq::{IrqNotifyResult, IrqWaitCell, IrqWorkerWaiter},
        spin::RawSpinLock,
    },
    thread::{
        TaskError, ThreadId,
        current::{current_thread_handle, validate_blocking_context},
    },
    time::MonotonicDeadline,
};

/// Upper bound on the sleep between two task-context state rechecks of a
/// waiting receive.
///
/// A cross-CPU direct wake can fail transiently and the producer may publish
/// no further interrupt, so a wake alone cannot be the only completion
/// transport. Every receive park arms the earlier of the next recheck point
/// and the caller's original deadline; the normal direct-wake path never
/// waits for the recheck timer and the original deadline is never extended.
const RECEIVE_RECHECK_INTERVAL: Duration = Duration::from_millis(10);

/// Reasons a stream buffer can refuse construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum StreamBufferError {
    /// The requested capacity is zero.
    #[error("stream buffer capacity must be greater than zero")]
    ZeroCapacity,
    /// The trigger level is outside `1..=capacity`.
    #[error("stream buffer trigger level {trigger_level} is outside 1..={capacity}")]
    InvalidTriggerLevel {
        /// Capacity the instance would have had.
        capacity: usize,
        /// Requested trigger level.
        trigger_level: usize,
    },
    /// The fixed byte storage could not be allocated in task context.
    #[error("stream buffer byte storage allocation failed")]
    NoMemory,
}

/// Reasons a task-context send can complete without accepting every byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum StreamSendError {
    /// No free byte was available and the consumer endpoint is still open.
    #[error("stream buffer has no free byte and the consumer is still open")]
    NoSpace,
    /// The deadline expired before any byte could be accepted.
    #[error("stream buffer send timed out without progress")]
    Timeout,
    /// The consumer endpoint is closed, so no new byte can be accepted.
    #[error("stream buffer consumer endpoint is closed")]
    Closed,
    /// The scheduler rejected the caller's context or park transaction.
    #[error(transparent)]
    Task(#[from] TaskError),
}

/// Reasons a receive can complete without returning a byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum StreamRecvError {
    /// The buffer is empty and the producer endpoint is still open.
    #[error("stream buffer has no visible byte and the producer is still open")]
    NoData,
    /// The deadline expired with no visible byte.
    #[error("stream buffer receive timed out without progress")]
    Timeout,
    /// The producer endpoint is closed and every committed byte was consumed.
    #[error("stream buffer producer endpoint is closed and drained")]
    Closed,
    /// The scheduler rejected the caller's context or park transaction.
    ///
    /// [`TaskError::InvalidConfiguration`] additionally reports a blocking
    /// receive attempted from a task other than the bound consumer task.
    #[error(transparent)]
    Task(#[from] TaskError),
}

/// Result of one bounded hard-IRQ send attempt.
///
/// Every outcome except [`Sent`](Self::Sent) accepts no input byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqSendOutcome {
    /// This many bytes were committed, possibly a prefix of the input.
    Sent(usize),
    /// The buffer state was locked by another context.
    ///
    /// The single `try_lock_irqsave()` attempt failed, so this result is
    /// distinct from a full buffer. The caller decides whether to retry or
    /// drop the bytes; the IRQ path never spins on the lock.
    Busy,
    /// No byte of free space was available and the consumer is still open.
    Full,
    /// The consumer endpoint is closed, so no new byte can be accepted.
    Closed,
}

/// A bounded single-producer, single-consumer byte stream.
///
/// # Examples
///
/// ```ignore
/// let stream = StreamBuffer::new(1024, 16)?;
/// let (mut producer, mut consumer) = stream.into_endpoints();
/// producer.send_timeout(b"hello", Duration::from_millis(50))?;
/// let mut out = [0u8; 8];
/// let n = consumer.recv_timeout(&mut out, Duration::from_millis(50))?;
/// ```
///
/// # Creation
///
/// [`new`](Self::new) fixes the byte capacity and the trigger level, and
/// performs every fallible storage step in task context. Invalid requests are
/// rejected without publishing endpoints:
///
/// - [`StreamBufferError::ZeroCapacity`] for a zero capacity;
/// - [`StreamBufferError::InvalidTriggerLevel`] for a trigger level outside
///   `1..=capacity`;
/// - [`StreamBufferError::NoMemory`] when the byte storage cannot be
///   allocated.
pub struct StreamBuffer {
    core: Arc<StreamCore>,
}

impl StreamBuffer {
    /// Creates a stream with `capacity` usable bytes and `trigger_level`.
    ///
    /// The capacity never grows after creation. The trigger level only gates
    /// receives that had to wait; see the module docs for the full receive
    /// contract.
    pub fn new(capacity: usize, trigger_level: usize) -> Result<Self, StreamBufferError> {
        if capacity == 0 {
            return Err(StreamBufferError::ZeroCapacity);
        }
        if trigger_level == 0 || trigger_level > capacity {
            return Err(StreamBufferError::InvalidTriggerLevel {
                capacity,
                trigger_level,
            });
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(capacity)
            .map_err(|_| StreamBufferError::NoMemory)?;
        bytes.resize(capacity, 0u8);
        Ok(Self {
            core: Arc::new(StreamCore::new(bytes.into_boxed_slice(), trigger_level)),
        })
    }

    /// Publishes the unique producer and consumer endpoints.
    ///
    /// This consumes the instance, so exactly one endpoint per direction ever
    /// exists.
    pub fn into_endpoints(self) -> (StreamProducer, StreamConsumer) {
        let core = self.core;
        (
            StreamProducer {
                core: Arc::clone(&core),
            },
            StreamConsumer {
                core,
                waiter: OnceCell::new(),
            },
        )
    }

    /// Returns the fault-injection probe for regression tests.
    #[cfg(feature = "fault-injection")]
    pub fn probe(&self) -> StreamBufferProbe {
        StreamBufferProbe {
            core: Arc::clone(&self.core),
        }
    }
}

/// The unique producer endpoint of one stream buffer.
///
/// All operations run in ordinary task context; a hard-IRQ producer uses the
/// pre-bound [`StreamIrqProducer`] instead. Operations take `&mut self`, so
/// one endpoint can never provide concurrent same-direction access. Dropping
/// the endpoint, explicitly closing it, or converting it into an
/// [`StreamIrqProducer`] and dropping that closes the producer direction
/// exactly once; already-committed bytes stay readable.
pub struct StreamProducer {
    core: Arc<StreamCore>,
}

impl StreamProducer {
    /// Accepts the longest prefix of `bytes` that fits without waiting.
    ///
    /// Returns the number of accepted bytes. Empty input completes zero bytes
    /// without notification or state change.
    ///
    /// # Errors
    ///
    /// - [`StreamSendError::NoSpace`] when no byte fits and the consumer is
    ///   still open;
    /// - [`StreamSendError::Closed`] when the consumer endpoint is closed.
    pub fn try_send(&mut self, bytes: &[u8]) -> Result<usize, StreamSendError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let (accepted, crossed) = {
            let mut state = self.core.state.lock_irqsave();
            if state.consumer_closed {
                return Err(StreamSendError::Closed);
            }
            state.commit_send(bytes)
        };
        if accepted == 0 {
            return Err(StreamSendError::NoSpace);
        }
        self.core.ring_data_doorbell_on_crossing(crossed);
        Ok(accepted)
    }

    /// Waits until the request can be accepted, the consumer closes, or
    /// `timeout` elapses.
    ///
    /// The wait succeeds once the free space can hold `min(bytes.len(),
    /// capacity)` bytes: a request larger than the capacity never waits for
    /// more than the capacity and is then accepted as its leading prefix. The
    /// relative timeout is converted to one absolute deadline at entry, and
    /// every retry reuses that deadline, so unrelated wakes cannot extend the
    /// wait. On expiry the largest prefix that currently fits is still
    /// accepted. Empty input completes zero bytes without notification or
    /// state change.
    ///
    /// # Errors
    ///
    /// - [`StreamSendError::Timeout`] when the deadline expired with no free
    ///   byte and the consumer is still open;
    /// - [`StreamSendError::Closed`] when the consumer endpoint is closed and
    ///   no new byte can be accepted;
    /// - [`StreamSendError::Task`] when the caller cannot block.
    pub fn send_timeout(
        &mut self,
        bytes: &[u8],
        timeout: Duration,
    ) -> Result<usize, StreamSendError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        // Same blocking-context gate as `Semaphore::acquire`: a hard-IRQ or
        // otherwise non-blockable caller gets a typed error instead of a park
        // invariant panic deeper in the wait.
        validate_blocking_context()?;
        let deadline = task_runtime::monotonic_now().deadline_after(timeout);
        let needed = bytes.len().min(self.core.capacity());
        loop {
            {
                let mut state = self.core.state.lock_irqsave();
                if state.consumer_closed {
                    return Err(StreamSendError::Closed);
                }
                if state.free() >= needed {
                    let (accepted, crossed) = state.commit_send(bytes);
                    drop(state);
                    self.core.ring_data_doorbell_on_crossing(crossed);
                    return Ok(accepted);
                }
                if task_runtime::monotonic_now().reached(deadline) {
                    // Deadline expiry still accepts the writable prefix; only
                    // zero progress with an open consumer reports a timeout.
                    let (accepted, crossed) = state.commit_send(bytes);
                    drop(state);
                    if accepted == 0 {
                        return Err(StreamSendError::Timeout);
                    }
                    self.core.ring_data_doorbell_on_crossing(crossed);
                    return Ok(accepted);
                }
            }
            self.core.space_ready.wait_until_deadline(deadline, || {
                let state = self.core.state.lock_irqsave();
                state.consumer_closed || state.free() >= needed
            });
        }
    }

    /// Closes the producer direction, consuming the endpoint.
    ///
    /// Already-committed bytes remain readable, including any tail below the
    /// trigger level.
    pub fn close(self) {}

    /// Converts this task-context producer into the unique hard-IRQ send
    /// capability, consuming the task-context endpoint.
    pub fn into_irq_producer(self) -> StreamIrqProducer {
        StreamIrqProducer { producer: self }
    }
}

impl Drop for StreamProducer {
    /// # Panics
    ///
    /// Panics in hard IRQ context. Endpoint ownership and reclamation are
    /// task-context-only; a hard-IRQ callback may only borrow the endpoint.
    fn drop(&mut self) {
        assert!(
            !task_runtime::in_hard_irq(),
            "stream endpoints are destroyed in task context; hard-IRQ callbacks must only borrow \
             them"
        );
        self.core.close_producer_direction();
    }
}

/// The unique consumer endpoint of one stream buffer.
///
/// All operations run in ordinary task context. Blocking receives bind to the
/// first caller's scheduler task: later blocking receives from any other task
/// fail with [`TaskError::InvalidConfiguration`], and a bound receive never
/// migrates. Dropping the endpoint or explicitly closing it closes the
/// consumer direction exactly once, which rejects every later send.
pub struct StreamConsumer {
    core: Arc<StreamCore>,
    waiter: OnceCell<ConsumerWaiter>,
}

impl StreamConsumer {
    /// Reads the currently visible bytes without waiting.
    ///
    /// Returns the number of copied bytes, which is the smaller of `out.len()`
    /// and the visible count, even below the trigger level. Empty output
    /// completes zero bytes without notification or state change.
    ///
    /// # Errors
    ///
    /// - [`StreamRecvError::NoData`] when nothing is visible and the producer
    ///   is still open;
    /// - [`StreamRecvError::Closed`] when the producer endpoint is closed and
    ///   every committed byte was consumed.
    pub fn try_recv(&mut self, out: &mut [u8]) -> Result<usize, StreamRecvError> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut state = self.core.state.lock_irqsave();
        if state.available() == 0 {
            let producer_closed = state.producer_closed;
            drop(state);
            return Err(if producer_closed {
                StreamRecvError::Closed
            } else {
                StreamRecvError::NoData
            });
        }
        let accepted = state.consume(out);
        drop(state);
        self.core.ring_space_doorbell();
        Ok(accepted)
    }

    /// Reads up to `out.len()` bytes, waiting when the buffer enters empty.
    ///
    /// A receive that finds bytes at entry copies them immediately, even below
    /// the trigger level. Only an empty read waits, and then completes when
    /// the trigger level is reached, the producer closes, or the relative
    /// timeout (converted to one absolute deadline at entry) expires.
    /// Unrelated wakes neither consume below-trigger bytes nor extend the
    /// wait. At the deadline the visible bytes are returned even below the
    /// trigger level. Empty output completes zero bytes without notification
    /// or state change.
    ///
    /// # Errors
    ///
    /// - [`StreamRecvError::Timeout`] when the deadline expired with nothing
    ///   visible and the producer is still open;
    /// - [`StreamRecvError::Closed`] when the producer endpoint is closed and
    ///   every committed byte was consumed;
    /// - [`StreamRecvError::Task`] when the caller cannot block or is not the
    ///   bound consumer task.
    pub fn recv_timeout(
        &mut self,
        out: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, StreamRecvError> {
        if out.is_empty() {
            return Ok(0);
        }
        // Same blocking-context gate as `Semaphore::acquire`: a hard-IRQ or
        // otherwise non-blockable caller gets a typed error instead of a park
        // invariant panic deeper in the wait.
        validate_blocking_context()?;
        let deadline = task_runtime::monotonic_now().deadline_after(timeout);
        {
            let mut state = self.core.state.lock_irqsave();
            if state.available() > 0 {
                let accepted = state.consume(out);
                drop(state);
                self.core.ring_space_doorbell();
                return Ok(accepted);
            }
            if state.producer_closed {
                return Err(StreamRecvError::Closed);
            }
            // The deadline decision shares this lock hold with the empty and
            // close checks: a publication or close landing after it is simply
            // later than the deadline, while one already committed is visible
            // here and must never be misreported as a timeout.
            if task_runtime::monotonic_now().reached(deadline) {
                return Err(StreamRecvError::Timeout);
            }
        }
        let waiter = self.waiter_for_current()?;
        loop {
            #[cfg(feature = "fault-injection")]
            self.core.probe.publish_window_gate();
            // Park no later than the next bounded recheck point so a lost
            // cross-CPU direct wake cannot hide committed bytes; the caller's
            // deadline is never extended. The wait parks directly on the
            // scheduler and allocates no waiter storage per recheck.
            let park_deadline = self.core.receive_park_deadline(deadline);
            waiter
                .irq
                .wait_until_deadline(&self.core.data_ready, park_deadline)?;

            let mut state = self.core.state.lock_irqsave();
            let available = state.available();
            let producer_closed = state.producer_closed;
            let deadline_reached = task_runtime::monotonic_now().reached(deadline);
            if available > 0
                && (available >= state.trigger_level || producer_closed || deadline_reached)
            {
                let accepted = state.consume(out);
                drop(state);
                self.core.ring_space_doorbell();
                return Ok(accepted);
            }
            if available == 0 && (producer_closed || deadline_reached) {
                return Err(if producer_closed {
                    StreamRecvError::Closed
                } else {
                    StreamRecvError::Timeout
                });
            }
            // An unrelated wake or a below-trigger publication keeps this
            // receive waiting without consuming anything.
        }
    }

    /// Closes the consumer direction, consuming the endpoint.
    ///
    /// A blocked producer observes the close and cannot commit new bytes.
    pub fn close(self) {}

    fn waiter_for_current(&self) -> Result<&ConsumerWaiter, TaskError> {
        let current = current_thread_handle()?;
        let waiter = self.waiter.get_or_init(|| ConsumerWaiter {
            owner: current.id(),
            irq: IrqWorkerWaiter::new(current.wake_handle()),
        });
        if waiter.owner != current.id() {
            return Err(TaskError::InvalidConfiguration);
        }
        Ok(waiter)
    }
}

impl Drop for StreamConsumer {
    /// # Panics
    ///
    /// Panics in hard IRQ context. Endpoint ownership and reclamation are
    /// task-context-only; a hard-IRQ callback may only borrow the endpoint.
    fn drop(&mut self) {
        assert!(
            !task_runtime::in_hard_irq(),
            "stream endpoints are destroyed in task context; hard-IRQ callbacks must only borrow \
             them"
        );
        // Keep the wait registration alive until any in-flight hard-IRQ
        // notifier has released its cell-owned reference, so the node's final
        // free always happens in task context.
        if let Some(waiter) = self.waiter.take() {
            waiter.irq.retire_with_observer(|| {
                #[cfg(feature = "fault-injection")]
                self.core
                    .probe
                    .consumer_retire_waited
                    .store(true, Ordering::Release);
            });
            #[cfg(feature = "fault-injection")]
            self.core
                .probe
                .consumer_retire_finished
                .store(true, Ordering::Release);
        }
        self.core.close_consumer_direction();
    }
}

/// The unique hard-IRQ send capability of one stream buffer.
///
/// Created by [`StreamProducer::into_irq_producer`] in task context, which is
/// also where it must finally be reclaimed. A hard callback only borrows this
/// endpoint mutably for the duration of one invocation; it must not move the
/// endpoint out of its capture and destroy it there. Dropping it closes the
/// producer direction and panics in hard IRQ context, so ownership and
/// reclamation cannot leave task context.
pub struct StreamIrqProducer {
    producer: StreamProducer,
}

impl StreamIrqProducer {
    /// Commits one bounded non-blocking send from hard-IRQ context.
    ///
    /// This takes exactly one `try_lock_irqsave()` attempt, never sleeps,
    /// spins on the lock, allocates, or releases memory. It copies at most
    /// `min(bytes.len(), free)` bytes, so a partially free buffer accepts a
    /// prefix and never overwrites unread data. Data is published before any
    /// notification; the doorbell is a recheck hint, not a byte count, and an
    /// undelivered notification never revokes committed bytes. Empty input
    /// completes zero bytes without notification or state change.
    pub fn try_send(&mut self, bytes: &[u8]) -> IrqSendOutcome {
        if bytes.is_empty() {
            return IrqSendOutcome::Sent(0);
        }
        let Some(mut state) = self.producer.core.state.try_lock_irqsave() else {
            return IrqSendOutcome::Busy;
        };
        if state.consumer_closed {
            return IrqSendOutcome::Closed;
        }
        let (accepted, crossed) = state.commit_send(bytes);
        drop(state);
        if accepted == 0 {
            return IrqSendOutcome::Full;
        }
        self.producer.core.ring_data_doorbell_on_crossing(crossed);
        IrqSendOutcome::Sent(accepted)
    }

    /// Closes the producer direction, consuming the endpoint.
    ///
    /// The source owner must deactivate the capability source and synchronize
    /// in-flight callbacks before reclaiming this endpoint.
    pub fn close(self) {}
}

struct ConsumerWaiter {
    owner: ThreadId,
    irq: IrqWorkerWaiter,
}

struct StreamCore {
    state: RawSpinLock<StreamState>,
    /// Producer-to-consumer doorbell; consumed by the bound receiver.
    data_ready: IrqWaitCell,
    /// Consumer-to-producer space notification; task context only.
    space_ready: WaitQueue,
    #[cfg(feature = "fault-injection")]
    probe: StreamProbeState,
}

impl StreamCore {
    fn new(bytes: Box<[u8]>, trigger_level: usize) -> Self {
        Self {
            state: RawSpinLock::new(StreamState {
                buf: bytes,
                head: 0,
                used: 0,
                trigger_level,
                producer_closed: false,
                consumer_closed: false,
            }),
            data_ready: IrqWaitCell::new(),
            space_ready: WaitQueue::new(),
            #[cfg(feature = "fault-injection")]
            probe: StreamProbeState::default(),
        }
    }

    fn capacity(&self) -> usize {
        self.state.lock_irqsave().capacity()
    }

    /// Returns the park deadline for a waiting receive: the earlier of the
    /// next bounded recheck point and the caller's original deadline.
    fn receive_park_deadline(&self, deadline: MonotonicDeadline) -> MonotonicDeadline {
        let recheck = task_runtime::monotonic_now().deadline_after(RECEIVE_RECHECK_INTERVAL);
        if deadline < recheck {
            return deadline;
        }
        #[cfg(feature = "fault-injection")]
        if self.probe.recheck_fallback_disabled() {
            return deadline;
        }
        recheck
    }

    fn close_producer_direction(&self) {
        let first_close = {
            let mut state = self.state.lock_irqsave();
            if state.producer_closed {
                false
            } else {
                state.producer_closed = true;
                true
            }
        };
        if first_close {
            let _result = self.ring_data_doorbell();
        }
    }

    fn close_consumer_direction(&self) {
        let first_close = {
            let mut state = self.state.lock_irqsave();
            if state.consumer_closed {
                false
            } else {
                state.consumer_closed = true;
                true
            }
        };
        if first_close {
            self.space_ready.notify_all();
        }
    }

    fn ring_data_doorbell(&self) -> IrqNotifyResult {
        self.data_ready.notify()
    }

    /// Rings the data doorbell when a commit reached the trigger level.
    ///
    /// Fault-injection builds may suppress exactly one such ring to model a
    /// published write whose direct wake was lost, and record the notify
    /// outcome so tests can observe the direct-wake path.
    fn ring_data_doorbell_on_crossing(&self, crossed: bool) {
        if !crossed {
            return;
        }
        #[cfg(feature = "fault-injection")]
        if self.probe.consume_doorbell_suppression() {
            return;
        }
        let result = self.ring_data_doorbell();
        #[cfg(feature = "fault-injection")]
        self.probe.record_data_doorbell(result);
        #[cfg(not(feature = "fault-injection"))]
        let _ = result;
    }

    fn ring_space_doorbell(&self) {
        self.space_ready.notify_one();
    }
}

/// Ring bytes and close flags under the stream's single lock.
struct StreamState {
    buf: Box<[u8]>,
    /// Read position of the oldest unconsumed byte.
    head: usize,
    /// Occupied byte count.
    used: usize,
    trigger_level: usize,
    producer_closed: bool,
    consumer_closed: bool,
}

impl StreamState {
    fn capacity(&self) -> usize {
        self.buf.len()
    }

    fn available(&self) -> usize {
        self.used
    }

    fn free(&self) -> usize {
        self.capacity() - self.used
    }

    /// Copies the longest prefix of `bytes` that fits and commits it at the
    /// write position. Returns the accepted count and whether this commit
    /// reached the trigger level from below it.
    fn commit_send(&mut self, bytes: &[u8]) -> (usize, bool) {
        let accepted = bytes.len().min(self.free());
        if accepted == 0 {
            return (0, false);
        }
        let crossed = self.used < self.trigger_level && self.used + accepted >= self.trigger_level;
        let write_start = (self.head + self.used) % self.capacity();
        let first = accepted.min(self.capacity() - write_start);
        self.buf[write_start..write_start + first].copy_from_slice(&bytes[..first]);
        self.buf[..accepted - first].copy_from_slice(&bytes[first..accepted]);
        self.used += accepted;
        (accepted, crossed)
    }

    /// Copies the oldest `min(out.len(), available)` bytes into `out` in
    /// write order, across the ring wrap if needed.
    fn consume(&mut self, out: &mut [u8]) -> usize {
        let taken = out.len().min(self.used);
        if taken == 0 {
            return 0;
        }
        let first = taken.min(self.capacity() - self.head);
        out[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
        out[first..taken].copy_from_slice(&self.buf[..taken - first]);
        self.head = (self.head + taken) % self.capacity();
        self.used -= taken;
        taken
    }
}

/// Fault-injection controls used by stream buffer regression tests.
#[cfg(feature = "fault-injection")]
#[derive(Debug, Default)]
struct StreamProbeState {
    publish_window_armed: AtomicBool,
    publish_window_reached: AtomicBool,
    publish_window_release: AtomicBool,
    suppress_doorbell: AtomicBool,
    doorbell_rings: AtomicUsize,
    last_doorbell_result: AtomicI32,
    recheck_fallback_disabled: AtomicBool,
    consumer_retire_waited: AtomicBool,
    consumer_retire_finished: AtomicBool,
}

#[cfg(feature = "fault-injection")]
impl StreamProbeState {
    /// One-shot gate between the receive's empty observation and its park
    /// registration, outside the buffer lock. Armed by tests to hold a
    /// consumer inside that window.
    fn publish_window_gate(&self) {
        if self.publish_window_armed.swap(false, Ordering::AcqRel) {
            self.publish_window_reached.store(true, Ordering::Release);
            while !self.publish_window_release.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
    }

    fn consume_doorbell_suppression(&self) -> bool {
        self.suppress_doorbell.swap(false, Ordering::AcqRel)
    }

    fn recheck_fallback_disabled(&self) -> bool {
        self.recheck_fallback_disabled.load(Ordering::Acquire)
    }

    fn record_data_doorbell(&self, result: IrqNotifyResult) {
        let encoded = match result {
            IrqNotifyResult::Notified => 1,
            IrqNotifyResult::Pending => 2,
        };
        // Publish the outcome before the count so a reader that observes the
        // count also observes its result.
        self.last_doorbell_result.store(encoded, Ordering::Release);
        self.doorbell_rings.fetch_add(1, Ordering::AcqRel);
    }
}

/// Test-only capability that can hold the buffer state lock from task context
/// and stage producer/notification interleavings.
#[cfg(feature = "fault-injection")]
pub struct StreamBufferProbe {
    core: Arc<StreamCore>,
}

#[cfg(feature = "fault-injection")]
impl StreamBufferProbe {
    /// Acquires and holds the buffer state lock exactly like a task-context
    /// writer, so a concurrent hard-IRQ send observes `Busy`.
    pub fn hold_state(&self) -> StreamStateHold<'_> {
        StreamStateHold {
            _guard: self.core.state.lock_irqsave(),
        }
    }

    /// Arms the one-shot receive publish-window gate.
    pub fn arm_publish_window_gate(&self) {
        self.core
            .probe
            .publish_window_armed
            .store(true, Ordering::Release);
    }

    /// Reports whether a receive reached the armed gate.
    pub fn publish_window_reached(&self) -> bool {
        self.core
            .probe
            .publish_window_reached
            .load(Ordering::Acquire)
    }

    /// Releases the armed gate so the receive may continue.
    pub fn release_publish_window_gate(&self) {
        self.core
            .probe
            .publish_window_release
            .store(true, Ordering::Release);
    }

    /// Makes the next producer commit that would ring the data doorbell skip
    /// it once, modeling a published write whose direct wake was lost with no
    /// further interrupt behind it.
    pub fn suppress_next_data_doorbell(&self) {
        self.core
            .probe
            .suppress_doorbell
            .store(true, Ordering::Release);
    }

    /// Disables the bounded recheck fallback of waiting receives.
    ///
    /// A waiting receive then parks only until the caller's deadline, so the
    /// direct-wake path can be isolated from the recheck fallback. Tests that
    /// verify the fallback itself must leave it enabled.
    pub fn disable_recheck_fallback(&self) {
        self.core
            .probe
            .recheck_fallback_disabled
            .store(true, Ordering::Release);
    }

    /// Reports how many data doorbells were rung for this stream.
    pub fn data_doorbell_rings(&self) -> usize {
        self.core.probe.doorbell_rings.load(Ordering::Acquire)
    }

    /// Arms the notifier-release gate of the data doorbell.
    ///
    /// See [`crate::sync::irq::IrqWaitCell::arm_notify_release_gate_for_test`].
    pub fn arm_notify_release_gate(&self) {
        self.core.data_ready.arm_notify_release_gate_for_test();
    }

    /// Reports whether a notifier reached the armed release gate.
    pub fn notify_release_gate_reached(&self) -> bool {
        self.core.data_ready.notify_release_gate_reached_for_test()
    }

    /// Releases the armed notifier-release gate.
    pub fn release_notify_gate(&self) {
        self.core.data_ready.release_notify_gate_for_test();
    }

    /// Reports whether a consumer teardown observed an outstanding notifier
    /// reference inside its retire wait loop.
    pub fn consumer_retire_waited(&self) -> bool {
        self.core
            .probe
            .consumer_retire_waited
            .load(Ordering::Acquire)
    }

    /// Reports whether a consumer teardown finished its registration retire.
    pub fn consumer_retire_finished(&self) -> bool {
        self.core
            .probe
            .consumer_retire_finished
            .load(Ordering::Acquire)
    }

    /// Reports the outcome of the most recently rung data doorbell.
    pub fn last_data_doorbell_result(&self) -> Option<IrqNotifyResult> {
        match self.core.probe.last_doorbell_result.load(Ordering::Acquire) {
            1 => Some(IrqNotifyResult::Notified),
            2 => Some(IrqNotifyResult::Pending),
            _ => None,
        }
    }
}

/// Guard holding the buffer state lock for one test-controlled stage.
#[cfg(feature = "fault-injection")]
pub struct StreamStateHold<'a> {
    _guard: RawSpinLockIrqSaveGuard<'a, StreamState>,
}
