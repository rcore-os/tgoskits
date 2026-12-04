//! Bounded priority-ordered message queue with hard-IRQ-safe `FromISR` paths.

use alloc::{collections::VecDeque, sync::Arc};
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use super::{FromIsrOutcome, RtosError, compute_higher_priority_woken};
use crate::{
    runtime::{lock::PreemptScope, task_runtime},
    sync::RawSpinLock,
    thread::{
        SchedulingUrgency, ThreadWakeHandle,
        current::{self, CurrentParkStart},
    },
    time::MonotonicDeadline,
};

/// Error returned by [`RtQueue`] operations, preserving unsent values on failure.
#[derive(Debug, thiserror::Error)]
pub enum RtQueueError<T> {
    /// The queue had no free space (for `try_send*`) or timed out while full.
    #[error("RTOS queue is full")]
    Full(T),
    /// The queue had no item (for `try_recv*`) or timed out while empty.
    #[error("RTOS queue is empty")]
    Empty,
    /// The blocking send timed out before a slot became available.
    #[error("RTOS queue send timed out")]
    SendTimedOut(T),
    /// The blocking receive timed out before an item became available.
    #[error("RTOS queue receive timed out")]
    RecvTimedOut,
    /// The underlying scheduler rejected the caller context or park transaction.
    #[error(transparent)]
    Task(#[from] crate::thread::TaskError),
}

impl<T> From<RtQueueError<T>> for RtosError {
    fn from(error: RtQueueError<T>) -> Self {
        match error {
            RtQueueError::Full(_) | RtQueueError::Empty => Self::WouldBlock,
            RtQueueError::SendTimedOut(_) | RtQueueError::RecvTimedOut => Self::TimedOut,
            RtQueueError::Task(err) => Self::Task(err),
        }
    }
}

struct QueueWaiter {
    wake: ThreadWakeHandle,
    notified: AtomicBool,
    handoff_complete: AtomicBool,
}

struct QueueState<T> {
    buffer: VecDeque<T>,
    capacity: usize,
    send_waiters: VecDeque<Arc<QueueWaiter>>,
    recv_waiters: VecDeque<Arc<QueueWaiter>>,
}

/// Fixed-capacity RTOS message queue with priority-ordered blocking waiters and
/// allocation-free `FromISR` non-blocking operations.
pub struct RtQueue<T> {
    state: RawSpinLock<QueueState<T>>,
}

impl<T> RtQueue<T> {
    /// Creates a bounded queue with pre-allocated storage for `capacity` items.
    ///
    /// # Panics
    ///
    /// Panics if `capacity == 0`.
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "RtQueue capacity must be non-zero");
        Self {
            state: RawSpinLock::new(QueueState {
                buffer: VecDeque::with_capacity(capacity),
                capacity,
                send_waiters: VecDeque::new(),
                recv_waiters: VecDeque::new(),
            }),
        }
    }

    /// Returns the fixed capacity of this queue.
    pub fn capacity(&self) -> usize {
        self.state.lock_irqsave().capacity
    }

    /// Returns the current number of buffered items.
    pub fn len(&self) -> usize {
        self.state.lock_irqsave().buffer.len()
    }

    /// Reports whether the queue currently holds no items.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reports whether the queue is currently full.
    pub fn is_full(&self) -> bool {
        let state = self.state.lock_irqsave();
        state.buffer.len() >= state.capacity
    }

    /// Clones the oldest item without removing it, if the queue is non-empty.
    pub fn peek(&self) -> Option<T>
    where
        T: Clone,
    {
        self.state.lock_irqsave().buffer.front().cloned()
    }

    /// Attempts to enqueue `item` without blocking. Safe in both task and hard IRQ contexts.
    pub fn try_send(&self, item: T) -> Result<(), RtQueueError<T>> {
        self.try_send_from_isr(item).map(|_| ())
    }

    /// Attempts to enqueue `item` from hard IRQ or task context without allocating or sleeping.
    ///
    /// If a receiver is blocked, wakes the highest-priority waiting receiver and
    /// reports whether that receiver outranks the interrupted context.
    pub fn try_send_from_isr(&self, item: T) -> Result<FromIsrOutcome, RtQueueError<T>> {
        let _preempt = PreemptScope::enter();
        let waiter = {
            let mut state = self.state.lock_irqsave();
            if state.buffer.len() >= state.capacity {
                return Err(RtQueueError::Full(item));
            }
            state.buffer.push_back(item);
            pop_highest_priority_waiter(&mut state.recv_waiters)
        };
        Ok(self.complete_wake(waiter))
    }

    /// Attempts to dequeue an item without blocking. Safe in both task and hard IRQ contexts.
    pub fn try_recv(&self) -> Result<T, RtQueueError<()>> {
        self.try_recv_from_isr().map(|(item, _)| item)
    }

    /// Attempts to dequeue an item from hard IRQ or task context without allocating or sleeping.
    ///
    /// If a sender is blocked, wakes the highest-priority waiting sender and
    /// reports whether that sender outranks the interrupted context.
    pub fn try_recv_from_isr(&self) -> Result<(T, FromIsrOutcome), RtQueueError<()>> {
        let _preempt = PreemptScope::enter();
        let (item, waiter) = {
            let mut state = self.state.lock_irqsave();
            let Some(item) = state.buffer.pop_front() else {
                return Err(RtQueueError::Empty);
            };
            let waiter = pop_highest_priority_waiter(&mut state.send_waiters);
            (item, waiter)
        };
        let outcome = self.complete_wake(waiter);
        Ok((item, outcome))
    }

    /// Blocks in task context until `item` is enqueued.
    pub fn send(&self, item: T) -> Result<(), RtQueueError<T>> {
        self.send_inner(item, None)
    }

    /// Blocks in task context until `item` is enqueued or `timeout` elapses.
    pub fn send_timeout(&self, item: T, timeout: Duration) -> Result<(), RtQueueError<T>> {
        if timeout.is_zero() {
            return self.try_send(item).map_err(|err| match err {
                RtQueueError::Full(v) => RtQueueError::SendTimedOut(v),
                other => other,
            });
        }
        let deadline = task_runtime::monotonic_now().deadline_after(timeout);
        self.send_inner(item, Some(deadline))
    }

    /// Blocks in task context until `item` is enqueued or `deadline` is reached.
    pub fn send_until(&self, item: T, deadline: MonotonicDeadline) -> Result<(), RtQueueError<T>> {
        self.send_inner(item, Some(deadline))
    }

    /// Blocks in task context until an item is dequeued.
    pub fn recv(&self) -> Result<T, RtQueueError<()>> {
        self.recv_inner(None)
    }

    /// Blocks in task context until an item is dequeued or `timeout` elapses.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<T, RtQueueError<()>> {
        if timeout.is_zero() {
            return self.try_recv().map_err(|err| match err {
                RtQueueError::Empty => RtQueueError::RecvTimedOut,
                other => other,
            });
        }
        let deadline = task_runtime::monotonic_now().deadline_after(timeout);
        self.recv_inner(Some(deadline))
    }

    /// Blocks in task context until an item is dequeued or `deadline` is reached.
    pub fn recv_until(&self, deadline: MonotonicDeadline) -> Result<T, RtQueueError<()>> {
        self.recv_inner(Some(deadline))
    }

    fn send_inner(
        &self,
        mut item: T,
        deadline: Option<MonotonicDeadline>,
    ) -> Result<(), RtQueueError<T>> {
        current::validate_blocking_context()?;
        match self.try_send(item) {
            Ok(()) => return Ok(()),
            Err(RtQueueError::Full(returned)) => item = returned,
            Err(other) => return Err(other),
        }

        let wake = current::current_thread_handle()?.wake_handle();
        loop {
            if deadline.is_some_and(|dl| task_runtime::monotonic_now().reached(dl)) {
                return Err(RtQueueError::SendTimedOut(item));
            }
            let registration = QueueWaiterRegistration {
                queue: self,
                kind: WaiterKind::Send,
                waiter: Arc::new(QueueWaiter {
                    wake: wake.clone(),
                    notified: AtomicBool::new(false),
                    handoff_complete: AtomicBool::new(false),
                }),
            };
            match self.try_send_or_enqueue(item, &registration.waiter) {
                Ok(()) => return Ok(()),
                Err(returned) => item = returned,
            }

            loop {
                if deadline.is_some_and(|dl| task_runtime::monotonic_now().reached(dl)) {
                    return Err(RtQueueError::SendTimedOut(item));
                }
                if registration.waiter.notified.load(Ordering::Acquire) {
                    // Registration Drop awaits handoff_complete before releasing Arc.
                    break;
                }
                let CurrentParkStart::Prepared(mut park) = current::begin_current_park()? else {
                    continue;
                };
                let should_cancel = {
                    let state = self.state.lock_irqsave();
                    state.buffer.len() < state.capacity
                        || registration.waiter.notified.load(Ordering::Acquire)
                };
                if should_cancel {
                    park.cancel()?;
                    break;
                }
                if let Some(dl) = deadline
                    && let Err(error) = park.arm_deadline(dl)
                {
                    park.cancel()?;
                    return Err(RtQueueError::Task(error));
                }
                park.commit()?;
            }
            drop(registration);
            match self.try_send(item) {
                Ok(()) => return Ok(()),
                Err(RtQueueError::Full(returned)) => item = returned,
                Err(other) => return Err(other),
            }
        }
    }

    fn recv_inner(&self, deadline: Option<MonotonicDeadline>) -> Result<T, RtQueueError<()>> {
        current::validate_blocking_context()?;
        match self.try_recv() {
            Ok(item) => return Ok(item),
            Err(RtQueueError::Empty) => {}
            Err(other) => return Err(other),
        }

        let wake = current::current_thread_handle()?.wake_handle();
        loop {
            if deadline.is_some_and(|dl| task_runtime::monotonic_now().reached(dl)) {
                return Err(RtQueueError::RecvTimedOut);
            }
            let registration = QueueWaiterRegistration {
                queue: self,
                kind: WaiterKind::Recv,
                waiter: Arc::new(QueueWaiter {
                    wake: wake.clone(),
                    notified: AtomicBool::new(false),
                    handoff_complete: AtomicBool::new(false),
                }),
            };
            if let Some(item) = self.try_recv_or_enqueue(&registration.waiter) {
                return Ok(item);
            }

            loop {
                if deadline.is_some_and(|dl| task_runtime::monotonic_now().reached(dl)) {
                    return Err(RtQueueError::RecvTimedOut);
                }
                if registration.waiter.notified.load(Ordering::Acquire) {
                    break;
                }
                let CurrentParkStart::Prepared(mut park) = current::begin_current_park()? else {
                    continue;
                };
                let should_cancel = {
                    let state = self.state.lock_irqsave();
                    !state.buffer.is_empty() || registration.waiter.notified.load(Ordering::Acquire)
                };
                if should_cancel {
                    park.cancel()?;
                    break;
                }
                if let Some(dl) = deadline
                    && let Err(error) = park.arm_deadline(dl)
                {
                    park.cancel()?;
                    return Err(RtQueueError::Task(error));
                }
                park.commit()?;
            }
            drop(registration);
            match self.try_recv() {
                Ok(item) => return Ok(item),
                Err(RtQueueError::Empty) => {}
                Err(other) => return Err(other),
            }
        }
    }

    fn try_send_or_enqueue(&self, item: T, waiter: &Arc<QueueWaiter>) -> Result<(), T> {
        let mut replacement = VecDeque::new();
        let recv_waiter = loop {
            let mut state = self.state.lock_irqsave();
            if state.buffer.len() < state.capacity {
                state.buffer.push_back(item);
                break pop_highest_priority_waiter(&mut state.recv_waiters);
            }
            if state.send_waiters.len() < state.send_waiters.capacity() {
                state.send_waiters.push_back(Arc::clone(waiter));
                return Err(item);
            }
            if replacement.capacity() > state.send_waiters.len() {
                replacement.append(&mut state.send_waiters);
                core::mem::swap(&mut state.send_waiters, &mut replacement);
                state.send_waiters.push_back(Arc::clone(waiter));
                return Err(item);
            }
            let cap = state
                .send_waiters
                .len()
                .checked_add(1)
                .expect("queue waiter count exhausted");
            drop(state);
            replacement = VecDeque::with_capacity(cap);
        };
        let _preempt = PreemptScope::enter();
        self.complete_wake(recv_waiter);
        Ok(())
    }

    fn try_recv_or_enqueue(&self, waiter: &Arc<QueueWaiter>) -> Option<T> {
        let mut replacement = VecDeque::new();
        let (item, send_waiter) = loop {
            let mut state = self.state.lock_irqsave();
            if let Some(item) = state.buffer.pop_front() {
                let send_waiter = pop_highest_priority_waiter(&mut state.send_waiters);
                break (item, send_waiter);
            }
            if state.recv_waiters.len() < state.recv_waiters.capacity() {
                state.recv_waiters.push_back(Arc::clone(waiter));
                return None;
            }
            if replacement.capacity() > state.recv_waiters.len() {
                replacement.append(&mut state.recv_waiters);
                core::mem::swap(&mut state.recv_waiters, &mut replacement);
                state.recv_waiters.push_back(Arc::clone(waiter));
                return None;
            }
            let cap = state
                .recv_waiters
                .len()
                .checked_add(1)
                .expect("queue waiter count exhausted");
            drop(state);
            replacement = VecDeque::with_capacity(cap);
        };
        let _preempt = PreemptScope::enter();
        self.complete_wake(send_waiter);
        Some(item)
    }

    fn complete_wake(&self, waiter: Option<Arc<QueueWaiter>>) -> FromIsrOutcome {
        let Some(waiter) = waiter else {
            return FromIsrOutcome::default();
        };
        let higher_priority_woken = compute_higher_priority_woken(&waiter.wake);
        waiter.wake.wake();
        let _state = self.state.lock_irqsave();
        waiter.handoff_complete.store(true, Ordering::Release);
        // Registration spins until `handoff_complete` is observed under this
        // same lock, so dropping `waiter` here never runs the final `Arc` drop
        // inside an IRQ handler.
        drop(waiter);
        FromIsrOutcome {
            woke_waiter: true,
            higher_priority_woken,
        }
    }
}

