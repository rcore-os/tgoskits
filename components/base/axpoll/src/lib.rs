//! Readiness snapshots and cancellable, event-keyed notifications.

#![no_std]
#![feature(allocator_ext)]
#![deny(missing_docs)]

extern crate alloc;

use alloc::{sync::Arc, vec::Vec};
use core::{
    future::poll_fn,
    task::{Poll, Waker},
};

use bitflags::bitflags;

pub mod mux;
mod source;

pub use source::{NotifyStats, Source, Subscription};

bitflags! {
    /// Readiness bits, with the Linux poll ABI values.
    #[derive(Debug, Clone, Copy, Eq, PartialEq)]
    pub struct IoEvents: u32 {
        /// Available for read.
        const IN     = 0x0001;
        /// Urgent data for read.
        const PRI    = 0x0002;
        /// Available for write.
        const OUT    = 0x0004;
        /// Error condition.
        const ERR    = 0x0008;
        /// Hang up.
        const HUP    = 0x0010;
        /// Invalid request.
        const NVAL   = 0x0020;
        /// Normal data available for read.
        const RDNORM = 0x0040;
        /// Priority band data can be read.
        const RDBAND = 0x0080;
        /// Normal data can be written.
        const WRNORM = 0x0100;
        /// Priority data can be written.
        const WRBAND = 0x0200;
        /// Message.
        const MSG    = 0x0400;
        /// Remove.
        const REMOVE = 0x1000;
        /// Stream peer closed or shut down its write half.
        const RDHUP  = 0x2000;
        /// Events reported even when not requested.
        const ALWAYS_POLL = Self::ERR.bits() | Self::HUP.bits();
    }
}

/// An object that can publish subscriptions and return a readiness snapshot.
pub trait Readiness {
    /// Watch relevant sources before checking state. Return the full snapshot
    /// regardless of interests, forwarding the same query through adapters.
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents;

    /// Probe all channels without subscribing.
    fn readiness(&self) -> IoEvents {
        self.poll_ready(&mut Query::probe(IoEvents::all()))
    }
}

/// Selection policy for a matching subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Deliver to every matching observer.
    Shared,
    /// Deliver to one observer, independently of consumer selection.
    ExclusiveObserver,
    /// Remove one successfully notified waiter for direct consumption.
    Consumer,
}

/// Outcome of one attempt to deliver a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Receipt {
    /// Accepted; charge this role's budget.
    Delivered,
    /// Permanently invalid; detach without charging the budget.
    Stale,
    /// Keep the subscription and try the next candidate.
    Skipped,
}

/// Deferred-context notification target. Concurrent producers can enter it
/// concurrently. Persistent observers must check their current interest mask.
pub trait Notify: Send + Sync {
    /// Accept matching event bits, optionally with a synchronous wake hint.
    /// The endpoint owner must retry transient failures until it obtains a
    /// definitive outcome. The source does not retry or treat a temporary
    /// delivery failure as a skipped candidate.
    fn notify(&self, events: IoEvents, sync: bool) -> Receipt;
}

impl Notify for Waker {
    fn notify(&self, _: IoEvents, _: bool) -> Receipt {
        self.wake_by_ref();
        Receipt::Delivered
    }
}

/// Insufficient storage to arm the requested subscriptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArmError;

