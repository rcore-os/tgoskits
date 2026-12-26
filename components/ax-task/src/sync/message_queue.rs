//! Bounded FIFO message transfer between scheduler threads.

use alloc::collections::VecDeque;
use core::{fmt, num::NonZeroUsize};

use super::{Mutex, TryReserveError, WaitQueue};

/// A bounded, multi-producer, multi-consumer FIFO for ordinary task context.
///
/// Sending transfers ownership into the queue; receiving transfers it out.
/// Share the queue through an `Arc` when multiple threads need access. It is
/// `Send` and `Sync` when `T: Send`; messages need not implement `Clone` or `Sync`.
/// Buffered messages are dropped with the queue.
///
/// The message buffer is allocated at construction and never grows. Blocking
/// uses the scheduler's wait queues, which may allocate waiter bookkeeping.
/// All operations require sleepable task context, including the `try_*`
/// methods: those skip waiting for capacity/messages but may acquire a sleeping
/// metadata mutex. No method is suitable for hard IRQ context.
///
/// There is no close, cancellation or timeout operation. A blocked caller must
/// retain access to a live peer that can make progress. FIFO applies to messages
/// in enqueue order; it does not promise waiter priority or starvation freedom.
pub struct MessageQueue<T> {
    messages: Mutex<VecDeque<T>>,
    capacity: NonZeroUsize,
    not_empty: WaitQueue,
    not_full: WaitQueue,
}

impl<T> fmt::Debug for MessageQueue<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MessageQueue")
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

impl<T> MessageQueue<T> {
    /// Allocates an empty queue with a fixed, nonzero message capacity.
    ///
    /// Returns an error if reserving the message buffer fails or its size
    /// exceeds the allocator's supported range. No queue is published on error.
    pub fn new(capacity: NonZeroUsize) -> Result<Self, TryReserveError> {
        let mut messages = VecDeque::new();
        messages.try_reserve_exact(capacity.get())?;
        Ok(Self {
            messages: Mutex::new(messages),
            capacity,
            not_empty: WaitQueue::new(),
            not_full: WaitQueue::new(),
        })
    }

    /// Sends a message, blocking while the queue is full.
    pub fn send(&self, mut message: T) {
        loop {
            match self.try_send(message) {
                Ok(()) => return,
                Err(returned) => message = returned,
            }
            // The predicate is checked within WaitQueue's notification
            // generation handshake, so a receive before registration is not
            // lost. A competing sender may consume the slot: retry the send.
            self.not_full
                .wait_until(|| self.messages.lock().len() < self.capacity.get());
        }
    }

    /// Receives the oldest message, blocking while the queue is empty.
    pub fn recv(&self) -> T {
        loop {
            if let Some(message) = self.try_recv() {
                return message;
            }
            self.not_empty
                .wait_until(|| !self.messages.lock().is_empty());
        }
    }

    /// Sends without waiting for space, returning the unchanged message if full.
    ///
    /// Acquiring the internal metadata mutex may still block.
    pub fn try_send(&self, message: T) -> Result<(), T> {
        {
            let mut messages = self.messages.lock();
            if messages.len() == self.capacity.get() {
                return Err(message);
            }
            messages.push_back(message);
        }
        // Publish the contents before notifying, without holding the mutex
        // across scheduler wakeup or possible immediate preemption.
        self.not_empty.notify_one();
        Ok(())
    }

    /// Receives without waiting for a message, returning `None` if empty.
    ///
    /// Acquiring the internal metadata mutex may still block.
    pub fn try_recv(&self) -> Option<T> {
        let message = self.messages.lock().pop_front()?;
        self.not_full.notify_one();
        Some(message)
    }
}
