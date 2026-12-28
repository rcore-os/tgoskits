//! The arrival list gives constant-time FIFO unlink and a fixed broadcast
//! frontier. Priority queues additionally index the same nodes by urgency.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

use intrusive_collections::{
    KeyAdapter, LinkedList, LinkedListAtomicLink, RBTree, RBTreeAtomicLink, intrusive_adapter,
};

use super::{WaitOrder, registration::WaitRegistration};
use crate::thread::SchedulingUrgency;

intrusive_adapter!(Arrival = Arc<WaitRegistration>: WaitRegistration { arrival: LinkedListAtomicLink });
intrusive_adapter!(Priority = Arc<WaitRegistration>: WaitRegistration { priority: RBTreeAtomicLink });

type Key = (SchedulingUrgency, u64);

impl<'a> KeyAdapter<'a> for Priority {
    type Key = Key;
    fn get_key(&self, node: &'a WaitRegistration) -> Key {
        node.key.get()
    }
}

// Accessed only under the owning index lock. Atomic fields allow shared Arc
// ownership without exposing mutable references to an intrusive node.
#[derive(Debug, Default)]
pub(super) struct CachedKey {
    rank: AtomicU8,
    primary: AtomicU64,
    sequence: AtomicU64,
}
impl CachedKey {
    fn get(&self) -> Key {
        (
            SchedulingUrgency::new(self.rank.load(Relaxed), self.primary.load(Relaxed)),
            self.sequence.load(Relaxed),
        )
    }
    fn set_urgency(&self, value: SchedulingUrgency) {
        self.rank.store(value.class_rank(), Relaxed);
        self.primary.store(value.primary(), Relaxed);
    }
}

pub(super) struct Index {
    arrivals: LinkedList<Arrival>,
    priority: Option<RBTree<Priority>>,
    minimum: Option<Arc<WaitRegistration>>,
    sequence: u64,
}
impl Index {
    pub(super) fn new(order: WaitOrder) -> Self {
        Self {
            arrivals: LinkedList::new(Arrival::new()),
            priority: (order == WaitOrder::Priority).then(|| RBTree::new(Priority::new())),
            minimum: None,
            sequence: 0,
        }
    }
    pub(super) fn insert(
        &mut self,
        node: &Arc<WaitRegistration>,
        urgency: Option<SchedulingUrgency>,
    ) {
        self.sequence = self
            .sequence
            .checked_add(1)
            .expect("wait sequence exhausted");
        node.key.sequence.store(self.sequence, Relaxed);
        self.arrivals.push_back(node.clone());
        if let Some(urgency) = urgency {
            self.insert_priority(node, urgency);
        }
    }
    fn insert_priority(&mut self, node: &Arc<WaitRegistration>, urgency: SchedulingUrgency) {
        node.key.set_urgency(urgency);
        let tree = self.priority.as_mut().expect("priority index");
        tree.insert(node.clone());
        if self
            .minimum
            .as_ref()
            .is_none_or(|first| node.key.get() < first.key.get())
        {
            self.minimum = Some(node.clone());
        }
    }
    fn unlink_priority(&mut self, node: &Arc<WaitRegistration>) {
        let Some(tree) = self.priority.as_mut() else {
            return;
        };
        let removed = tree.find_mut(&node.key.get()).remove();
        assert!(removed.as_ref().is_some_and(|old| Arc::ptr_eq(old, node)));
        if self
            .minimum
            .as_ref()
            .is_some_and(|first| Arc::ptr_eq(first, node))
        {
            self.minimum = tree.front().clone_pointer();
        }
    }
    pub(super) fn rekey(&mut self, node: &Arc<WaitRegistration>, urgency: SchedulingUrgency) {
        if !node.arrival.is_linked() || node.key.get().0 == urgency {
            return;
        }
        self.unlink_priority(node);
        self.insert_priority(node, urgency);
    }
    pub(super) fn remove(&mut self, node: &Arc<WaitRegistration>) {
        if !node.arrival.is_linked() {
            return;
        }
        self.unlink_priority(node);
        // SAFETY: only the registration's immutable owner and this index's
        // own front can call remove. No operation transfers an arrival link
        // between lists. The caller holds the index lock and a strong Arc.
        unsafe { self.arrivals.cursor_mut_from_ptr(Arc::as_ptr(node)) }.remove();
    }
    pub(super) fn frontier(&self) -> u64 {
        self.sequence
    }
    pub(super) fn pop(&mut self, broadcast: Option<u64>) -> Option<Arc<WaitRegistration>> {
        let node = if broadcast.is_some() || self.priority.is_none() {
            self.arrivals.front().clone_pointer()?
        } else {
            self.minimum.clone()?
        };
        if broadcast.is_some_and(|end| node.key.sequence.load(Relaxed) > end) {
            return None;
        }
        self.remove(&node);
        Some(node)
    }

    pub(super) fn pop_matching(
        &mut self,
        frontier: u64,
        mut predicate: impl FnMut(&WaitRegistration) -> bool,
    ) -> Option<Arc<WaitRegistration>> {
        let selected = if let Some(tree) = self.priority.as_ref() {
            let mut cursor = tree.front();
            let mut found = None;
            while let Some(node) = cursor.get() {
                if node.key.sequence.load(Relaxed) <= frontier && predicate(node) {
                    found = cursor.clone_pointer();
                    break;
                }
                cursor.move_next();
            }
            found?
        } else {
            let mut cursor = self.arrivals.front();
            let mut found = None;
            while let Some(node) = cursor.get() {
                if node.key.sequence.load(Relaxed) > frontier {
                    break;
                }
                if predicate(node) {
                    found = cursor.clone_pointer();
                    break;
                }
                cursor.move_next();
            }
            found?
        };
        self.remove(&selected);
        Some(selected)
    }
}
