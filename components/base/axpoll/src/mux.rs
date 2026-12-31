//! Candidate queues for persistent readiness multiplexers.

pub(crate) mod slots;

use alloc::sync::{Arc, Weak};
use core::{
    future::poll_fn,
    task::{Poll, Waker},
};

use ax_sync::RawSpinLock;

use self::slots::{Slots, Spare};
use crate::{ArmError, IoEvents, Notify, Query, Receipt, Role, Source, Subscription};

const READABLE: IoEvents = IoEvents::IN.union(IoEvents::RDNORM);

/// Opaque identity scoped to one queue, including the slot incarnation.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WatchId {
    index: usize,
    generation: u64,
}

/// A candidate list, not a cache of the underlying readiness snapshots.
///
/// The owner serializes control changes and scans. Source notifications can
/// race both. No subscription or file reference is held under the list lock.
pub struct ReadyQueue {
    state: RawSpinLock<State>,
    consumers: Source,
    observers: Source,
    temporary: Source,
}

/// One exclusive wait attempt. Resolve the race with a deadline by calling
/// [`Waiter::withdraw`] after the executor returns, before scanning again.
#[must_use]
pub struct Waiter<'a> {
    queue: &'a ReadyQueue,
    armed: Option<(Arc<Waker>, Subscription)>,
}

struct Endpoint {
    queue: Weak<ReadyQueue>,
    id: WatchId,
}

/// A claimed candidate. Dropping without a decision restores the front.
#[must_use]
pub struct Delivery<'a> {
    queue: &'a ReadyQueue,
    id: WatchId,
    remaining: usize,
    finished: bool,
}

#[derive(Default)]
struct State {
    slots: Slots<Slot>,
    free: Option<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    count: usize,
    claimed: usize,
}

struct Slot {
    generation: u64,
    mask: IoEvents,
    edge: bool,
    oneshot: bool,
    phase: Phase,
    // A MOD probes without a short lock. Keep the old registration live
    // until the probe succeeds, recording notifications for the new mask.
    updating: Option<IoEvents>,
    prev: Option<usize>,
    // Also links vacant slots on the free list.
    next: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Vacant,
    Arming { pending: bool },
    Idle,
    Queued { wake_on_activate: bool },
    Claimed { again: bool },
    Disabled,
}

