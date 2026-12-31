//! Single-producer, single-consumer byte streams with a receive trigger.
//!
//! The ring publishes one cursor per batch. Only commit and consumer close
//! share an IRQ-safe lock; neither payload copying nor notification holds it.
//! Both endpoints and the storage are owned and reclaimed in task context.

use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use ax_task::{
    runtime::task_runtime,
    sync::{RawSpinLock, WaitQueue, irq::IrqWaitCell},
    thread::{TaskError, current::validate_blocking_context},
};

use crate::{irq::FixedIrqWaiter, spsc};

#[cfg(feature = "fault-injection")]
mod probe;
#[cfg(feature = "fault-injection")]
pub use probe::{StreamBufferProbe, StreamStateHold};

/// A bounded FIFO byte stream. Split it once into two non-clonable endpoints.
pub struct StreamBuffer {
    core: Arc<StreamCore>,
    tx: spsc::Producer<u8>,
    rx: spsc::Consumer<u8>,
}

/// Unique task-side writer. Dropping it closes the stream for new writes.
pub struct StreamProducer {
    core: Arc<StreamCore>,
    tx: spsc::Producer<u8>,
}

/// Unique task-side reader. The first empty blocking wait binds it to the
/// current scheduler task. A later wait by a different task returns
/// [`TaskError::InvalidConfiguration`]; that task may still read without waiting.
pub struct StreamConsumer {
    core: Arc<StreamCore>,
    rx: spsc::Consumer<u8>,
    waiter: FixedIrqWaiter,
}

/// Unique hard-IRQ writer. The source owner must disable the source and
/// synchronize in-flight callbacks before closing or dropping this endpoint
/// in task context. An IRQ callback may only borrow it mutably.
pub struct StreamIrqProducer {
    producer: StreamProducer,
}

struct StreamCore {
    trigger_level: usize,
    producer_closed: AtomicBool,
    consumer_closed: RawSpinLock<bool>,
    // A writer can outlive the receiver, but never owns its task lease.
    data_ready: IrqWaitCell,
    space_ready: WaitQueue,
    #[cfg(feature = "fault-injection")]
    probe: probe::StreamProbeState,
}

impl StreamBuffer {
    /// Allocates a fixed stream in task context. Capacity must be positive
    /// and the trigger must be in `1..=capacity`. Allocation failure, including
    /// an unrepresentable capacity, returns [`StreamBufferError::NoMemory`].
    pub fn new(capacity: usize, trigger_level: usize) -> Result<Self, StreamBufferError> {
        if capacity == 0 {
            return Err(StreamBufferError::ZeroCapacity);
        }
        if !(1..=capacity).contains(&trigger_level) {
            return Err(StreamBufferError::InvalidTriggerLevel {
                capacity,
                trigger_level,
            });
        }
        let (tx, rx) = spsc::try_channel(capacity).ok_or(StreamBufferError::NoMemory)?;
        let core = Arc::try_new(StreamCore {
            trigger_level,
            producer_closed: AtomicBool::new(false),
            consumer_closed: RawSpinLock::new(false),
            data_ready: IrqWaitCell::new(),
            space_ready: WaitQueue::new(),
            #[cfg(feature = "fault-injection")]
            probe: probe::StreamProbeState::default(),
        })
        .map_err(|_| StreamBufferError::NoMemory)?;
        Ok(Self { core, tx, rx })
    }

    /// Transfers the two exclusive cursors to their respective owners.
    pub fn into_endpoints(self) -> (StreamProducer, StreamConsumer) {
        (
            StreamProducer {
                core: Arc::clone(&self.core),
                tx: self.tx,
            },
            StreamConsumer {
                core: self.core,
                rx: self.rx,
                waiter: FixedIrqWaiter::new(),
            },
        )
    }

    /// Controls this stream's interleavings in runtime tests.
    #[cfg(feature = "fault-injection")]
    pub fn probe(&self) -> StreamBufferProbe {
        StreamBufferProbe {
            core: Arc::clone(&self.core),
        }
    }
}

impl StreamProducer {
    /// Writes the prefix that fits, or returns `NoSpace` or `Closed` without
    /// accepting a byte. Empty input always returns zero without notifying.
    pub fn try_send(&mut self, bytes: &[u8]) -> Result<usize, StreamSendError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        if task_runtime::in_hard_irq() {
            return Err(TaskError::UnsafeContext.into());
        }
        self.send_prefix(bytes, StreamSendError::NoSpace)
    }

    /// Waits for room for `min(bytes.len(), capacity)` bytes or consumer close.
    /// At the original deadline, writes any prefix that fits before reporting
    /// `Timeout`. A closed peer or a scheduler failure is not a timeout.
    pub fn send_timeout(
        &mut self,
        bytes: &[u8],
        timeout: Duration,
    ) -> Result<usize, StreamSendError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        validate_blocking_context()?;
        let deadline = task_runtime::monotonic_now().deadline_after(timeout);
        let needed = bytes.len().min(self.tx.capacity());
        if self.tx.write_room() < needed {
            self.core
                .space_ready
                .try_wait_until_deadline(deadline, || {
                    self.tx.write_room() >= needed || *self.core.consumer_closed.lock_irqsave()
                })?;
        }
        // Only this writer can reduce free space. A short write is therefore
        // possible only at expiry or for a request larger than the ring.
        self.send_prefix(bytes, StreamSendError::Timeout)
    }

    /// Transfers the only write capability to a hard-IRQ source owner.
    pub fn into_irq_producer(self) -> StreamIrqProducer {
        StreamIrqProducer { producer: self }
    }

    /// Closes the write direction. Committed bytes remain readable.
    pub fn close(self) {}
}

