//! Task-context activation for an IRQ wake that found no eligible CPU.

use alloc::sync::Arc;
use core::{fmt, sync::atomic::Ordering::Relaxed};

use intrusive_collections::{LinkedList, LinkedListAtomicLink, intrusive_adapter};

use super::IrqWaitNode;
use crate::{
    runtime::{TaskSystem, context::runtime_task_system},
    sync::RawSpinLock,
    thread::WaitWakeDelivery,
};

intrusive_adapter!(Retry = Arc<IrqWaitNode>: IrqWaitNode {retry_link: LinkedListAtomicLink});

/// One embedded link per stable wake target. The queue lock protects both
/// membership and the park snapshot, not the scheduler transaction.
pub(crate) struct IrqWakeRetries(RawSpinLock<Option<LinkedList<Retry>>>);

pub(crate) enum RetryPass {
    Empty,
    More,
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

impl IrqWakeRetries {
    pub(crate) const fn new() -> Self {
        Self(RawSpinLock::new(None))
    }

    fn enqueue(&self, node: &Arc<IrqWaitNode>, generation: u64) {
        let mut queue = self.0.lock_irqsave();
        // Park numbers never wrap. A failed retry racing reuse must not
        // replace a newer activation with the already retired one.
        if node.retry_park.load(Relaxed) > generation {
            return;
        }
        node.retry_park.store(generation, Relaxed);
        if !node.retry_link.is_linked() {
            queue
                .get_or_insert_with(|| LinkedList::new(Retry::new()))
                .push_back(Arc::clone(node));
        }
    }

    pub(crate) fn drain(&self, system: &TaskSystem, limit: usize) -> RetryPass {
        for _ in 0..limit {
            let (node, generation) = {
                let mut queue = self.0.lock_irqsave();
                let Some(node) = queue.as_mut().and_then(LinkedList::pop_front) else {
                    return RetryPass::Empty;
                };
                let generation = node.retry_park.load(Relaxed);
                (node, generation)
            };
            // Only the immutable thread identity and the captured park are
            // needed. Never re-read or mutate the reusable cell registration.
            if system.wake_park_generation(&node.wake.core, generation)
                == WaitWakeDelivery::Unavailable
            {
                self.enqueue(&node, generation);
                return RetryPass::Unavailable;
            }
        }
        RetryPass::More
    }
}

impl fmt::Debug for IrqWakeRetries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IrqWakeRetries").finish_non_exhaustive()
    }
}
