//! Bounded FIFO message transfer between scheduler threads.

use alloc::collections::VecDeque;
use core::{fmt, marker::PhantomData, num::NonZeroUsize};

use super::{Mutex, Semaphore, SemaphoreError, TryReserveError, WaitOrder};
use crate::thread::current;

/// A bounded, multi-producer, multi-consumer FIFO for ordinary task context.
///
/// Ownership moves into the queue on send and out on receive. Share the queue
/// through an `Arc` across tasks; `T: Send` suffices, without requiring `Clone`,
/// `Copy`, or `Sync`. Buffered messages are dropped with the queue.
///
/// Buffer capacity is preallocated at construction and never grows on the data
/// path. Waiting uses two bounded counting [`Semaphore`] instances (`slots` and
/// `items`) sharing one [`WaitOrder`]:
///
/// - [`WaitOrder::Fifo`] grants blocked senders and receivers in registration
///   order.
/// - [`WaitOrder::Priority`] uses the scheduler's dynamic effective urgency
///   (Deadline by absolute deadline, FIFO/RR by real-time priority, then Fair,
///   with registration sequence breaking ties).
///
/// Each permit handoff reserves a slot or item directly for the granted waiter,
/// preventing newly arriving tasks from stealing a granted capacity-1 resource
/// via `try_*` before the woken waiter runs. Only the internal buffer [`Mutex`]
/// carries priority inheritance and task ownership; the semaphores do not
/// propagate priority donation. Waiter registration may allocate bookkeeping, and
/// preemption remains enabled between permit handoff and buffer locking, so
/// operations do not bound worst-case latency.
///
/// All four methods require sleepable task context, including `try_send` and
/// `try_recv`: those do not wait on `slots` or `items` when no permit is
/// immediately available, but still validate blocking context and lock the
/// internal sleeping [`Mutex`]. Hard IRQ context is rejected. There is no
/// close, cancellation, or timeout API.
///
/// # Examples
///
/// Default FIFO waiting order and explicit priority waiting order:
///
/// ```no_run
/// use core::num::NonZeroUsize;
///
/// use ax_task::sync::{MessageQueue, WaitOrder};
///
/// let fifo_queue = MessageQueue::<u32>::new(NonZeroUsize::new(4).unwrap())?;
/// let prio_queue =
///     MessageQueue::<u32>::with_order(NonZeroUsize::new(4).unwrap(), WaitOrder::Priority)?;
/// # Ok::<(), ax_task::sync::TryReserveError>(())
/// ```
pub struct MessageQueue<T> {
    messages: Mutex<VecDeque<T>>,
    slots: Semaphore,
    items: Semaphore,
    // Logical capacity limit; kept separate from `VecDeque::capacity()` so ZSTs
    // remain bounded by `n` rather than `usize::MAX`.
    capacity: NonZeroUsize,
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
    /// Allocates an empty queue with a fixed, nonzero capacity and [`WaitOrder::Fifo`].
    ///
    /// Returns [`TryReserveError`] if reserving the message buffer fails or
    /// exceeds the allocator limit. No queue is published on error.
    pub fn new(capacity: NonZeroUsize) -> Result<Self, TryReserveError> {
        Self::with_order(capacity, WaitOrder::Fifo)
    }

    /// Allocates an empty queue with a fixed, nonzero capacity and an explicit [`WaitOrder`].
    ///
    /// Both `slots` and `items` semaphores use the same `order`.
    pub fn with_order(capacity: NonZeroUsize, order: WaitOrder) -> Result<Self, TryReserveError> {
        let n = capacity.get();
        let mut messages = VecDeque::new();
        messages.try_reserve_exact(n)?;
        Ok(Self {
            messages: Mutex::new(messages),
            slots: Semaphore::with_order_bounded(n, n, order)
                .expect("nonzero queue capacity and initial slots == maximum"),
            items: Semaphore::with_order_bounded(0, n, order)
                .expect("nonzero queue capacity and zero initial items"),
            capacity,
        })
    }

    /// Sends a message, blocking in ordinary task context until a slot is granted.
    ///
    /// # Panics
    ///
    /// Panics if called outside a sleepable task context (for example, in hard
    /// IRQ context) or if an internal semaphore/buffer invariant is violated.
    pub fn send(&self, value: T) {
        self.send_with(AcquireMode::Wait, value)
            .unwrap_or_else(|_| unreachable!("blocking send cannot fail without slot"));
    }

    /// Sends a message without waiting for a slot permit.
    ///
    /// Returns `Err(value)` immediately if no slot is currently available
    /// (including when slots are already reserved for waiting senders). Still
    /// validates sleepable task context and acquires the internal buffer mutex.
    ///
    /// # Panics
    ///
    /// Panics if called outside a sleepable task context (for example, in hard
    /// IRQ context) or if an internal semaphore/buffer invariant is violated.
    pub fn try_send(&self, value: T) -> Result<(), T> {
        self.send_with(AcquireMode::Try, value)
    }

    /// Receives the oldest queued message, blocking until an item is granted.
    ///
    /// # Panics
    ///
    /// Panics if called outside a sleepable task context (for example, in hard
    /// IRQ context) or if an internal semaphore/buffer invariant is violated.
    pub fn recv(&self) -> T {
        self.recv_with(AcquireMode::Wait)
            .expect("blocking recv must yield a message")
    }

    /// Receives the oldest queued message without waiting for an item permit.
    ///
    /// Returns `None` immediately if no item permit is currently available
    /// (including when items are already reserved for woken receivers). Still
    /// validates sleepable task context and acquires the internal buffer mutex.
    ///
    /// # Panics
    ///
    /// Panics if called outside a sleepable task context (for example, in hard
    /// IRQ context) or if an internal semaphore/buffer invariant is violated.
    pub fn try_recv(&self) -> Option<T> {
        self.recv_with(AcquireMode::Try)
    }