impl StreamIrqProducer {
    /// Stages the prefix that fits and tries the commit lock exactly once.
    /// `Busy`, `Full` and `Closed` publish nothing. Empty input is a no-op.
    ///
    /// No allocation or capacity wait occurs. The caller must bound the
    /// slice length: both copying and a direct scheduler wake take time, so
    /// a single try-lock is not an end-to-end interrupt latency guarantee.
    pub fn try_send(&mut self, bytes: &[u8]) -> IrqSendOutcome {
        if bytes.is_empty() {
            return IrqSendOutcome::Sent(0);
        }
        let staged = self.producer.tx.stage(bytes);
        let Some(closed) = self.producer.core.consumer_closed.try_lock_irqsave() else {
            return IrqSendOutcome::Busy;
        };
        if *closed {
            return IrqSendOutcome::Closed;
        }
        let Some(staged) = staged else {
            return IrqSendOutcome::Full;
        };
        let count = staged.commit();
        drop(closed);
        self.producer.notify_if_ready();
        IrqSendOutcome::Sent(count)
    }

    /// Closes the producer in task context after synchronizing the IRQ source.
    pub fn close(self) {}
}

impl StreamConsumer {
    /// Reads the visible prefix regardless of the trigger. An empty stream
    /// returns `NoData` while open or `Closed` after draining. Empty output is
    /// a no-op. Reading and notifying the space queue require task context.
    pub fn try_recv(&mut self, out: &mut [u8]) -> Result<usize, StreamRecvError> {
        if out.is_empty() {
            return Ok(0);
        }
        if task_runtime::in_hard_irq() {
            return Err(TaskError::UnsafeContext.into());
        }
        self.read_prefix(out, StreamRecvError::NoData)
    }

    /// Reads immediately if nonempty on entry. Otherwise the trigger gates
    /// this entire wait, even when `out` is shorter. On close or expiry, reads
    /// any remaining tail before returning `Closed` or `Timeout`. Scheduler
    /// failures are returned separately. Empty output always returns zero.
    pub fn recv_timeout(
        &mut self,
        out: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, StreamRecvError> {
        if out.is_empty() {
            return Ok(0);
        }
        validate_blocking_context()?;
        let deadline = task_runtime::monotonic_now().deadline_after(timeout);
        let mut required = 1;
        loop {
            if self.rx.available() >= required
                || self.core.producer_closed.load(Ordering::Acquire)
                || task_runtime::monotonic_now().reached(deadline)
            {
                return self.read_prefix(out, StreamRecvError::Timeout);
            }
            required = self.core.trigger_level;
            #[cfg(feature = "fault-injection")]
            self.core.probe.before_register.pause();
            self.waiter
                .current()?
                .wait_until_deadline(&self.core.data_ready, deadline)?;
        }
    }

    /// Prevents any later write from committing and releases a waiting sender.
    pub fn close(self) {}
}

impl Drop for StreamProducer {
    fn drop(&mut self) {
        assert!(
            !task_runtime::in_hard_irq(),
            "IRQ callbacks may only borrow stream endpoints"
        );
        self.core.producer_closed.store(true, Ordering::Release);
        self.core.data_ready.notify();
    }
}

impl Drop for StreamConsumer {
    fn drop(&mut self) {
        assert!(
            !task_runtime::in_hard_irq(),
            "stream endpoints must be destroyed in task context"
        );
        *self.core.consumer_closed.lock_irqsave() = true;
        self.core.space_ready.notify_one();
    }
}

impl StreamProducer {
    fn send_prefix(
        &mut self,
        bytes: &[u8],
        no_room: StreamSendError,
    ) -> Result<usize, StreamSendError> {
        let staged = self.tx.stage(bytes);
        #[cfg(feature = "fault-injection")]
        if staged.is_some() {
            self.core.probe.before_commit.pause();
        }
        let closed = self.core.consumer_closed.lock_irqsave();
        if *closed {
            return Err(StreamSendError::Closed);
        }
        let count = staged.ok_or(no_room)?.commit();
        drop(closed);
        self.notify_if_ready();
        Ok(count)
    }

    fn notify_if_ready(&self) {
        // The reader can advance between any two snapshots. Notify on the
        // level, not on a crossing inferred from a stale pre-write length.
        if self.tx.available() >= self.core.trigger_level {
            let _result = self.core.data_ready.notify();
            #[cfg(feature = "fault-injection")]
            self.core.probe.record_notification(_result);
        }
    }
}

impl StreamConsumer {
    fn read_prefix(
        &mut self,
        out: &mut [u8],
        empty: StreamRecvError,
    ) -> Result<usize, StreamRecvError> {
        // Sample close *before* acquiring the tail: an observed close orders
        // the final publication, even if a previous snapshot was empty.
        let closed = self.core.producer_closed.load(Ordering::Acquire);
        let count = self.rx.read(out);
        if count == 0 {
            return Err(if closed {
                StreamRecvError::Closed
            } else {
                empty
            });
        }
        self.core.space_ready.notify_one();
        Ok(count)
    }
}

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