impl ReadyQueue {
    /// Creates an empty instance.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: RawSpinLock::new_initialized(State::default()),
            consumers: Source::new(),
            observers: Source::new(),
            temporary: Source::new(),
        })
    }

    /// Reserves a dormant watch before attaching any source subscriptions.
    pub fn insert(&self, mask: IoEvents, edge: bool, oneshot: bool) -> Result<WatchId, ArmError> {
        let mut spare = Spare::new();
        loop {
            let mut state = self.state.lock();
            if let Some(index) = state.free {
                state.free = state.slots[index].next;
                let generation = state.slots[index].generation;
                state.slots[index] = Slot::new(generation, mask, edge, oneshot);
                return Ok(WatchId { index, generation });
            }

            if let Err(index) = state.slots.ensure_room(&mut spare) {
                drop(state);
                spare.prepare(index)?;
                continue;
            }
            let index = state.slots.push(Slot::new(0, mask, edge, oneshot));
            return Ok(WatchId {
                index,
                generation: 0,
            });
        }
    }

    /// Returns a callback that cannot keep this instance alive.
    pub fn target(self: &Arc<Self>, id: WatchId) -> Arc<dyn Notify> {
        Arc::new(Endpoint {
            queue: Arc::downgrade(self),
            id,
        })
    }

    /// Publishes a snapshot together with any racing source notifications.
    pub fn activate(&self, id: WatchId, ready: IoEvents) {
        self.activate_with(id, ready, || {});
    }

    /// Runs `unlock` exactly once after releasing the candidate lock and before
    /// dispatching any activation wake, even if the watch is stale or idle.
    pub fn activate_with(&self, id: WatchId, ready: IoEvents, unlock: impl FnOnce()) {
        let wake = self.state.lock().activate(id, ready);
        unlock();
        if wake {
            self.signal(false);
        }
    }

    /// Recheck under the owner control mutex, never under the queue lock.
    /// A failed probe leaves the original mask, phase and queue links intact.
    /// On success publish the new data and pass the result to [`Self::activate`].
    pub fn modify<E>(
        &self,
        id: WatchId,
        mask: IoEvents,
        edge: bool,
        oneshot: bool,
        probe: impl FnOnce() -> Result<IoEvents, E>,
    ) -> Result<IoEvents, E> {
        {
            let mut state = self.state.lock();
            let Some(slot) = state.lookup(id) else {
                return Ok(IoEvents::empty());
            };
            slot.updating = Some(IoEvents::empty());
        }
        let snapshot = probe();
        let mut state = self.state.lock();
        let Some(slot) = state.lookup(id) else {
            return snapshot;
        };
        let pending = slot.updating.take().expect("serialized MOD");
        let ready = snapshot?;
        slot.mask = mask;
        slot.edge = edge;
        slot.oneshot = oneshot;
        if let Phase::Queued { wake_on_activate } = &mut slot.phase {
            // Keep the FIFO position even if the new snapshot is stale.
            // Only a producer skipped by the old mask can owe a wake.
            *wake_on_activate = mask.intersects(pending);
        } else {
            slot.phase = Phase::Arming { pending: false };
        }
        Ok(ready | pending)
    }

    /// Invalidates the endpoint before the caller releases the subscriptions.
    pub fn remove(&self, id: WatchId) {
        let mut state = self.state.lock();
        let Some(slot) = state.lookup(id) else {
            return;
        };
        if matches!(slot.phase, Phase::Claimed { .. }) {
            state.claimed -= 1;
        }
        state.unlink(id.index);
        let free = state.free;
        let slot = &mut state.slots[id.index];
        slot.phase = Phase::Vacant;
        // Never wrap a generation back to a potentially live endpoint.
        if let Some(next) = id.generation.checked_add(1) {
            slot.generation = next;
            slot.next = free;
            state.free = Some(id.index);
        }
    }

    /// Returns the current scan budget, excluding in-flight candidates.
    pub fn len(&self) -> usize {
        self.state.lock().count
    }

    /// Returns whether no candidate is available to claim.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether a waiter must recheck under the owner's scan mutex.
    /// A probe may restore the only candidate without a new notification.
    pub fn has_candidates(&self) -> bool {
        let state = self.state.lock();
        state.count != 0 || state.claimed != 0
    }

    /// Begin a scan bounded by the current queue length. Each continuation
    /// completes exactly one candidate before claiming the next one.
    pub fn claim(&self) -> Option<Delivery<'_>> {
        let mut state = self.state.lock();
        let budget = state.count;
        state.claim(self, budget)
    }

    /// Prepare a direct waiter without allocating until the first pending poll.
    pub fn waiter(&self) -> Waiter<'_> {
        Waiter {
            queue: self,
            armed: None,
        }
    }

    /// Registers interest in this instance before the caller probes its list.
    pub fn watch(&self, q: &mut Query<'_>) {
        let source = if matches!(q.role(), Role::Consumer) {
            &self.consumers
        } else if q.is_persistent() {
            &self.observers
        } else {
            &self.temporary
        };
        q.watch(source, READABLE);
    }

    /// Hands off remaining work after a scan without synthesizing a nested edge.
    pub fn wake_next(&self) {
        if !self.is_empty() {
            self.consumers.notify(READABLE);
            self.temporary.notify(READABLE);
        }
    }
}

impl Waiter<'_> {
    /// Wait for selection or a candidate published across registration.
    /// The caller revalidates candidates; another task may already own them.
    pub async fn wait(&mut self) -> Result<(), ArmError> {
        poll_fn(|cx| {
            if self.queue.has_candidates() {
                return Poll::Ready(Ok(()));
            }
            if let Some((owner, lease)) = &self.armed {
                if lease.was_notified() {
                    return Poll::Ready(Ok(()));
                }
                if owner.will_wake(cx.waker()) {
                    return Poll::Pending;
                }
                if self.retire() {
                    return Poll::Ready(Ok(()));
                }
            }
            let target = Arc::try_new(cx.waker().clone()).map_err(|_| ArmError)?;
            let lease = self
                .queue
                .consumers
                .subscribe(READABLE, Role::Consumer, target.clone())?;
            self.armed = Some((target, lease));
            if self.queue.has_candidates() {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await
    }

    /// True if selection won, even if the timer fired before the wake arrived.
    pub fn withdraw(mut self) -> bool {
        self.retire()
    }

    fn retire(&mut self) -> bool {
        self.armed.take().is_some_and(|(_, lease)| lease.withdraw())
    }
}

impl Notify for Endpoint {
    fn notify(&self, events: IoEvents, sync: bool) -> Receipt {
        let Some(queue) = self.queue.upgrade() else {
            return Receipt::Stale;
        };
        let mut state = queue.state.lock();
        let Some(slot) = state.lookup(self.id) else {
            return Receipt::Stale;
        };
        let matches = slot.mask.intersects(events);
        if let Some(pending) = &mut slot.updating
            && (!matches || slot.phase == Phase::Disabled)
        {
            *pending |= events;
        }
        if !matches {
            return Receipt::Skipped;
        }
        match &mut slot.phase {
            Phase::Vacant | Phase::Disabled => return Receipt::Skipped,
            Phase::Arming { pending } => {
                *pending = true;
                return Receipt::Skipped;
            }
            Phase::Idle => state.enqueue(self.id.index, false),
            Phase::Queued { .. } => {}
            Phase::Claimed { again } => *again = true,
        }
        drop(state);
        // A repeated producer edge is meaningful even for an existing candidate.
        queue.signal(sync)
    }
}

impl ReadyQueue {
    fn signal(&self, sync: bool) -> Receipt {
        let notify = |source: &Source| {
            if sync {
                source.notify_sync(READABLE)
            } else {
                source.notify(READABLE)
            }
        };
        let delivered = notify(&self.consumers);
        notify(&self.temporary);
        notify(&self.observers);
        if delivered != 0 {
            Receipt::Delivered
        } else {
            Receipt::Skipped
        }
    }
}

impl<'a> Delivery<'a> {
    /// Identifies the entry to revalidate.
    pub fn id(&self) -> WatchId {
        self.id
    }

    /// Upper bound on further candidates in this scan, excluding this one.
    pub fn remaining(&self) -> usize {
        self.remaining
    }

    /// Completes a successful copy, applying one-shot and trigger policy.
    pub fn commit(mut self) {
        let _ = self.finish(true, false);
    }

    /// Commit the copied event and take the next candidate under one lock.
    pub fn commit_next(mut self) -> Option<Self> {
        self.finish(true, true)
    }

    /// Reject a stale snapshot, retaining a racing notification, and continue.
    pub fn discard_next(mut self) -> Option<Self> {
        self.finish(false, true)
    }

    fn finish(&mut self, copied: bool, advance: bool) -> Option<Delivery<'a>> {
        self.finished = true;
        let mut state = self.queue.state.lock();
        let again = state.release_claim(self.id)?;
        let slot = &mut state.slots[self.id.index];
        if copied && slot.oneshot {
            slot.phase = Phase::Disabled;
        } else if again || (copied && !slot.edge) {
            state.enqueue(self.id.index, false);
        } else {
            slot.phase = Phase::Idle;
        }
        if advance {
            state.claim(self.queue, self.remaining)
        } else {
            None
        }
    }
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut state = self.queue.state.lock();
        if state.release_claim(self.id).is_some() {
            state.enqueue(self.id.index, true);
        }
    }
}

