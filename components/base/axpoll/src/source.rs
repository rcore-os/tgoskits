//! FIFO queues indexed by stable slot numbers, never by movable addresses.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};

use ax_lazyinit::OnceLock;
use ax_sync::RawSpinLock;

use crate::{
    ArmError, IoEvents, Notify, Receipt, Role,
    mux::slots::{Slots, Spare},
};

/// Stable rendezvous point. Publish state and release producer locks before
/// dispatching in task or deferred context. Publish terminal events explicitly.
pub struct Source(OnceLock<Arc<RawSpinLock<Queue>>>);

/// Successfully delivered notifications by selection policy.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotifyStats {
    /// Shared observers reached.
    pub shared: usize,
    /// Competing observers reached.
    pub exclusive_observers: usize,
    /// Direct consumers reached.
    pub consumers: usize,
}

/// Exact cancellation handle; callbacks already in progress may complete.
#[must_use = "dropping the subscription cancels it"]
pub struct Subscription {
    queue: Arc<RawSpinLock<Queue>>,
    index: usize,
    entry: Arc<Entry>,
}

struct Entry {
    events: IoEvents,
    role: Role,
    target: Arc<dyn Notify>,
    // Selection and withdrawal must participate in one modification order:
    // two independent flags let timeout and the producer both claim a wake.
    state: AtomicU8,
}

const SELECTED: u8 = 1;
const RETIRED: u8 = 2;

impl Default for Source {
    fn default() -> Self {
        Self::new()
    }
}

impl Source {
    /// Create an empty source without allocating storage.
    pub const fn new() -> Self {
        Self(OnceLock::new())
    }

    /// Notify matching observers and up to one consumer. Return total deliveries.
    pub fn notify(&self, events: IoEvents) -> usize {
        self.notify_stats(events, false, false).total()
    }

    /// As [`Self::notify`], with a synchronous wake hint.
    pub fn notify_sync(&self, events: IoEvents) -> usize {
        self.notify_stats(events, true, false).total()
    }

    /// Broadcast a permanent transition without per-role limits.
    pub fn notify_all(&self, events: IoEvents) -> usize {
        self.notify_stats(events, false, true).total()
    }

    /// Dispatch one transaction, counting actual deliveries by role.
    /// Registrations added during dispatch are outside its initial boundary.
    pub fn notify_stats(&self, events: IoEvents, sync: bool, all: bool) -> NotifyStats {
        let Some(queue) = self.0.get().filter(|_| !events.is_empty()) else {
            return NotifyStats::default();
        };
        let state = queue.lock();
        let boundary = state.sequence;
        let populated = state.lists.each_ref().map(|list| list.head.is_some());
        // Only the first populated role collects under the snapshot lock.
        let mut snapshot = Some(state);
        let mut dispatch = |role: Role| {
            if !populated[role as usize] {
                return 0;
            }
            let mut cursor = Cursor {
                queue,
                role,
                boundary,
                bookmark: None,
            };
            let mut batch = [const { None }; BATCH];
            {
                let mut state = snapshot.take().unwrap_or_else(|| queue.lock());
                cursor.collect(&mut state, events, &mut batch);
            }
            cursor.dispatch(batch, events, sync, all)
        };
        NotifyStats {
            shared: dispatch(Role::Shared),
            exclusive_observers: dispatch(Role::ExclusiveObserver),
            consumers: dispatch(Role::Consumer),
        }
    }

    /// Publish one subscription and return its cancellation handle.
    pub fn subscribe(
        &self,
        events: IoEvents,
        role: Role,
        target: Arc<dyn Notify>,
    ) -> Result<Subscription, ArmError> {
        let queue = self
            .0
            .get_or_try_init(|| Arc::try_new(RawSpinLock::new(Queue::default())))
            .map_err(|_| ArmError)?;
        let entry = Arc::try_new(Entry {
            events,
            role,
            target,
            state: AtomicU8::new(0),
        })
        .map_err(|_| ArmError)?;
        let index = Queue::insert(queue, &entry)?;
        Ok(Subscription {
            queue: queue.clone(),
            index,
            entry,
        })
    }
}

impl NotifyStats {
    /// Sum of all successful deliveries.
    pub fn total(self) -> usize {
        self.shared + self.exclusive_observers + self.consumers
    }
}

impl Subscription {
    /// Whether this lease has been notified. For consumers, selection is
    /// published before waking so the resumed waiter can hand off readiness.
    pub fn was_notified(&self) -> bool {
        self.entry.state.load(Ordering::Acquire) & SELECTED != 0
    }

    // Only mux waiters use this: their waker always accepts a selection.
    pub(crate) fn withdraw(self) -> bool {
        self.entry.cancel(&self.queue, self.index) & SELECTED != 0
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.entry.cancel(&self.queue, self.index);
    }
}

const BATCH: usize = 16;
type Batch = [Option<(usize, Arc<Entry>)>; BATCH];

struct Cursor<'a> {
    queue: &'a RawSpinLock<Queue>,
    role: Role,
    boundary: u64,
    bookmark: Option<usize>,
}

