//! Task-context activation for an IRQ wake that found no eligible CPU, and
//! release of pins abandoned by a caller before its notifier finished.

use alloc::sync::Arc;
use core::{fmt, mem::ManuallyDrop, sync::atomic::Ordering::Relaxed};

use intrusive_collections::{LinkedList, LinkedListAtomicLink, intrusive_adapter};

use super::{IrqWaitDrain, IrqWaitNode};
#[cfg(test)]
use crate::runtime::lock::RawTicketLock;
#[cfg(not(test))]
use crate::sync::RawSpinLock;
use crate::{
    runtime::{TaskSystem, context::runtime_task_system},
    thread::WaitWakeDelivery,
};

intrusive_adapter!(Retry = Arc<IrqWaitNode>: IrqWaitNode { retry_link => LinkedListAtomicLink });

/// Intrusive queue state guarded by the retry lock.
struct RetryQueue {
    nodes: Option<LinkedList<Retry>>,
    /// Number of linked nodes. Producers only link a node once or merge a
    /// generation/pin into its existing link; the consumer unlinks one per pop.
    linked: usize,
    /// Entries from the current round snapshot that have not been popped.
    ///
    /// A non-zero value spans drain calls so a budget-limited pass resumes the
    /// same round instead of retrying entries it already failed.
    round_remaining: usize,
    /// Whether an entry from the current round was re-linked after a failed
    /// delivery. Concurrent arrivals are untried work, not retry failures.
    round_failed: bool,
}

#[cfg(not(test))]
type RetryLock<T> = RawSpinLock<T>;
#[cfg(test)]
type RetryLock<T> = RawTicketLock<T>;