impl Slot {
    fn new(generation: u64, mask: IoEvents, edge: bool, oneshot: bool) -> Self {
        Self {
            generation,
            mask,
            edge,
            oneshot,
            phase: Phase::Arming { pending: false },
            updating: None,
            prev: None,
            next: None,
        }
    }
}

impl State {
    fn activate(&mut self, id: WatchId, ready: IoEvents) -> bool {
        let Some(slot) = self.lookup(id) else {
            return false;
        };
        if let Phase::Queued { wake_on_activate } = &mut slot.phase {
            return core::mem::take(wake_on_activate);
        }
        let Phase::Arming { pending } = slot.phase else {
            return false;
        };
        slot.phase = Phase::Idle;
        let wake = pending || slot.mask.intersects(ready);
        if wake {
            self.enqueue(id.index, false);
        }
        wake
    }

    fn claim<'a>(&mut self, queue: &'a ReadyQueue, budget: usize) -> Option<Delivery<'a>> {
        let remaining = budget.checked_sub(1)?;
        let index = self.head?;
        self.unlink(index);
        self.claimed += 1;
        let slot = &mut self.slots[index];
        slot.phase = Phase::Claimed { again: false };
        Some(Delivery {
            queue,
            id: WatchId {
                index,
                generation: slot.generation,
            },
            remaining,
            finished: false,
        })
    }

    fn release_claim(&mut self, id: WatchId) -> Option<bool> {
        let Phase::Claimed { again } = self.lookup(id)?.phase else {
            return None;
        };
        self.claimed -= 1;
        Some(again)
    }

    fn lookup(&mut self, id: WatchId) -> Option<&mut Slot> {
        let slot = self.slots.get_mut(id.index)?;
        (slot.generation == id.generation && slot.phase != Phase::Vacant).then_some(slot)
    }

    fn enqueue(&mut self, index: usize, front: bool) {
        let (prev, next) = if front {
            (None, self.head)
        } else {
            (self.tail, None)
        };
        let slot = &mut self.slots[index];
        slot.phase = Phase::Queued {
            wake_on_activate: false,
        };
        slot.prev = prev;
        slot.next = next;
        if let Some(i) = prev {
            self.slots[i].next = Some(index);
        } else {
            self.head = Some(index);
        }
        if let Some(i) = next {
            self.slots[i].prev = Some(index);
        } else {
            self.tail = Some(index);
        }
        self.count += 1;
    }

    fn unlink(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        if !matches!(slot.phase, Phase::Queued { .. }) {
            return;
        }
        slot.phase = Phase::Idle;
        let (prev, next) = (slot.prev.take(), slot.next.take());
        if let Some(i) = prev {
            self.slots[i].next = next;
        } else {
            self.head = next;
        }
        if let Some(i) = next {
            self.slots[i].prev = prev;
        } else {
            self.tail = prev;
        }
        self.count -= 1;
    }
}