    /// Fault-injection hook testing rollback before message move on `try_send`.
    #[cfg(feature = "fault-injection")]
    #[doc(hidden)]
    pub fn fault_try_send_abort_before_move(&self, value: T) -> T {
        assert!(
            AcquireMode::Try.acquire(&self.slots, "fault_try_send_abort_before_move"),
            "fault_try_send_abort_before_move requires an available slot"
        );
        let _permit = Transfer::new(&self.slots, "fault_try_send_abort_before_move");
        value
    }

    /// Fault-injection hook testing rollback before message move on `try_recv`.
    #[cfg(feature = "fault-injection")]
    #[doc(hidden)]
    pub fn fault_try_recv_abort_before_move(&self) {
        assert!(
            AcquireMode::Try.acquire(&self.items, "fault_try_recv_abort_before_move"),
            "fault_try_recv_abort_before_move requires an available item"
        );
        let _permit = Transfer::new(&self.items, "fault_try_recv_abort_before_move");
    }

    /// Fault-injection hook testing `Drop` publication after move without `finish()`.
    #[cfg(feature = "fault-injection")]
    #[doc(hidden)]
    pub fn fault_try_send_drop_after_move(&self, value: T) -> Result<(), T> {
        let permit = self.send_transfer(AcquireMode::Try, value)?;
        drop(permit);
        Ok(())
    }

    /// Fault-injection hook testing `Drop` publication after move without `finish()`.
    #[cfg(feature = "fault-injection")]
    #[doc(hidden)]
    pub fn fault_try_recv_drop_after_move(&self) -> Option<T> {
        let (message, permit) = self.recv_transfer(AcquireMode::Try)?;
        drop(permit);
        Some(message)
    }

    fn send_with(&self, mode: AcquireMode, value: T) -> Result<(), T> {
        self.send_transfer(mode, value)?.finish();
        Ok(())
    }

    fn send_transfer(&self, mode: AcquireMode, value: T) -> Result<Transfer<'_>, T> {
        let op = mode.send_op();
        if !mode.acquire(&self.slots, op) {
            return Err(value);
        }
        // Declare the permit guard before locking `messages` so early return or
        // unwind drops the mutex guard first and releases the permit outside the lock.
        let mut permit = Transfer::new(&self.slots, op);
        {
            let mut messages = self.messages.lock();
            assert!(
                messages.len() < self.capacity.get(),
                "MessageQueue::{op} invariant violated: buffer full despite slot permit"
            );
            messages.push_back(value);
            permit.commit_to(&self.items);
        }
        Ok(permit)
    }

    fn recv_with(&self, mode: AcquireMode) -> Option<T> {
        let (message, permit) = self.recv_transfer(mode)?;
        permit.finish();
        Some(message)
    }

    fn recv_transfer(&self, mode: AcquireMode) -> Option<(T, Transfer<'_>)> {
        let op = mode.recv_op();
        if !mode.acquire(&self.items, op) {
            return None;
        }
        let mut permit = Transfer::new(&self.items, op);
        let message = {
            let mut messages = self.messages.lock();
            let message = messages.pop_front().unwrap_or_else(|| {
                panic!("MessageQueue::{op} invariant violated: buffer empty despite item permit")
            });
            permit.commit_to(&self.slots);
            message
        };
        Some((message, permit))
    }
}

#[derive(Clone, Copy)]
enum AcquireMode {
    Wait,
    Try,
}

impl AcquireMode {
    const fn send_op(self) -> &'static str {
        match self {
            Self::Wait => "send",
            Self::Try => "try_send",
        }
    }

    const fn recv_op(self) -> &'static str {
        match self {
            Self::Wait => "recv",
            Self::Try => "try_recv",
        }
    }

    fn acquire(self, semaphore: &Semaphore, op: &'static str) -> bool {
        match self {
            Self::Wait => {
                // `Semaphore::down` validates blocking context once inside `acquire`.
                if let Err(error) = semaphore.down() {
                    panic!("MessageQueue::{op} wait failed: {error}");
                }
                true
            }
            Self::Try => {
                // Validate task context before `try_down`, because FIFO `try_down`
                // permits hard IRQ context whereas `MessageQueue` requires a sleeping mutex.
                if let Err(error) = current::validate_blocking_context() {
                    panic!("MessageQueue::{op} invalid context: {error}");
                }
                match semaphore.try_down() {
                    Ok(acquired) => acquired,
                    Err(error) => panic!("MessageQueue::{op} probe failed: {error}"),
                }
            }
        }
    }
}

struct Transfer<'a> {
    pending: Option<&'a Semaphore>,
    op: &'static str,
    _not_send: PhantomData<*const ()>,
}

impl<'a> Transfer<'a> {
    const fn new(source: &'a Semaphore, op: &'static str) -> Self {
        Self {
            pending: Some(source),
            op,
            _not_send: PhantomData,
        }
    }

    fn commit_to(&mut self, destination: &'a Semaphore) {
        self.pending = Some(destination);
    }

    fn release(&mut self) {
        if let Some(target) = self.pending.take()
            && let Err(error) = target.up()
        {
            panic_permit_release(self.op, error);
        }
    }

    fn finish(mut self) {
        self.release();
    }
}

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

fn panic_permit_release(op: &'static str, error: SemaphoreError) -> ! {
    panic!("MessageQueue::{op} permit handoff invariant violated: {error}")
}
