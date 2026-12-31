//! Task-context activation for an IRQ wake that found no eligible CPU, and
//! release of pins abandoned by a caller before its notifier finished.

use alloc::sync::Arc;
use core::{fmt, mem::ManuallyDrop, sync::atomic::Ordering::Relaxed};

use intrusive_collections::{LinkedList, LinkedListAtomicLink, intrusive_adapter};

use super::{IrqWaitDrain, IrqWaitNode};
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

pub(super) fn retain_until_released(node: &Arc<IrqWaitNode>, generation: u64) {
    // Establish the replacement pin before calling any runtime hook. Even
    // unwinding from a broken hook must not free a borrowed allocation.
    let pin = ManuallyDrop::new(Arc::clone(node));
    let system = runtime_task_system().expect("a published IRQ wait has a live scheduler");
    // No later generation can start until the worker finishes this drain.
    // A pending activation and a pin can share the same intrusive link.
    let mut queue = system.irq_wake_retries.0.lock_irqsave();
    node.abandoned.store(generation, Relaxed);
    if node.retry_link.is_linked() {
        // The queued pin is still protected by the lock.
        drop(ManuallyDrop::into_inner(pin));
    } else {
        queue
            .get_or_insert_with(|| LinkedList::new(Retry::new()))
            .push_back(ManuallyDrop::into_inner(pin));
    }
    drop(queue);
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
            let (node, generation, abandoned) = {
                let mut queue = self.0.lock_irqsave();
                let Some(node) = queue.as_mut().and_then(LinkedList::pop_front) else {
                    return RetryPass::Empty;
                };
                let generation = node.retry_park.swap(0, Relaxed);
                let abandoned = node.abandoned.swap(0, Relaxed);
                (node, generation, abandoned)
            };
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
