//! Bitmask event group with collective pre-clear broadcast and bounded deferred IRQ publishing.

use alloc::{boxed::Box, sync::Arc, vec};

use super::{
    RawSpinLock, WaitOrder,
    irq::{IrqWaitCell, IrqWorkerWaiter},
    wait::{WaitBatch, WaitRegistration, WaitSet},
};
use crate::{
    runtime::{context::runtime_task_system, task_runtime},
    thread::{
        TaskError,
        current::{self, CurrentParkStart},
    },
    time::MonotonicDeadline,
};

const PAYLOAD_MASK_BITS: u64 = 0xFFFF_FFFF;
const PAYLOAD_WAIT_ALL: u64 = 1 << 32;
const PAYLOAD_CLEAR_ON_EXIT: u64 = 1 << 33;
const PAYLOAD_DELIVERED: u64 = 1 << 63;

/// Bit-matching mode for [`EventGroup`] waits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitMode {
    /// Wake when any bit in the mask is set.
    Any,
    /// Wake only when every bit in the mask is set.
    All,
}

/// Failure returned by task-context [`EventGroup`] operations.
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum EventGroupError {
    /// Wait bit masks must be non-zero.
    #[error("event group bit mask must be non-zero")]
    InvalidBits,
    /// Deferred IRQ queue capacity must be at least one entry.
    #[error("event group IRQ queue capacity must be non-zero")]
    InvalidCapacity,
    /// The interruption predicate won cancellation before the bit condition was met.
    #[error("event group wait interrupted")]
    Interrupted,
    /// The absolute deadline expired before the bit condition was met.
    #[error("event group wait timed out")]
    TimedOut,
    /// The scheduler rejected the caller's context or park transaction.
    #[error(transparent)]
    Task(#[from] TaskError),
}

/// Failure returned by nonblocking [`EventGroupIrqQueue::try_set_bits_from_isr`].
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum EventGroupIrqError {
    /// The bounded deferred command ring is full.
    #[error("event group IRQ command queue is full")]
    QueueFull,
    /// The deferred IRQ command queue has been closed.
    #[error("event group IRQ command queue is closed")]
    Closed,
}

/// A 32-bit task-context event group supporting collective broadcast snapshots.
///
/// All matching waiters woken by one [`Self::set_bits`] or [`Self::sync_bits`]
/// call observe the same pre-clear bit snapshot, and any `clear_on_exit` masks
/// from those matched waiters are applied collectively once before unlocking.
///
/// Broadcasting requires task context. Hard-IRQ producers should submit bit
/// updates through [`EventGroupIrqQueue`].
pub struct EventGroup {
    state: RawSpinLock<EventState>,
    waiters: WaitSet,
}

struct EventState {
    bits: u32,
    queued: usize,
}

impl EventState {
    const fn new() -> Self {
        Self { bits: 0, queued: 0 }
    }

    fn cancel(&mut self, node: &Arc<WaitRegistration>) {
        node.unlink();
        self.queued -= 1;
    }
}

impl EventGroup {
    /// Creates a FIFO-ordered event group with all bits cleared.
    pub const fn new() -> Self {
        Self::with_order(WaitOrder::Fifo)
    }

    /// Creates an event group whose broadcast wake order follows `order`.
    pub const fn with_order(order: WaitOrder) -> Self {
        Self {
            state: RawSpinLock::new(EventState::new()),
            waiters: WaitSet::new(order),
        }
    }

    /// Returns the waiter wake order configured for this event group.
    pub fn order(&self) -> WaitOrder {
        self.waiters.order()
    }

    /// Reads the current event bitmask.
    pub fn get_bits(&self) -> u32 {
        self.state.lock_irqsave().bits
    }

    /// Clears `bits` from the event group and returns the previous bitmask.
    pub fn clear_bits(&self, bits: u32) -> Result<u32, EventGroupError> {
        crate::runtime::context::validate_task_context()?;
        let mut state = self.state.lock_irqsave();
        let previous = state.bits;
        state.bits &= !bits;
        Ok(previous)
    }

    /// Sets `bits`, wakes every matching waiter with the pre-clear snapshot,
    /// applies collective clears, and returns the resulting bitmask.
    pub fn set_bits(&self, bits: u32) -> Result<u32, EventGroupError> {
        crate::runtime::context::validate_task_context()?;
        let (resulting_bits, woken) = {
            let mut state = self.state.lock_irqsave();
            let snapshot = state.bits | bits;
            broadcast_locked(&mut state, &self.waiters, snapshot, 0)
        };
        wake_batch_task_context(woken);
        Ok(resulting_bits)
    }

    /// Checks whether `mask` is currently satisfied without blocking.
    ///
    /// When satisfied, returns `Ok(Some(pre_clear_snapshot))` and clears `mask`
    /// if `clear_on_exit` is `true`.
    pub fn try_wait_bits(
        &self,
        mask: u32,
        mode: WaitMode,
        clear_on_exit: bool,
    ) -> Result<Option<u32>, EventGroupError> {
        if mask == 0 {
            return Err(EventGroupError::InvalidBits);
        }
        crate::runtime::context::validate_task_context()?;
        let mut state = self.state.lock_irqsave();
        let snapshot = state.bits;
        if !bits_match(snapshot, mask, mode) {
            return Ok(None);
        }
        if clear_on_exit {
            state.bits = snapshot & !mask;
        }
        Ok(Some(snapshot))
    }

    /// Blocks until `mask` is satisfied under `mode` and returns the pre-clear snapshot.
    pub fn wait_bits(
        &self,
        mask: u32,
        mode: WaitMode,
        clear_on_exit: bool,
    ) -> Result<u32, EventGroupError> {
        self.wait_bits_inner(mask, mode, clear_on_exit, None, || false)
    }

    /// Blocks until `mask` is satisfied or `deadline` expires.
    pub fn wait_bits_until(
        &self,
        mask: u32,
        mode: WaitMode,
        clear_on_exit: bool,
        deadline: MonotonicDeadline,
    ) -> Result<u32, EventGroupError> {
        self.wait_bits_inner(mask, mode, clear_on_exit, Some(deadline), || false)
    }

    /// Blocks until `mask` is satisfied or `interrupted` returns true.
    pub fn wait_bits_interruptible(
        &self,
        mask: u32,
        mode: WaitMode,
        clear_on_exit: bool,
        interrupted: impl FnMut() -> bool,
    ) -> Result<u32, EventGroupError> {
        self.wait_bits_inner(mask, mode, clear_on_exit, None, interrupted)
    }

    /// Atomically sets `bits_to_set` (broadcasting to existing waiters) and waits
    /// for all bits in `bits_to_wait`, clearing `bits_to_wait` on exit.
    ///
    /// This mirrors FreeRTOS `xEventGroupSync` rendezvous barriers with no gap
    /// between setting `bits_to_set` and registering as a waiter.
    pub fn sync_bits(
        &self,
        bits_to_set: u32,
        bits_to_wait: u32,
        deadline: Option<MonotonicDeadline>,
    ) -> Result<u32, EventGroupError> {
        if bits_to_wait == 0 {
            return Err(EventGroupError::InvalidBits);
        }
        current::validate_blocking_context()?;

        let mut node = self
            .waiters
            .prepare(current::current_thread_handle()?.into_wake_handle());
        let park = loop {
            if let Some(error) = cancellation(deadline, false) {
                // Even if the deadline already expired, apply `bits_to_set` so
                // peer rendezvous tasks observe this caller's contribution.
                let _ = self.set_bits(bits_to_set)?;
                return Err(error);
            }
            if let CurrentParkStart::Prepared(park) = current::begin_current_park()? {
                break park;
            }
        };

        node.start(&park);
        node.set_payload(encode_criteria(bits_to_wait, WaitMode::All, true));
        let mut woken = WaitBatch::new();
        let queued = node.publish(&self.state, |state| {
            let snapshot = state.bits | bits_to_set;
            let self_satisfied = bits_match(snapshot, bits_to_wait, WaitMode::All);
            let extra_clear = if self_satisfied { bits_to_wait } else { 0 };
            let (_, batch) = broadcast_locked(state, &self.waiters, snapshot, extra_clear);
            woken = batch;
            if self_satisfied {
                node.set_payload(PAYLOAD_DELIVERED | u64::from(snapshot));
                false
            } else {
                state.queued += 1;
                true
            }
        });
        wake_batch_task_context(woken);
        let queued = match queued {
            Ok(queued) => queued,
            Err(error) => {
                let error = park.cancel().err().unwrap_or(error);
                return Err(error.into());
            }
        };

        let mut registration = EventWaitRegistration {
            group: self,
            node,
            finished: false,
        };
        if !queued {
            park.cancel()?;
            return registration
                .finish(None)
                .expect("satisfied sync_bits must resolve immediately");
        }
        registration.wait(park, deadline, || false)
    }

    fn wait_bits_inner(
        &self,
        mask: u32,
        mode: WaitMode,
        clear_on_exit: bool,
        deadline: Option<MonotonicDeadline>,
        mut interrupted: impl FnMut() -> bool,
    ) -> Result<u32, EventGroupError> {
        if mask == 0 {
            return Err(EventGroupError::InvalidBits);
        }
        current::validate_blocking_context()?;
        if let Some(snapshot) = self.try_wait_bits(mask, mode, clear_on_exit)? {
            return Ok(snapshot);
        }

        let mut node = self
            .waiters
            .prepare(current::current_thread_handle()?.into_wake_handle());
        let park = loop {
            if let Some(error) = cancellation(deadline, interrupted()) {
                return Err(error);
            }
            if let CurrentParkStart::Prepared(park) = current::begin_current_park()? {
                break park;
            }
            if let Some(snapshot) = self.try_wait_bits(mask, mode, clear_on_exit)? {
                return Ok(snapshot);
            }
        };

        node.start(&park);
        node.set_payload(encode_criteria(mask, mode, clear_on_exit));
        let queued = node.publish(&self.state, |state| {
            let snapshot = state.bits;
            if bits_match(snapshot, mask, mode) {
                if clear_on_exit {
                    state.bits = snapshot & !mask;
                }
                node.set_payload(PAYLOAD_DELIVERED | u64::from(snapshot));
                return false;
            }
            state.queued += 1;
            true
        });
        let queued = match queued {
            Ok(queued) => queued,
            Err(error) => {
                let error = park.cancel().err().unwrap_or(error);
                return Err(error.into());
            }
        };

        let mut registration = EventWaitRegistration {
            group: self,
            node,
            finished: false,
        };
        if !queued {
            park.cancel()?;
            return registration
                .finish(None)
                .expect("pre-park satisfied wait_bits must resolve immediately");
        }
        registration.wait(park, deadline, interrupted)
    }
}

impl Default for EventGroup {
    fn default() -> Self {
        Self::new()
    }
}

struct EventWaitRegistration<'a> {
    group: &'a EventGroup,
    node: Arc<WaitRegistration>,
    finished: bool,
}

