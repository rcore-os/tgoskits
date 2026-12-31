use alloc::sync::{Arc, Weak};
use core::{
    fmt,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};

use intrusive_collections::{
    LinkedList, LinkedListAtomicLink, RBTreeAtomicLink, intrusive_adapter,
};

use super::{
    WaitOrder,
    index::{CachedKey, Index},
};
use crate::{
    runtime::{TaskSystem, lock::RawTicketLock},
    sync::RawSpinLock,
    thread::{
        SchedulingUrgency, TaskError, ThreadWakeHandle, WaitWakeClaim, WaitWakeDelivery,
        current::PreparedCurrentPark,
    },
};

type Owner = Arc<RawTicketLock<Index>>;

/// Only Priority registrations participate in scheduler publication. The
/// task holds the strong reference through unbind. A scheduler back edge
/// must not keep a wake capability (and its own ThreadCore) alive.
#[derive(Default)]
pub(crate) struct WaitBinding(Option<Weak<WaitRegistration>>);
impl fmt::Debug for WaitBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaitBinding")
            .field("bound", &self.0.is_some())
            .finish()
    }
}
impl WaitBinding {
    pub(crate) fn registration(&self) -> Option<Arc<WaitRegistration>> {
        self.0.as_ref()?.upgrade()
    }
}

/// The index is allocated only on first contention. Its Arc, unlike the
/// containing semaphore or queue, remains stable if the object moves.
pub(in crate::sync) struct WaitSet {
    order: WaitOrder,
    index: RawSpinLock<Option<Owner>>,
}
impl fmt::Debug for WaitSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaitSet")
            .field("order", &self.order)
            .finish_non_exhaustive()
    }
}
impl WaitSet {
    pub(in crate::sync) const fn new(order: WaitOrder) -> Self {
        Self {
            order,
            index: RawSpinLock::new(None),
        }
    }
    pub(in crate::sync) fn order(&self) -> WaitOrder {
        self.order
    }
    fn owner(&self) -> Owner {
        if let Some(owner) = self.index.lock_irqsave().as_ref() {
            return owner.clone();
        }
        let candidate = Arc::new(RawTicketLock::new(Index::new(self.order)));
        let mut slot = self.index.lock_irqsave();
        slot.get_or_insert_with(|| candidate.clone()).clone()
    }
    pub(in crate::sync) fn prepare(&self, wake: ThreadWakeHandle) -> Arc<WaitRegistration> {
        Arc::new(WaitRegistration {
            owner: self.owner(),
            order: self.order,
            arrival: LinkedListAtomicLink::new(),
            priority: RBTreeAtomicLink::new(),
            key: CachedKey::default(),
            claim: WaitWakeClaim::new(wake.thread_id(), 0),
            wake,
            generation: AtomicU64::new(0),
            reclaim: LinkedListAtomicLink::new(),
            retry_delivery: AtomicBool::new(false),
            #[cfg(feature = "fault-injection")]
            reclaim_probe: None,
        })
    }
    pub(in crate::sync) fn pop(&self, broadcast: Option<u64>) -> Option<Arc<WaitRegistration>> {
        let slot = self.index.lock_irqsave();
        slot.as_ref()?.lock().pop(broadcast)
    }
    pub(in crate::sync) fn frontier(&self) -> u64 {
        self.index
            .lock_irqsave()
            .as_ref()
            .map_or(0, |index| index.lock().frontier())
    }
}

pub(crate) struct WaitRegistration {
    owner: Owner,
    order: WaitOrder,
    pub(super) arrival: LinkedListAtomicLink,
    pub(super) priority: RBTreeAtomicLink,
    pub(super) key: CachedKey,
    pub(in crate::sync) wake: ThreadWakeHandle,
    pub(in crate::sync) claim: WaitWakeClaim,
    generation: AtomicU64,
    reclaim: LinkedListAtomicLink,
    // Published through the retirement queue lock. Only the producer and
    // the reaper access this flag, never the task reusing a registration.
    retry_delivery: AtomicBool,
    #[cfg(feature = "fault-injection")]
    pub(in crate::sync) reclaim_probe: Option<Arc<ReclaimProbe>>,
}

