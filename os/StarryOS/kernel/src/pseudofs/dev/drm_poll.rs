//! Deliver DRM readiness after releasing producer locks. The queued reference
//! retains only the registrations, never the file, fence or display device.

use alloc::sync::Arc;
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
};

use axpoll::{IoEvents, PollSource};
use axpoll_set::PollSet;

use crate::compat::drm::runtime::{
    events::{EventSink, EventSource, Notification},
    workqueue::{WorkItem, queue_work},
};

// Keep the intrusive item first so dispatch can recover the transferred Arc.
#[repr(C)]
struct DeferredPoll {
    work: UnsafeCell<WorkItem>,
    registrations: PollSet,
    terminal: AtomicU8,
    readable: AtomicUsize,
}

// SAFETY: The executor serializes the intrusive link and pins the containing
// allocation through one Arc per successful enqueue. PollSet synchronizes
// registrations and the pending counters are atomic.
unsafe impl Sync for DeferredPoll {}
// SAFETY: No field is task-local. The queue link is accessed only by the pool.
unsafe impl Send for DeferredPoll {}

pub(super) fn subscribe(events: &EventSource) -> &dyn PollSource {
    events.subscribe(|| {
        Arc::new(DeferredPoll {
            registrations: PollSet::new(),
            terminal: AtomicU8::new(0),
            readable: AtomicUsize::new(0),
            work: UnsafeCell::new(WorkItem::new(deliver)),
        })
    })
}

impl EventSink for DeferredPoll {
    fn source(&self) -> &dyn PollSource {
        &self.registrations
    }

    fn notify(self: Arc<Self>, event: Notification) {
        // Coalescing queue entries must preserve one exclusive wake per event.
        match event {
            Notification::Readable => {
                self.readable.fetch_add(1, Ordering::Release);
            }
            Notification::Unplugged | Notification::Signaled => {
                self.terminal.fetch_or(event as u8, Ordering::Release);
            }
        }
        let owner = Arc::into_raw(self);
        let work = owner.cast_mut().cast::<WorkItem>();
        // SAFETY: This reference keeps the work item stable through dispatch.
        // A queued item already has its own reference and will consume the notifications.
        if !unsafe { queue_work(work) } {
            // SAFETY: No new invocation took ownership of this reference.
            drop(unsafe { Arc::from_raw(owner) });
        }
    }
}

/// # Safety
/// Each invocation owns one reference transferred by DeferredPoll::notify.
unsafe fn deliver(work: *mut WorkItem) {
    // SAFETY: UnsafeCell has the same address as its value. The executor
    // does not dereference work after the callback releases its last owner.
    let owner = unsafe { Arc::from_raw(work.cast::<DeferredPoll>()) };
    let mask = owner.terminal.swap(0, Ordering::Acquire);
    let readable = owner.readable.swap(0, Ordering::Acquire);
    // SAFETY: Readiness was published before enqueue. The worker holds no
    // producer lock, and only permanent transitions wake all exclusive waiters.
    unsafe {
        if mask & Notification::Unplugged as u8 != 0 {
            owner.registrations.wake_all(IoEvents::ERR | IoEvents::HUP);
        }
        if mask & Notification::Signaled as u8 != 0 {
            owner.registrations.wake_all(IoEvents::IN);
        }
        for _ in 0..readable {
            if owner.registrations.wake(IoEvents::IN | IoEvents::RDNORM) == 0 {
                break;
            }
        }
    }
}