impl EventWaitRegistration<'_> {
    fn wait(
        &mut self,
        mut park: current::PreparedCurrentPark,
        deadline: Option<MonotonicDeadline>,
        mut interrupted: impl FnMut() -> bool,
    ) -> Result<u32, EventGroupError> {
        loop {
            if let Some(end) = deadline
                && let Err(error) = park.arm_deadline(end)
            {
                let error = park.cancel().err().unwrap_or(error);
                return self
                    .finish(Some(error.into()))
                    .expect("timer failure must resolve event wait");
            }
            let result = park.commit();
            loop {
                let failure = match result {
                    Err(error) => Some(error.into()),
                    Ok(_) => cancellation(deadline, interrupted()),
                };
                if let Some(outcome) = self.finish(failure) {
                    return outcome;
                }
                match current::begin_current_park() {
                    Ok(CurrentParkStart::Notified) => continue,
                    Ok(CurrentParkStart::Prepared(next)) => {
                        park = next;
                        break;
                    }
                    Err(error) => {
                        return self
                            .finish(Some(error.into()))
                            .expect("park failure must resolve event wait");
                    }
                }
            }

            let queued = {
                let _state = self.group.state.lock_irqsave();
                if self.node.queued() {
                    self.node.rearm(park.generation());
                    true
                } else {
                    false
                }
            };
            if !queued {
                park.cancel()?;
                return self
                    .finish(None)
                    .expect("delivered event wait must resolve");
            }
        }
    }

    fn finish(&mut self, failure: Option<EventGroupError>) -> Option<Result<u32, EventGroupError>> {
        let mut state = self.group.state.lock_irqsave();
        let result = if self.node.queued() {
            let error = failure?;
            state.cancel(&self.node);
            Err(error)
        } else {
            let payload = self.node.payload();
            assert_ne!(
                payload & PAYLOAD_DELIVERED,
                0,
                "detached event waiter must carry its pre-clear snapshot"
            );
            Ok((payload & PAYLOAD_MASK_BITS) as u32)
        };
        self.finished = true;
        Some(result)
    }
}