/// One embedded link per stable wake target.
///
/// The queue lock protects membership, the linked-node count, the consumer's
/// round snapshot, and the node's retry/abandoned generations. The scheduler
/// transaction runs outside that lock.
pub(crate) struct IrqWakeRetries(RetryLock<RetryQueue>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RetryPass {
    /// The round completed without leaving queued work.
    Empty,
    /// Untried entries remain, either from the round snapshot after its budget
    /// ended or from arrivals concurrent with the round.
    More,
    /// The round completed with a failed delivery queued for a later retry.
    Unavailable,
}

pub(super) fn defer(node: &Arc<IrqWaitNode>) {
    // The notifier still owns the busy claim. A waiter cannot finish this
    // wait and enter an unrelated park until the claim is released. If it
    // has not yet prepared a park, its final predicate check sees the claim.
    let generation = node.wake.core.ordinary_park_generation();
    if generation == 0 {
        return;
    }
    let system = runtime_task_system().expect("a parked IRQ waiter has a live scheduler");
    system.irq_wake_retries.enqueue(node, generation);
    system.publish_resource_release_ready();
}

pub(super) fn retain_until_released(node: &Arc<IrqWaitNode>, generation: u64) {
    // Establish the replacement pin before calling any runtime hook. Even
    // unwinding from a broken hook must not free a borrowed allocation.
    let pin = ManuallyDrop::new(Arc::clone(node));
    let system = runtime_task_system().expect("a published IRQ wait has a live scheduler");
    // No later generation can start until the worker finishes this drain.
    // A pending activation and a pin can share the same intrusive link.
    system
        .irq_wake_retries
        .retain_pin(node, generation, ManuallyDrop::into_inner(pin));
    system.publish_resource_release_ready();
}

impl RetryQueue {
    /// Links one producer reference, merging with an existing link only when
    /// the caller has already established that the node belongs in the queue.
    fn push_back(&mut self, node: Arc<IrqWaitNode>) {
        self.nodes
            .get_or_insert_with(|| LinkedList::new(Retry::new()))
            .push_back(node);
        self.linked += 1;
    }

    fn pop_front(&mut self) -> Option<(Arc<IrqWaitNode>, u64, u64)> {
        let node = self.nodes.as_mut().and_then(LinkedList::pop_front)?;
        self.linked = self
            .linked
            .checked_sub(1)
            .expect("retry queue link count underflow");
        let generation = node.retry_park.swap(0, Relaxed);
        let abandoned = node.abandoned.swap(0, Relaxed);
        Some((node, generation, abandoned))
    }

    /// Starts a round from the current linked membership, if one is not
    /// already active.
    fn begin_round(&mut self) -> bool {
        if self.round_remaining != 0 {
            return true;
        }
        if self.linked == 0 {
            return false;
        }
        // Entries linked after this point belong to the next round; a failed
        // item is re-linked at the tail and cannot be retried in this round.
        self.round_remaining = self.linked;
        self.round_failed = false;
        true
    }

    /// Stores the generation and links the node when it is not already queued.
    /// Returns false when a newer activation already supersedes this one.
    fn link_activation(&mut self, node: &Arc<IrqWaitNode>, generation: u64) -> bool {
        // Park numbers never wrap. A failed retry racing reuse must not
        // replace a newer activation with the already retired one.
        if node.retry_park.load(Relaxed) > generation {
            return false;
        }
        node.retry_park.store(generation, Relaxed);
        if !node.retry_link.is_linked() {
            self.push_back(Arc::clone(node));
        }
        true
    }
}

impl IrqWakeRetries {
    pub(crate) const fn new() -> Self {
        Self(RetryLock::new(RetryQueue {
            nodes: None,
            linked: 0,
            round_remaining: 0,
            round_failed: false,
        }))
    }

    #[cfg(not(test))]
    fn lock_state(&self) -> crate::sync::RawSpinLockIrqSaveGuard<'_, RetryQueue> {
        self.0.lock_irqsave()
    }

    #[cfg(test)]
    fn lock_state(&self) -> crate::runtime::lock::RawTicketGuard<'_, RetryQueue> {
        self.0.lock()
    }

    fn enqueue(&self, node: &Arc<IrqWaitNode>, generation: u64) {
        let mut queue = self.lock_state();
        queue.link_activation(node, generation);
    }

    fn requeue_failed(&self, node: &Arc<IrqWaitNode>, generation: u64) {
        let mut queue = self.lock_state();
        if queue.link_activation(node, generation) {
            queue.round_failed = true;
        }
    }

    /// Adds or merges one abandoned-pin reference. The queue keeps a single
    /// link per node, so merging into an existing link must not count twice.
    fn retain_pin(&self, node: &Arc<IrqWaitNode>, generation: u64, pin: Arc<IrqWaitNode>) {
        let mut queue = self.lock_state();
        node.abandoned.store(generation, Relaxed);
        if node.retry_link.is_linked() {
            // The queued pin is still protected by the lock.
            drop(pin);
        } else {
            queue.push_back(pin);
        }
    }

    pub(crate) fn drain(&self, system: &TaskSystem, limit: usize) -> RetryPass {
        self.drain_with(limit, |node, generation| {
            system.wake_park_generation(&node.wake.core, generation)
        })
    }

    /// Sweeps one round in bounded batches.
    ///
    /// `deliver` returns the scheduler result for one activation. Only an
    /// `Unavailable` result is re-linked for a later round; a stale or exited
    /// park has already been covered by its deadline or a newer wake.
    fn drain_with(
        &self,
        limit: usize,
        mut deliver: impl FnMut(&Arc<IrqWaitNode>, u64) -> WaitWakeDelivery,
    ) -> RetryPass {
        {
            let mut queue = self.lock_state();
            if !queue.begin_round() {
                return RetryPass::Empty;
            }
        }

        for _ in 0..limit {
            let popped = {
                let mut queue = self.lock_state();
                if queue.round_remaining == 0 {
                    break;
                }
                let Some(entry) = queue.pop_front() else {
                    debug_assert_eq!(queue.linked, 0, "retry round exceeded its linked entries");
                    queue.round_remaining = 0;
                    break;
                };
                queue.round_remaining -= 1;
                entry
            };
            let (node, generation, abandoned) = popped;

            if abandoned != 0 {
                IrqWaitDrain {
                    registration: Arc::clone(&node),
                    generation: abandoned,
                }
                .finish();
            }
            if generation == 0 {
                continue;
            }
            // Only the immutable thread identity and the captured park are
            // needed. Never re-read or mutate the reusable cell registration.
            if deliver(&node, generation) == WaitWakeDelivery::Unavailable {
                // Keep one link if a concurrent producer already queued a
                // newer generation or retained this node's pin.
                self.requeue_failed(&node, generation);
            }
        }

        let queue = self.lock_state();
        if queue.round_remaining > 0 {
            RetryPass::More
        } else if queue.round_failed {
            RetryPass::Unavailable
        } else if queue.linked > 0 {
            // Entries arrived after the snapshot; sweep them in a new round
            // instead of arming the failed-delivery backoff timer.
            RetryPass::More
        } else {
            RetryPass::Empty
        }
    }
}

