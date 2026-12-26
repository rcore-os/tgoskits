use core::{
    marker::PhantomPinned,
    pin::Pin,
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_linked_list_r4l::{GetLinks, Links, RawList};
use ax_sync::RawSpinLock;

/// One caller-owned request. Only the publisher may release the storage.
pub(super) struct HardCall {
    links: Links<Self>,
    complete: AtomicBool,
    operation: unsafe fn(*mut ()),
    argument: *mut (),
    _pin: PhantomPinned,
}

impl GetLinks for HardCall {
    type EntryType = Self;

    fn get_links(call: &Self) -> &Links<Self> {
        &call.links
    }
}

impl HardCall {
    pub(super) const fn new(operation: unsafe fn(*mut ()), argument: *mut ()) -> Self {
        Self {
            links: Links::new(),
            complete: AtomicBool::new(false),
            operation,
            argument,
            _pin: PhantomPinned,
        }
    }

    pub(super) fn is_complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }

    pub(super) fn wait(&self) {
        while !self.is_complete() {
            core::hint::spin_loop();
        }
    }
}

// SAFETY: the argument is opaque until the publisher authorizes a remote
// operation. No transfer of the request transfers ownership of its argument.
unsafe impl Send for HardCall {}
// SAFETY: only the destination queue lock grants access to links. The
// operation and argument are immutable, and completion is atomic.
unsafe impl Sync for HardCall {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct HardCallDrain {
    pub(super) completed: usize,
    pub(super) more_work: bool,
}

/// The queue lock arbitrates cancellation versus dispatch in constant time.
/// Neither callbacks, physical notifications nor waits run under this lock.
pub(super) struct HardCallQueue {
    pending: RawSpinLock<RawList<HardCall>>,
}

impl HardCallQueue {
    pub(super) fn new() -> Self {
        Self {
            pending: RawSpinLock::new_initialized(RawList::new()),
        }
    }

    /// Enqueues a call and reports whether the queue was previously empty.
    ///
    /// # Safety
    ///
    /// Publish a fresh request exactly once. Keep it pinned and its argument
    /// valid for the hard-IRQ operation until completion is observed.
    pub(super) unsafe fn publish(&self, call: Pin<&HardCall>) -> bool {
        let mut pending = self.pending.lock_irqsave();
        let was_empty = pending.is_empty();
        // SAFETY: publication retains the pinned node until cancellation or
        // execution has removed it and published completion.
        assert!(unsafe { pending.push_back(NonNull::from(call.get_ref())) });
        was_empty
    }

    /// Cancels a queued call, or waits for its already claimed operation.
    ///
    /// # Safety
    ///
    /// The publisher must pass its own call published on this queue.
    pub(super) unsafe fn cancel_after_delivery_error(&self, call: Pin<&HardCall>) -> bool {
        // SAFETY: the node belongs to this queue or was already removed by
        // the consumer. Neither owner can relink it.
        let cancelled = unsafe { self.pending.lock_irqsave().remove(call.get_ref()) };
        if cancelled {
            call.complete.store(true, Ordering::Release);
        } else {
            call.wait();
        }
        cancelled
    }

    pub(super) fn drain(&self, budget: usize) -> HardCallDrain {
        let mut completed = 0;
        while completed < budget {
            let Some(node) = self.pending.lock_irqsave().pop_front() else {
                return HardCallDrain {
                    completed,
                    more_work: false,
                };
            };
            // SAFETY: removal gives this consumer sole execution rights.
            // The caller holds the node and argument until the release below,
            // even if the controller reports an error during execution.
            let call = unsafe { node.as_ref() };
            // SAFETY: publication authorizes exactly one hard-IRQ invocation.
            unsafe { (call.operation)(call.argument) };
            call.complete.store(true, Ordering::Release);
            completed += 1;
        }
        HardCallDrain {
            completed,
            more_work: !self.pending.lock_irqsave().is_empty(),
        }
    }
}