#[derive(Clone, Copy)]
enum WaiterKind {
    Send,
    Recv,
}

struct QueueWaiterRegistration<'a, T> {
    queue: &'a RtQueue<T>,
    kind: WaiterKind,
    waiter: Arc<QueueWaiter>,
}

impl<T> Drop for QueueWaiterRegistration<'_, T> {
    fn drop(&mut self) {
        loop {
            let mut state = self.queue.state.lock_irqsave();
            let waiters = match self.kind {
                WaiterKind::Send => &mut state.send_waiters,
                WaiterKind::Recv => &mut state.recv_waiters,
            };
            if let Some(index) = waiters.iter().position(|w| Arc::ptr_eq(w, &self.waiter)) {
                waiters.remove(index);
            }
            let notified = self.waiter.notified.load(Ordering::Acquire);
            if notified && !self.waiter.handoff_complete.load(Ordering::Acquire) {
                drop(state);
                core::hint::spin_loop();
                continue;
            }
            break;
        }
    }
}

fn pop_highest_priority_waiter(
    waiters: &mut VecDeque<Arc<QueueWaiter>>,
) -> Option<Arc<QueueWaiter>> {
    let mut best: Option<(usize, SchedulingUrgency)> = None;
    for (index, waiter) in waiters.iter().enumerate() {
        let urgency = waiter.wake.waiter_urgency();
        if best.is_none_or(|(_, best_urgency)| urgency < best_urgency) {
            best = Some((index, urgency));
        }
    }
    let (best_index, _) = best?;
    let waiter = waiters.remove(best_index)?;
    waiter.notified.store(true, Ordering::Release);
    Some(waiter)
}