impl Drop for EventWaitRegistration<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let mut state = self.group.state.lock_irqsave();
            if self.node.queued() {
                state.cancel(&self.node);
            }
        }
        self.node.unbind();
    }
}

/// Bounded FIFO command queue deferring hard-IRQ event-bit updates to a task-context service.
///
/// [`Self::try_set_bits_from_isr`] performs zero heap allocations, never sleeps,
/// never mutates the target [`EventGroup`] inside hard IRQ, and returns
/// [`EventGroupIrqError::QueueFull`] on backpressure.
pub struct EventGroupIrqQueue {
    group: Arc<EventGroup>,
    ring: RawSpinLock<IrqCommandRing>,
    wake_cell: IrqWaitCell,
}

struct IrqCommandRing {
    slots: Box<[u32]>,
    head: usize,
    len: usize,
    closed: bool,
}

impl IrqCommandRing {
    fn new(capacity: usize) -> Self {
        Self {
            slots: vec![0u32; capacity].into_boxed_slice(),
            head: 0,
            len: 0,
            closed: false,
        }
    }

    fn push(&mut self, bits: u32) -> Result<(), EventGroupIrqError> {
        if self.closed {
            return Err(EventGroupIrqError::Closed);
        }
        if self.len == self.slots.len() {
            return Err(EventGroupIrqError::QueueFull);
        }
        let tail = (self.head + self.len) % self.slots.len();
        self.slots[tail] = bits;
        self.len += 1;
        Ok(())
    }

