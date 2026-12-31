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
//! - Publication and waiter selection use the same lock. Producers select
//!   the exact receiver park on a trigger crossing or close, then wake it
//!   outside the lock. The scheduler's task worker retries unavailable wakes
//!   and reclaims IRQ-owned references. Consumers notify the task-only space
//!   queue after freeing space or closing.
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
//! The hard-IRQ send path never allocates. The consumer caches its FIFO
//! registration across waits. Only a still-owned prior delivery requires a
//! replacement; an idle receive parks until the caller's deadline.
//!
//! [`RawSpinLock`]: crate::sync::RawSpinLock

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::time::Duration;

#[cfg(feature = "fault-injection")]
mod probe;
#[cfg(feature = "fault-injection")]
pub use probe::{StreamBufferProbe, StreamStateHold};

use crate::{
    runtime::{context::runtime_task_system, task_runtime},
    sync::{
        RawSpinLock, WaitOrder, WaitQueue,
        wait::{WaitRegistration, WaitSet},
        wait_queue::commit_wait_park,
    },
    thread::{
        TaskError, WaitWakeDelivery,
        current::{
            CurrentParkStart, begin_current_park, current_thread_handle, validate_blocking_context,
        },
    },
    time::MonotonicDeadline,
};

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
            StreamConsumer { core, waiter: None },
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
        let (accepted, receiver) = {
            let mut state = self.core.state.lock_irqsave();
            if state.consumer_closed {
                return Err(StreamSendError::Closed);
            }
            self.core.commit_send(&mut state, bytes)
        };
        if accepted == 0 {
            return Err(StreamSendError::NoSpace);
        }
        self.core.deliver(receiver);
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
    /// - [`StreamSendError::Task`] if blocking or timer registration fails.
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
                if state.free() >= needed || task_runtime::monotonic_now().reached(deadline) {
                    // At expiry, accept the writable prefix even below `needed`.
                    let (accepted, receiver) = self.core.commit_send(&mut state, bytes);
                    drop(state);
                    if accepted == 0 {
                        return Err(StreamSendError::Timeout);
                    }
                    self.core.deliver(receiver);
                    return Ok(accepted);
                }
            }
            self.core
                .space_ready
                .try_wait_until_deadline(deadline, || {
                    let state = self.core.state.lock_irqsave();
                    state.consumer_closed || state.free() >= needed
                })?;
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
/// fail with [`TaskError::InvalidConfiguration`]. The task itself may migrate.
/// Dropping the endpoint or explicitly closing it closes the
/// consumer direction exactly once, which rejects every later send.
pub struct StreamConsumer {
    core: Arc<StreamCore>,
    waiter: Option<Arc<WaitRegistration>>,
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
        loop {
            #[cfg(feature = "fault-injection")]
            self.core.probe.publish_window_gate();
            self.wait_for_data(deadline)?;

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

    fn wait_for_data(&mut self, deadline: MonotonicDeadline) -> Result<(), TaskError> {
        let current = current_thread_handle()?;
        if self
            .waiter
            .as_ref()
            .is_some_and(|node| node.wake.thread_id() != current.id())
        {
            return Err(TaskError::InvalidConfiguration);
        }
        // Never overwrite a generation still held by a producer or reaper.
        // FIFO has no reverse weak binding; exclusive ownership permits reuse.
        if self
            .waiter
            .as_mut()
            .is_none_or(|node| Arc::get_mut(node).is_none())
        {
            self.waiter = Some(self.core.data_ready.prepare(current.into_wake_handle()));
        }
        let node = self.waiter.as_mut().expect("prepared stream waiter");
        #[cfg(feature = "fault-injection")]
        self.core.probe.observe_registration(node);

        let CurrentParkStart::Prepared(park) = begin_current_park()? else {
            return Ok(());
        };
        node.start(&park);
        // The producer either selected this exact park or committed before
        // publication, in which case the predicate cancels the prepared park.
        let queued = node.publish(&self.core.state, |state| {
            !state.producer_closed && state.available() < state.trigger_level
        });
        if !matches!(queued, Ok(true)) {
            park.cancel()?;
            return queued.map(|_| ());
        }
        #[cfg(feature = "fault-injection")]
        self.core.probe.record_park();
        let result = commit_wait_park(park, Some(deadline));
        // Timer setup failure, timeout and unrelated wakes all withdraw the
        // registration before a subsequent receive can reuse its storage.
        let _state = self.core.state.lock_irqsave();
        node.unlink();
        result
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
        // A selected registration is owned by the producer or task worker;
        // destruction never waits for another CPU to release a reference.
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
        let (accepted, receiver) = self.producer.core.commit_send(&mut state, bytes);
        drop(state);
        if accepted == 0 {
            return IrqSendOutcome::Full;
        }
        self.producer.core.deliver(receiver);
        IrqSendOutcome::Sent(accepted)
    }

    /// Closes the producer direction, consuming the endpoint.
    ///
    /// The source owner must deactivate the capability source and synchronize
    /// in-flight callbacks before reclaiming this endpoint.
    pub fn close(self) {}
}

struct StreamCore {
    state: RawSpinLock<StreamState>,
    /// At most one registration, selected while holding `state`.
    data_ready: WaitSet,
    /// Consumer-to-producer space notification; task context only.
    space_ready: WaitQueue,
    #[cfg(feature = "fault-injection")]
    probe: probe::StreamProbeState,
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
            data_ready: WaitSet::new(WaitOrder::Fifo),
            space_ready: WaitQueue::new(),
            #[cfg(feature = "fault-injection")]
            probe: probe::StreamProbeState::default(),
        }
    }

    fn capacity(&self) -> usize {
        self.state.lock_irqsave().capacity()
    }

    fn commit_send(
        &self,
        state: &mut StreamState,
        bytes: &[u8],
    ) -> (usize, Option<Arc<WaitRegistration>>) {
        let (accepted, crossed) = state.commit_send(bytes);
        let receiver = if crossed {
            self.data_ready.pop(None)
        } else {
            None
        };
        (accepted, receiver)
    }

    fn close_producer_direction(&self) {
        let receiver = {
            let mut state = self.state.lock_irqsave();
            state.producer_closed = true;
            self.data_ready.pop(None)
        };
        self.deliver(receiver);
    }

    fn close_consumer_direction(&self) {
        self.state.lock_irqsave().consumer_closed = true;
        self.space_ready.notify_all();
    }

    fn deliver(&self, receiver: Option<Arc<WaitRegistration>>) {
        let Some(node) = receiver else { return };
        let system = runtime_task_system().expect("registered waiter has a live scheduler");
        let wake = || system.wake_park_generation(&node.wake.core, node.generation());
        #[cfg(feature = "fault-injection")]
        let outcome = self.probe.deliver(wake);
        #[cfg(not(feature = "fault-injection"))]
        let outcome = wake();

        // Selection is final: a failed direct wake must not depend on a
        // second trigger crossing. The worker retries only this generation.
        if outcome == WaitWakeDelivery::Unavailable {
            system.retired_waiters.retry(node);
        } else if task_runtime::in_hard_irq() {
            system.retired_waiters.push(node);
        } else {
            return;
        }
        system.publish_resource_release_ready();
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