/// Check an operation, subscribe after the first pending result, and recheck.
///
/// Shared subscriptions live until completion, cancellation or waker migration.
/// Direct epoll waiters use [`mux::Waiter`] to arbitrate selection and timeout.
pub async fn wait_for<T>(
    events: IoEvents,
    mut check: impl FnMut() -> Poll<T>,
    mut register: impl FnMut(&mut Query<'_>),
) -> Result<T, ArmError> {
    wait_for_ready(events, |q| {
        if q.is_registering() {
            register(q);
            Poll::Pending
        } else {
            check()
        }
    })
    .await
}

/// Scan the requested descriptors, using one registration pass per waker.
/// A result of the registration pass is real: do not discard it and hope
/// the same file is still ready on a later probe.
pub async fn wait_for_ready<T>(
    events: IoEvents,
    mut scan: impl FnMut(&mut Query<'_>) -> Poll<T>,
) -> Result<T, ArmError> {
    let mut subscriptions = Subscriptions::default();
    let mut owner = None::<Arc<Waker>>;
    poll_fn(move |cx| {
        let mut probe = Query::probe(events);
        if let Poll::Ready(value) = scan(&mut probe) {
            return Poll::Ready(Ok(value));
        }
        probe.finish()?;
        if owner
            .as_ref()
            .is_some_and(|waker| waker.will_wake(cx.waker()))
        {
            return Poll::Pending;
        }
        let target = Arc::try_new(cx.waker().clone()).map_err(|_| ArmError)?;
        owner = Some(target.clone());
        subscriptions.clear();
        let mut q = Query::observe(events, Role::Shared, false, target, &mut subscriptions);
        if let Poll::Ready(value) = scan(&mut q) {
            return Poll::Ready(Ok(value));
        }
        let armed = q.finish();
        let mut probe = Query::probe(events);
        if let Poll::Ready(value) = scan(&mut probe) {
            return Poll::Ready(Ok(value));
        }
        armed?;
        probe.finish()?;
        Poll::Pending
    })
    .await
}

/// A temporary poll/select scan. Resolve each descriptor afresh; only
/// registrations, not subsequent probes, retain the original open files.
pub struct FileScan<'a, 'q, F: ?Sized> {
    query: &'a mut Query<'q>,
    files: &'a mut Vec<Arc<F>>,
}

impl<F: ?Sized> FileScan<'_, '_, F> {
    /// Run one nonblocking scan without subscribing or creating a waker.
    pub fn probe<T>(
        scan: impl FnOnce(&mut FileScan<'_, '_, F>) -> Poll<T>,
    ) -> Result<Poll<T>, ArmError> {
        let mut query = Query::probe(IoEvents::all());
        let result = scan(&mut FileScan {
            query: &mut query,
            files: &mut Vec::new(),
        });
        if result.is_pending() {
            query.finish()?;
        }
        Ok(result)
    }

    /// Wait until the scan has a result, including errors from the fd table.
    pub async fn wait<T>(
        mut scan: impl FnMut(&mut FileScan<'_, '_, F>) -> Poll<T>,
    ) -> Result<T, ArmError> {
        // Borrow the files from outside the future owning the subscriptions:
        // completion and cancellation must both unlink before final release.
        let mut files = Vec::new();
        wait_for_ready(IoEvents::all(), |query| {
            if query.is_registering() {
                // A waker change has already detached the previous pass.
                files.clear();
            }
            scan(&mut FileScan {
                query,
                files: &mut files,
            })
        })
        .await
    }

    /// Poll one open file and pin it if it added any subscriptions.
    pub fn poll_file(&mut self, file: Arc<F>, interest: IoEvents) -> IoEvents
    where
        F: Readiness,
    {
        let before = self.query.registration_count();
        let ready = self.query.with_interests(interest, |q| file.poll_ready(q));
        if let Some((_, leases)) = &mut self.query.observer
            && leases.len() > before
        {
            if self.files.try_reserve(1).is_ok() {
                self.files.push(file);
            } else {
                // Unlink this file before releasing it. The sticky error
                // prevents further subscriptions, not later ready results.
                leases.truncate(before);
                self.query.fail_allocation();
            }
        }
        ready
    }

    /// Finish the scan without subscribing to further files.
    pub fn stop_registering(&mut self) {
        self.query.stop_registering();
    }
}

/// One traversal of a readiness object and its underlying sources.
pub struct Query<'a> {
    interests: IoEvents,
    role: Role,
    persistent: bool,
    edge: bool,
    observer: Option<(Arc<dyn Notify>, &'a mut Subscriptions)>,
    result: Result<(), ArmError>,
}

impl<'a> Query<'a> {
    /// Build a snapshot-only query.
    pub fn probe(interests: IoEvents) -> Self {
        Self {
            interests,
            role: Role::Shared,
            persistent: false,
            edge: false,
            observer: None,
            result: Ok(()),
        }
    }

    /// Append leases to caller-owned storage. On failure the caller must
    /// discard the partial attempt after releasing any enclosing locks.
    pub fn observe(
        interests: IoEvents,
        role: Role,
        persistent: bool,
        target: Arc<dyn Notify>,
        subscriptions: &'a mut Subscriptions,
    ) -> Self {
        Self {
            interests,
            role,
            persistent,
            edge: false,
            observer: Some((target, subscriptions)),
            result: Ok(()),
        }
    }

    /// Carry the trigger policy separately from reportable event bits.
    /// A MOD recheck may enable edge notifications without a new subscription.
    pub fn with_edge(mut self, edge: bool) -> Self {
        self.edge = edge;
        self
    }

    /// Whether the caller needs producer edges even while still readable.
    pub fn edge_triggered(&self) -> bool {
        self.edge
    }

    /// Current interests, not a filter for the returned snapshot.
    pub fn interests(&self) -> IoEvents {
        self.interests
    }

    /// Whether to subscribe to all potential channels across mask changes.
    pub fn is_persistent(&self) -> bool {
        self.persistent
    }

    /// Whether this traversal collects subscriptions.
    pub fn is_registering(&self) -> bool {
        self.observer.is_some()
    }

    fn registration_count(&self) -> usize {
        self.observer.as_ref().map_or(0, |(_, leases)| leases.len())
    }

    /// Stop collecting leases after the first result, without skipping the
    /// remaining descriptors or dropping already collected leases mid-scan.
    pub fn stop_registering(&mut self) {
        self.observer = None;
    }

    /// Requested delivery policy.
    pub fn role(&self) -> Role {
        self.role
    }

    /// Watch the channels this source can produce.
    pub fn watch(&mut self, source: &Source, channels: IoEvents) {
        self.arm(source, channels, self.role);
    }

    /// Watch an auxiliary source without competing for either exclusive budget.
    pub fn watch_shared(&mut self, source: &Source, channels: IoEvents) {
        self.arm(source, channels, Role::Shared);
    }

    fn arm(&mut self, source: &Source, mut events: IoEvents, role: Role) {
        let Some((target, subscriptions)) = &mut self.observer else {
            return;
        };
        if !self.persistent {
            events &= self.interests | IoEvents::ALWAYS_POLL;
        }
        if events.is_empty() || self.result.is_err() {
            return;
        }
        self.result = subscriptions.register(|| source.subscribe(events, role, target.clone()));
    }

    /// Translate interests for a nested traversal, preserving any arm error.
    pub fn with_interests<R>(
        &mut self,
        events: IoEvents,
        f: impl FnOnce(&mut Query<'_>) -> R,
    ) -> R {
        let saved = core::mem::replace(&mut self.interests, events);
        let result = f(self);
        self.interests = saved;
        result
    }

    /// Propagate an allocation failure in a nested traversal without
    /// manufacturing readiness bits for the user.
    pub fn fail_allocation(&mut self) {
        self.result = Err(ArmError);
    }

    /// Check for an allocation failure anywhere in the traversal.
    pub fn finish(self) -> Result<(), ArmError> {
        self.result
    }
}

/// Owns the leases collected by a query, keeping the first one inline.
#[derive(Default)]
pub struct Subscriptions {
    first: Option<Subscription>,
    rest: Vec<Subscription>,
}

// The inline lease replaces the separate allowance in the epoll watch quota.
const _: () = assert!(
    size_of::<Subscriptions>() == size_of::<Vec<Subscription>>() + size_of::<Subscription>()
);

impl Subscriptions {
    /// Cancel every lease while retaining overflow capacity for reuse.
    pub fn clear(&mut self) {
        self.first = None;
        self.rest.clear();
    }

    /// Visit active leases in registration order.
    pub fn iter(&self) -> impl Iterator<Item = &Subscription> {
        self.first.iter().chain(&self.rest)
    }

    fn len(&self) -> usize {
        usize::from(self.first.is_some()) + self.rest.len()
    }

    fn truncate(&mut self, len: usize) {
        if len == 0 {
            self.clear();
        } else {
            self.rest.truncate(len - 1);
        }
    }

    fn register(
        &mut self,
        subscribe: impl FnOnce() -> Result<Subscription, ArmError>,
    ) -> Result<(), ArmError> {
        if self.first.is_none() {
            self.first = Some(subscribe()?);
        } else {
            self.rest.try_reserve(1).map_err(|_| ArmError)?;
            self.rest.push(subscribe()?);
        }
        Ok(())
    }
}