    fn pop(&mut self) -> Option<u32> {
        if self.len == 0 {
            return None;
        }
        let bits = self.slots[self.head];
        self.head = (self.head + 1) % self.slots.len();
        self.len -= 1;
        Some(bits)
    }
}

impl EventGroupIrqQueue {
    /// Creates a bounded deferred IRQ publisher targeting `group`.
    pub fn new(group: Arc<EventGroup>, capacity: usize) -> Result<Self, EventGroupError> {
        if capacity == 0 {
            return Err(EventGroupError::InvalidCapacity);
        }
        Ok(Self {
            group,
            ring: RawSpinLock::new(IrqCommandRing::new(capacity)),
            wake_cell: IrqWaitCell::new(),
        })
    }

    /// Returns the fixed capacity of the deferred IRQ command ring.
    pub fn capacity(&self) -> usize {
        self.ring.lock_irqsave().slots.len()
    }

    /// Returns whether [`Self::close`] has been called.
    pub fn is_closed(&self) -> bool {
        self.ring.lock_irqsave().closed
    }

    /// Enqueues `bits` for deferred publication on the target [`EventGroup`].
    ///
    /// Safe in hard-IRQ or task context. When this returns `Ok(())`, the target
    /// [`EventGroup`] bits have not yet been modified; the task-context service
    /// applies queued commands in FIFO enqueue order.
    pub fn try_set_bits_from_isr(&self, bits: u32) -> Result<(), EventGroupIrqError> {
        self.ring.lock_irqsave().push(bits)?;
        self.wake_cell.notify();
        Ok(())
    }

    /// Drains all currently queued IRQ bit commands in FIFO order in task context.
    pub fn drain_pending(&self) -> Result<usize, EventGroupError> {
        crate::runtime::context::validate_task_context()?;
        let mut applied = 0usize;
        while let Some(bits) = self.ring.lock_irqsave().pop() {
            let _ = self.group.set_bits(bits)?;
            applied += 1;
        }
        Ok(applied)
    }

    /// Closes admission of new IRQ commands and wakes the service thread to drain in-flight items.
    pub fn close(&self) {
        self.ring.lock_irqsave().closed = true;
        self.wake_cell.notify();
    }

    /// Runs the dedicated task-context service loop until [`Self::close`] is called
    /// and every in-flight queued command has been applied in FIFO order.
    pub fn run_service(&self) -> Result<(), EventGroupError> {
        current::validate_blocking_context()?;
        let waiter = IrqWorkerWaiter::new(current::current_thread_handle()?.wake_handle());
        loop {
            let _ = self.drain_pending()?;
            {
                let ring = self.ring.lock_irqsave();
                if ring.closed && ring.len == 0 {
                    return Ok(());
                }
            }
            waiter.wait(&self.wake_cell)?;
        }
    }
}