impl fmt::Debug for IrqWakeRetries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IrqWakeRetries").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use alloc::{sync::Arc, vec::Vec};
    use core::sync::atomic::Ordering;

    use super::{
        super::{IrqWaitRegistration, RegistrationPhase, registration_state},
        *,
    };
    use crate::thread::{ThreadId, ThreadWakeHandle};

    fn registration(id: u32) -> (IrqWaitRegistration, Arc<IrqWaitNode>) {
        let registration =
            IrqWaitRegistration::new(ThreadWakeHandle::for_test(ThreadId::from_parts(id, 0)));
        let node = Arc::clone(&registration.node);
        (registration, node)
    }

    fn queue_shape(retries: &IrqWakeRetries) -> (usize, usize) {
        let queue = retries.lock_state();
        (queue.linked, queue.round_remaining)
    }

    fn node_id(node: &Arc<IrqWaitNode>) -> u64 {
        node.wake.thread_id().as_u64()
    }

    #[test]
    fn failure_does_not_delay_a_deliverable_or_pin_release() {
        let retries = IrqWakeRetries::new();
        let (_a_registration, a) = registration(1);
        let (_b_registration, b) = registration(2);
        let (_c_registration, c) = registration(3);

        retries.enqueue(&a, 10);
        retries.enqueue(&b, 20);
        // The pin is already quiescent, so its drain only has to observe the
        // completed notification before returning it to the reusable state.
        c.state.store(
            registration_state(5, RegistrationPhase::Notified),
            Ordering::Release,
        );
        retries.retain_pin(&c, 5, Arc::clone(&c));
        assert_eq!(queue_shape(&retries), (3, 0));

        let mut attempted = Vec::new();
        let pass = retries.drain_with(4, |node, generation| {
            let id = node_id(node);
            attempted.push((id, generation));
            if id == 1 {
                WaitWakeDelivery::Unavailable
            } else {
                WaitWakeDelivery::Delivered
            }
        });

        assert_eq!(attempted, alloc::vec![(1, 10), (2, 20)]);
        assert_eq!(pass, RetryPass::Unavailable);
        // Both later entries completed before the first backoff decision.
        assert_eq!(
            c.state.load(Ordering::Acquire),
            registration_state(5, RegistrationPhase::Detached)
        );
        assert_eq!(queue_shape(&retries), (1, 0));
        assert!(a.retry_link.is_linked());
        assert!(!b.retry_link.is_linked());
    }

    #[test]
    fn an_all_failed_round_waits_instead_of_spinning() {
        let retries = IrqWakeRetries::new();
        let (_a_registration, a) = registration(1);
        let (_b_registration, b) = registration(2);
        retries.enqueue(&a, 1);
        retries.enqueue(&b, 2);

        let mut attempted = Vec::new();
        let pass = retries.drain_with(8, |node, generation| {
            attempted.push((node_id(node), generation));
            WaitWakeDelivery::Unavailable
        });
        assert_eq!(attempted, alloc::vec![(1, 1), (2, 2)]);
        assert_eq!(pass, RetryPass::Unavailable);
        assert_eq!(queue_shape(&retries), (2, 0));

        // The next pass is a new round, not a re-scan of the same failure.
        let mut next = Vec::new();
        let pass = retries.drain_with(8, |node, generation| {
            next.push((node_id(node), generation));
            WaitWakeDelivery::Unavailable
        });
        assert_eq!(next, alloc::vec![(1, 1), (2, 2)]);
        assert_eq!(pass, RetryPass::Unavailable);
    }

    #[test]
    fn a_budget_limited_round_defers_remaining_and_new_entries() {
        let retries = IrqWakeRetries::new();
        let (_a_registration, a) = registration(1);
        let (_b_registration, b) = registration(2);
        let (_c_registration, c) = registration(3);
        let (_d_registration, d) = registration(4);
        retries.enqueue(&a, 1);
        retries.enqueue(&b, 2);
        retries.enqueue(&c, 3);

        let mut first = Vec::new();
        let pass = retries.drain_with(2, |node, generation| {
            let id = node_id(node);
            first.push((id, generation));
            if id == 1 {
                WaitWakeDelivery::Unavailable
            } else {
                WaitWakeDelivery::Delivered
            }
        });
        assert_eq!(first, alloc::vec![(1, 1), (2, 2)]);
        assert_eq!(pass, RetryPass::More);
        assert_eq!(queue_shape(&retries), (2, 1));

        // A publication during the active round belongs to the next round;
        // the failed entry was re-linked behind the untried original entry.
        retries.enqueue(&d, 4);
        assert_eq!(queue_shape(&retries), (3, 1));

        let mut second = Vec::new();
        let pass = retries.drain_with(8, |node, generation| {
            second.push((node_id(node), generation));
            WaitWakeDelivery::Delivered
        });
        assert_eq!(second, alloc::vec![(3, 3)]);
        assert_eq!(pass, RetryPass::Unavailable);
        assert_eq!(queue_shape(&retries), (2, 0));

        let mut third = Vec::new();
        let pass = retries.drain_with(8, |node, generation| {
            third.push((node_id(node), generation));
            WaitWakeDelivery::Delivered
        });
        assert_eq!(third, alloc::vec![(1, 1), (4, 4)]);
        assert_eq!(pass, RetryPass::Empty);
        assert_eq!(queue_shape(&retries), (0, 0));
    }

    #[test]
    fn a_stale_failure_cannot_replace_a_newer_activation() {
        let retries = IrqWakeRetries::new();
        let (_a_registration, a) = registration(1);
        retries.enqueue(&a, 1);

        let mut attempted = Vec::new();
        let pass = retries.drain_with(1, |node, generation| {
            attempted.push((node_id(node), generation));
            // A concurrent producer activates a later park before the failed
            // retry returns to the queue.
            retries.enqueue(node, 2);
            WaitWakeDelivery::Unavailable
        });
        assert_eq!(attempted, alloc::vec![(1, 1)]);
        // The stale failure is superseded by untried generation 2, so the
        // next round should run promptly instead of arming the backoff timer.
        assert_eq!(pass, RetryPass::More);
        assert_eq!(queue_shape(&retries), (1, 0));
        assert_eq!(a.retry_park.load(Ordering::Relaxed), 2);

        let mut retried = Vec::new();
        let pass = retries.drain_with(4, |node, generation| {
            retried.push((node_id(node), generation));
            WaitWakeDelivery::Delivered
        });
        assert_eq!(retried, alloc::vec![(1, 2)]);
        assert_eq!(pass, RetryPass::Empty);
        assert_eq!(queue_shape(&retries), (0, 0));
    }

    #[test]
    fn linked_updates_share_one_round_entry_and_pin() {
        let retries = IrqWakeRetries::new();
        let (_a_registration, a) = registration(1);

        // The second activation and the retained pin merge into the existing
        // link instead of growing the round.
        retries.enqueue(&a, 1);
        retries.enqueue(&a, 2);
        a.state.store(
            registration_state(9, RegistrationPhase::Notified),
            Ordering::Release,
        );
        retries.retain_pin(&a, 9, Arc::clone(&a));
        assert_eq!(queue_shape(&retries), (1, 0));

        let mut attempted = Vec::new();
        let pass = retries.drain_with(2, |node, generation| {
            attempted.push((node_id(node), generation));
            WaitWakeDelivery::Delivered
        });
        assert_eq!(attempted, alloc::vec![(1, 2)]);
        assert_eq!(pass, RetryPass::Empty);
        assert_eq!(
            a.state.load(Ordering::Acquire),
            registration_state(9, RegistrationPhase::Detached)
        );
        assert_eq!(queue_shape(&retries), (0, 0));
    }

    #[test]
    fn stale_and_exited_parks_are_not_requeued() {
        let retries = IrqWakeRetries::new();
        let (_a_registration, a) = registration(1);
        let (_b_registration, b) = registration(2);
        retries.enqueue(&a, 1);
        retries.enqueue(&b, 2);

        let mut attempted = Vec::new();
        let pass = retries.drain_with(4, |node, generation| {
            let id = node_id(node);
            attempted.push((id, generation));
            if id == 1 {
                WaitWakeDelivery::Cancelled
            } else {
                WaitWakeDelivery::Exited
            }
        });
        assert_eq!(attempted, alloc::vec![(1, 1), (2, 2)]);
        assert_eq!(pass, RetryPass::Empty);
        assert_eq!(queue_shape(&retries), (0, 0));
        assert_eq!(a.retry_park.load(Ordering::Relaxed), 0);
        assert_eq!(b.retry_park.load(Ordering::Relaxed), 0);

        // A later activation still uses the same reusable node.
        retries.enqueue(&a, 3);
        let mut retried = Vec::new();
        let pass = retries.drain_with(2, |node, generation| {
            retried.push((node_id(node), generation));
            WaitWakeDelivery::Delivered
        });
        assert_eq!(retried, alloc::vec![(1, 3)]);
        assert_eq!(pass, RetryPass::Empty);
    }

    #[test]
    fn a_concurrent_arrival_after_a_successful_round_returns_more() {
        let retries = IrqWakeRetries::new();
        let (_a_registration, a) = registration(1);
        let (_b_registration, b) = registration(2);
        retries.enqueue(&a, 1);

        let pass = retries.drain_with(1, |node, generation| {
            assert_eq!((node_id(node), generation), (1, 1));
            // A producer publishes after this round's snapshot was taken.
            retries.enqueue(&b, 2);
            WaitWakeDelivery::Delivered
        });
        assert_eq!(pass, RetryPass::More);
        assert_eq!(queue_shape(&retries), (1, 0));

        let mut attempted = Vec::new();
        let pass = retries.drain_with(2, |node, generation| {
            attempted.push((node_id(node), generation));
            WaitWakeDelivery::Delivered
        });
        assert_eq!(attempted, alloc::vec![(2, 2)]);
        assert_eq!(pass, RetryPass::Empty);
        assert_eq!(queue_shape(&retries), (0, 0));
    }

    #[test]
    fn retain_pin_during_delivery_merges_into_a_failed_retry() {
        let retries = IrqWakeRetries::new();
        let (_a_registration, a) = registration(1);
        retries.enqueue(&a, 1);
        a.state.store(
            registration_state(7, RegistrationPhase::Notified),
            Ordering::Release,
        );

        let pass = retries.drain_with(1, |node, generation| {
            assert_eq!((node_id(node), generation), (1, 1));
            // The caller abandons its pin while this failed delivery is
            // outside the queue.
            retries.retain_pin(node, 7, Arc::clone(node));
            WaitWakeDelivery::Unavailable
        });
        assert_eq!(pass, RetryPass::Unavailable);
        assert_eq!(queue_shape(&retries), (1, 0));
        assert_eq!(a.retry_park.load(Ordering::Relaxed), 1);
        assert_eq!(a.abandoned.load(Ordering::Relaxed), 7);

        let mut attempted = Vec::new();
        let pass = retries.drain_with(2, |node, generation| {
            attempted.push((node_id(node), generation));
            WaitWakeDelivery::Delivered
        });
        assert_eq!(attempted, alloc::vec![(1, 1)]);
        assert_eq!(pass, RetryPass::Empty);
        assert_eq!(
            a.state.load(Ordering::Acquire),
            registration_state(7, RegistrationPhase::Detached)
        );
        assert_eq!(queue_shape(&retries), (0, 0));
    }
}