impl WaitRegistration {
    /// Keep selection excluded until the scheduler commits the even sequence.
    pub(crate) fn rekey(self: &Arc<Self>, urgency: SchedulingUrgency) -> impl Drop + '_ {
        let mut index = self.owner.lock();
        index.rekey(self, urgency);
        index
    }

    pub(in crate::sync) fn start(self: &mut Arc<Self>, park: &PreparedCurrentPark) {
        let node = Arc::get_mut(self).expect("unpublished wait registration");
        node.claim = WaitWakeClaim::new(park.thread_id(), park.generation());
        node.rearm(park.generation());
    }
    pub(in crate::sync) fn generation(&self) -> u64 {
        self.generation.load(Relaxed)
    }
    pub(in crate::sync) fn rearm(&self, generation: u64) {
        self.generation.store(generation, Relaxed);
    }
    pub(in crate::sync) fn queued(&self) -> bool {
        self.arrival.is_linked()
    }
    // The object transaction must never invoke a scheduler callback. Take the
    // reverse binding first, then acquire the object and finally the index.
    pub(in crate::sync) fn publish<T>(
        self: &Arc<Self>,
        object: &RawSpinLock<T>,
        accept: impl FnOnce(&mut T) -> bool,
    ) -> Result<bool, TaskError> {
        let core = &self.wake.core;
        let mut binding = (self.order == WaitOrder::Priority).then(|| {
            core.wait_binding
                .lock(crate::runtime::IrqGuardSource::ExplicitScope)
        });
        let urgency = if binding.is_some() {
            Some(
                core.bound_wait_urgency()
                    .ok_or(TaskError::InvalidConfiguration)?,
            )
        } else {
            None
        };
        let mut state = object.lock_irqsave();
        if !accept(&mut state) {
            return Ok(false);
        }
        if let Some(binding) = binding.as_mut() {
            assert!(
                binding
                    .0
                    .as_ref()
                    .is_none_or(|n| n.as_ptr() == Arc::as_ptr(self))
            );
            binding.0 = Some(Arc::downgrade(self));
        }
        self.owner.lock().insert(self, urgency);
        Ok(true)
    }
    /// Caller holds the object lock with interrupts disabled.
    pub(in crate::sync) fn unlink(self: &Arc<Self>) {
        self.owner.lock().remove(self);
    }
    pub(in crate::sync) fn unbind(self: &Arc<Self>) {
        if self.order == WaitOrder::Priority {
            let mut binding = self
                .wake
                .core
                .wait_binding
                .lock(crate::runtime::IrqGuardSource::ExplicitScope);
            if binding
                .0
                .as_ref()
                .is_some_and(|node| node.as_ptr() == Arc::as_ptr(self))
            {
                binding.0 = None;
            }
        }
    }
}

/// Hold a selected reference in the reaper without stalling the IRQ handler.
#[cfg(feature = "fault-injection")]
#[derive(Debug, Default)]
pub(in crate::sync) struct ReclaimProbe {
    pub(in crate::sync) hold: AtomicBool,
    pub(in crate::sync) queued: AtomicBool,
    pub(in crate::sync) dropped_in_task: AtomicBool,
}

#[cfg(feature = "fault-injection")]
impl Drop for WaitRegistration {
    fn drop(&mut self) {
        if let Some(probe) = &self.reclaim_probe {
            probe.dropped_in_task.store(
                !crate::runtime::task_runtime::in_hard_irq(),
                core::sync::atomic::Ordering::Release,
            );
        }
    }
}

pub(crate) enum DrainOutcome {
    Empty,
    More,
    Retry,
}

intrusive_adapter!(Retired = Arc<WaitRegistration>: WaitRegistration {reclaim: LinkedListAtomicLink});
/// Detached producer references, drained by this scheduler's task worker.
pub(crate) struct RetiredWaiters(RawSpinLock<Option<LinkedList<Retired>>>);

impl fmt::Debug for RetiredWaiters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RetiredWaiters").finish_non_exhaustive()
    }
}

impl RetiredWaiters {
    pub(crate) const fn new() -> Self {
        Self(RawSpinLock::new(None))
    }
    pub(in crate::sync) fn push(&self, node: Arc<WaitRegistration>) {
        self.0
            .lock_irqsave()
            .get_or_insert_with(|| LinkedList::new(Retired::new()))
            .push_back(node);
    }

    /// Preserve the selected park generation, not just the thread identity.
    /// The caller transfers the queue's reference even on a failed IRQ wake.
    pub(in crate::sync) fn retry(&self, node: Arc<WaitRegistration>) {
        node.retry_delivery.store(true, Relaxed);
        self.push(node);
    }

    /// Run scheduler transactions and destructors outside the metadata lock.
    /// A temporarily unreachable target moves to the back and gets a timed
    /// retry, without polling empty streams or spinning in the producer.
    pub(crate) fn drain(&self, system: &TaskSystem, limit: usize) -> DrainOutcome {
        for _ in 0..limit {
            let node = self
                .0
                .lock_irqsave()
                .as_mut()
                .and_then(LinkedList::pop_front);
            let Some(node) = node else {
                return DrainOutcome::Empty;
            };
            if node.retry_delivery.load(Relaxed) {
                if system.wake_park_generation(&node.wake.core, node.generation())
                    == WaitWakeDelivery::Unavailable
                {
                    self.push(node);
                    return DrainOutcome::Retry;
                }
                node.retry_delivery.store(false, Relaxed);
            }
            #[cfg(feature = "fault-injection")]
            if let Some(probe) = &node.reclaim_probe {
                use core::sync::atomic::Ordering::{Acquire, Release};

                probe.queued.store(true, Release);
                if probe.hold.load(Acquire) {
                    self.push(node);
                    return DrainOutcome::Retry;
                }
            }
            drop(node);
        }
        DrainOutcome::More
    }
}