fn encode_criteria(mask: u32, mode: WaitMode, clear_on_exit: bool) -> u64 {
    let mut encoded = u64::from(mask);
    if mode == WaitMode::All {
        encoded |= PAYLOAD_WAIT_ALL;
    }
    if clear_on_exit {
        encoded |= PAYLOAD_CLEAR_ON_EXIT;
    }
    encoded
}

fn bits_match(bits: u32, mask: u32, mode: WaitMode) -> bool {
    match mode {
        WaitMode::Any => bits & mask != 0,
        WaitMode::All => bits & mask == mask,
    }
}

fn criteria_matches(snapshot: u32, encoded: u64) -> bool {
    let mask = (encoded & PAYLOAD_MASK_BITS) as u32;
    let mode = if encoded & PAYLOAD_WAIT_ALL != 0 {
        WaitMode::All
    } else {
        WaitMode::Any
    };
    bits_match(snapshot, mask, mode)
}

fn broadcast_locked(
    state: &mut EventState,
    waiters: &WaitSet,
    snapshot: u32,
    extra_clear: u32,
) -> (u32, WaitBatch) {
    let mut clear_mask = extra_clear;
    let mut woken = WaitBatch::new();
    if state.queued > 0 {
        let frontier = waiters.frontier();
        while let Some(node) = waiters.pop_matching(frontier, |candidate| {
            criteria_matches(snapshot, candidate.payload())
        }) {
            let encoded = node.payload();
            if encoded & PAYLOAD_CLEAR_ON_EXIT != 0 {
                clear_mask |= (encoded & PAYLOAD_MASK_BITS) as u32;
            }
            node.set_payload(PAYLOAD_DELIVERED | u64::from(snapshot));
            state.queued -= 1;
            woken.push_back(node);
        }
    }
    state.bits = snapshot & !clear_mask;
    (state.bits, woken)
}

fn wake_batch_task_context(mut woken: WaitBatch) {
    let Some(first) = woken.pop_front() else {
        return;
    };
    let system = runtime_task_system().expect("registered event waiter has a live scheduler");
    system.wake_park_generation(&first.wake.core, first.generation());
    while let Some(node) = woken.pop_front() {
        system.wake_park_generation(&node.wake.core, node.generation());
    }
}

fn cancellation(deadline: Option<MonotonicDeadline>, interrupted: bool) -> Option<EventGroupError> {
    if interrupted {
        Some(EventGroupError::Interrupted)
    } else if deadline.is_some_and(|end| task_runtime::monotonic_now().reached(end)) {
        Some(EventGroupError::TimedOut)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn criteria_encoding_and_matching_cover_any_and_all() {
        let all_clear = encode_criteria(0b0101, WaitMode::All, true);
        assert!(!criteria_matches(0b0001, all_clear));
        assert!(criteria_matches(0b0111, all_clear));
        assert_ne!(all_clear & PAYLOAD_CLEAR_ON_EXIT, 0);

        let any_keep = encode_criteria(0b1010, WaitMode::Any, false);
        assert!(!criteria_matches(0b0101, any_keep));
        assert!(criteria_matches(0b0010, any_keep));
        assert_eq!(any_keep & PAYLOAD_CLEAR_ON_EXIT, 0);
    }

    #[test]
    fn irq_command_ring_enforces_fifo_capacity_and_close() {
        assert_eq!(
            EventGroupIrqQueue::new(Arc::new(EventGroup::new()), 0).err(),
            Some(EventGroupError::InvalidCapacity)
        );

        let mut ring = IrqCommandRing::new(2);
        assert_eq!(ring.pop(), None);
        assert_eq!(ring.push(0b0001), Ok(()));
        assert_eq!(ring.push(0b0010), Ok(()));
        assert_eq!(ring.push(0b0100), Err(EventGroupIrqError::QueueFull));

        assert_eq!(ring.pop(), Some(0b0001));
        assert_eq!(ring.push(0b0100), Ok(()));
        ring.closed = true;
        assert_eq!(ring.push(0b1000), Err(EventGroupIrqError::Closed));

        // In-flight queued items still drain in FIFO order after close.
        assert_eq!(ring.pop(), Some(0b0010));
        assert_eq!(ring.pop(), Some(0b0100));
        assert_eq!(ring.pop(), None);
    }
}