impl Cursor<'_> {
    fn dispatch(&mut self, mut batch: Batch, events: IoEvents, sync: bool, all: bool) -> usize {
        let mut delivered = 0;
        loop {
            for (index, entry) in batch.into_iter().flatten() {
                if entry.deliver(self.queue, index, events, sync) {
                    delivered += 1;
                    if !all && self.role != Role::Shared {
                        return delivered;
                    }
                }
            }
            if self.bookmark.is_none() {
                return delivered;
            }
            batch = [const { None }; BATCH];
            self.collect(&mut self.queue.lock(), events, &mut batch);
        }
    }

    // Bound lock time by scanned slots, not just by matching entries.
    // Pin the last slot so even cancellation of an entire batch cannot
    // invalidate the continuation or force a rescan from the head.
    fn collect(&mut self, queue: &mut Queue, events: IoEvents, batch: &mut Batch) {
        let mut next = match self.bookmark.take() {
            Some(index) => {
                let next = queue.slots[index].next;
                queue.unpin(index, self.role);
                next
            }
            None => queue.lists[self.role as usize].head,
        };
        let mut last = None;
        for candidate in batch {
            let Some(index) = next else {
                return;
            };
            let slot = &mut queue.slots[index];
            if slot.sequence > self.boundary {
                return;
            }
            if let Some(entry) = &slot.entry
                && entry.events.intersects(events)
            {
                *candidate = Some((index, entry.clone()));
            }
            next = slot.next;
            last = Some(index);
        }
        if let Some(index) = last.filter(|_| next.is_some()) {
            queue.slots[index].pins += 1;
            self.bookmark = Some(index);
        }
    }
}

impl Drop for Cursor<'_> {
    fn drop(&mut self) {
        if let Some(index) = self.bookmark {
            self.queue.lock().unpin(index, self.role);
        }
    }
}

impl Entry {
    fn deliver(
        &self,
        queue: &RawSpinLock<Queue>,
        index: usize,
        events: IoEvents,
        sync: bool,
    ) -> bool {
        let consumer = self.role == Role::Consumer;
        if consumer {
            if self
                .state
                .compare_exchange(0, SELECTED, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return false;
            }
        } else if self.state.load(Ordering::Acquire) & RETIRED != 0 {
            return false;
        }

        match self.target.notify(events & self.events, sync) {
            Receipt::Delivered => {
                if consumer {
                    self.cancel(queue, index);
                } else {
                    self.state.fetch_or(SELECTED, Ordering::Release);
                }
                true
            }
            Receipt::Stale => {
                if consumer {
                    // A reservation is not a delivery. Retire and revoke it
                    // together so no producer can select this stale entry again.
                    let prior = self.state.swap(RETIRED, Ordering::AcqRel);
                    self.unlink(queue, index, prior);
                } else {
                    self.cancel(queue, index);
                }
                false
            }
            Receipt::Skipped => {
                if consumer {
                    self.state.fetch_and(!SELECTED, Ordering::Release);
                }
                false
            }
        }
    }

    fn cancel(&self, queue: &RawSpinLock<Queue>, index: usize) -> u8 {
        let prior = self.state.fetch_or(RETIRED, Ordering::AcqRel);
        self.unlink(queue, index, prior);
        prior
    }

    fn unlink(&self, queue: &RawSpinLock<Queue>, index: usize, prior: u8) {
        if prior & RETIRED != 0 {
            return;
        }
        // Exactly one canceller owns removal; stale batches retain the old
        // Entry, never authority over a subsequent occupant of this slot.
        let detached = {
            let mut queue = queue.lock();
            let entry = queue.slots[index].entry.take();
            if queue.slots[index].pins == 0 {
                queue.unlink(index, self.role);
            }
            entry
        };
        drop(detached);
    }
}

#[derive(Default)]
struct Queue {
    slots: Slots<Slot>,
    free: Option<usize>,
    lists: [List; 3],
    sequence: u64,
}

#[derive(Default)]
struct List {
    head: Option<usize>,
    tail: Option<usize>,
}

#[derive(Default)]
struct Slot {
    prev: Option<usize>,
    next: Option<usize>,
    pins: usize,
    sequence: u64,
    entry: Option<Arc<Entry>>,
}

impl Queue {
    fn insert(lock: &RawSpinLock<Self>, entry: &Arc<Entry>) -> Result<usize, ArmError> {
        // Recheck after allocating a segment outside the raw lock; another
        // producer may already have grown the arena or returned a slot.
        let mut spare = Spare::new();
        loop {
            let mut queue = lock.lock();
            let index = if let Some(index) = queue.free {
                queue.free = queue.slots[index].next.take();
                index
            } else {
                if let Err(index) = queue.slots.ensure_room(&mut spare) {
                    drop(queue);
                    spare.prepare(index)?;
                    continue;
                }
                queue.slots.push(Slot::default())
            };
            queue.publish(index, entry.clone());
            return Ok(index);
        }
    }

    fn publish(&mut self, index: usize, entry: Arc<Entry>) {
        self.sequence = self
            .sequence
            .checked_add(1)
            .expect("source sequence exhausted");
        let list = &mut self.lists[entry.role as usize];
        if let Some(tail) = list.tail {
            self.slots[tail].next = Some(index);
        } else {
            list.head = Some(index);
        }
        let slot = &mut self.slots[index];
        slot.prev = list.tail.replace(index);
        slot.sequence = self.sequence;
        slot.entry = Some(entry);
    }

    fn unpin(&mut self, index: usize, role: Role) {
        let slot = &mut self.slots[index];
        slot.pins -= 1;
        if slot.pins == 0 && slot.entry.is_none() {
            self.unlink(index, role);
        }
    }

    fn unlink(&mut self, index: usize, role: Role) {
        let list = &mut self.lists[role as usize];
        let prev = self.slots[index].prev.take();
        let next = self.slots[index].next;
        if let Some(prev) = prev {
            self.slots[prev].next = next;
        } else {
            list.head = next;
        }
        if let Some(next) = next {
            self.slots[next].prev = prev;
        } else {
            list.tail = prev;
        }
        self.slots[index].next = self.free.replace(index);
    }
}
