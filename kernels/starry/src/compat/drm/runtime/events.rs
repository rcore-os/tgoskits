// SPDX-License-Identifier: MIT
//! Readiness notifications shared by DRM sessions and sync files.

use alloc::sync::Arc;

use ax_lazyinit::OnceLock;
use axpoll::PollSource;

/// An event can be consumed by a reader. Unplug and fence completion persist.
#[derive(Clone, Copy)]
pub enum Notification {
    Readable  = 1,
    Unplugged = 2,
    Signaled  = 4,
}

/// The host supplies the registration set and defers wakers to task context.
pub trait EventSink: Send + Sync {
    fn source(&self) -> &dyn PollSource;

    /// Producers can hold the event or fence lock. Do not block, allocate,
    /// run a waker inline, or call back into the producing object.
    fn notify(self: Arc<Self>, event: Notification);
}

/// Each open description has at most one registration set, shared by all fds.
#[derive(Default)]
pub struct EventSource(OnceLock<Arc<dyn EventSink>>);

impl EventSource {
    /// Registration is followed by a readiness check. Producers never wait
    /// for first registration and need no queue before a listener exists.
    pub fn subscribe(&self, create: impl FnOnce() -> Arc<dyn EventSink>) -> &dyn PollSource {
        self.0.call_once(create).source()
    }

    pub fn notify(&self, event: Notification) {
        if let Some(sink) = self.0.get() {
            sink.clone().notify(event);
        }
    }
}
