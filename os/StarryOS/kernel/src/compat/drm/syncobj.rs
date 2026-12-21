// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Per-client Linux DRM sync objects and the lifetime of submitted points.
use alloc::{boxed::Box, sync::Arc, vec::Vec};

use ax_task::sync::{RawSpinLock, WaitQueue, WaitQueueRegistration, WaitQueueWakeToken, wait_until_registered};
use core::{ffi::c_int, sync::atomic::{AtomicU64, Ordering}};

use linux_drm_uapi::uapi_drm_consts::{
    DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE,
    DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
};

use crate::compat::drm::{
    runtime::config::{EINVAL, ENOENT, ENOMEM, ERESTARTSYS, ETIME},
    session::{descriptor::reserve_fd, handles::Handles},
    sync::fence::{
        EventSignal, FenceCallbackRegistration, FenceEvent, FenceEvents, FenceRef, PendingChain,
        SubmittedPoint, chain_query_point, resolve_point, signaled_stub,
    },
};
const WAIT_FOR_SUBMIT_NS: u64 = 5_000_000_000;
struct SyncobjState {
    fence: Option<FenceRef>,
    pending_eventfds: FenceEvents,
    subscriptions: Option<Box<Subscription>>,
}

/// A wait chooses its fence once. A later reset or replacement must not
/// redirect the waiter to a different submission.
enum WaitPoint<'a> {
    Bound(SubmittedPoint),
    Future {
        object: &'a DrmSyncobj,
        result: Arc<spin::Once<SubmittedPoint>>,
    },
}

struct Subscription {
    point: u64,
    result: Arc<spin::Once<SubmittedPoint>>,
    next: Option<Box<Subscription>>,
}

impl<'a> WaitPoint<'a> {
    fn new(object: &'a DrmSyncobj, point: u64, allow_future: bool) -> Result<Self, i32> {
        if let Some(bound) = resolve_point(object.fence(), point) {
            return Ok(Self::Bound(bound));
        }
        if !allow_future {
            return Err(-EINVAL);
        }
        let result = Arc::try_new(spin::Once::new()).map_err(|_| -ENOMEM)?;
        let mut node = Box::try_new(Subscription {
            point,
            result: result.clone(),
            next: None,
        })
        .map_err(|_| -ENOMEM)?;
        let mut state = object.state.lock();
        // Close the gap between the first lookup and allocating the subscription.
        if let Some(bound) = resolve_point(state.fence.clone(), point) {
            return Ok(Self::Bound(bound));
        }
        node.next = state.subscriptions.take();
        state.subscriptions = Some(node);
        Ok(Self::Future { object, result })
    }

    fn get(&self) -> Option<&SubmittedPoint> {
        match self {
            Self::Bound(point) => Some(point),
            Self::Future { result, .. } => result.get(),
        }
    }
}

impl Drop for WaitPoint<'_> {
    fn drop(&mut self) {
        let Self::Future { object, result } = self else {
            return;
        };
        if result.get().is_some() {
            return;
        }
        let mut state = object.state.lock();
        let mut link = &mut state.subscriptions;
        while let Some(mut node) = link.take() {
            if Arc::ptr_eq(&node.result, result) {
                *link = node.next.take();
                drop(state);
                return;
            }
            link = &mut link.insert(node).next;
        }
    }
}

impl SyncobjState {
    fn bind_subscriptions(&mut self) -> Option<Box<Subscription>> {
        let mut ready = None;
        let mut link = &mut self.subscriptions;
        while let Some(mut node) = link.take() {
            if let Some(point) = resolve_point(self.fence.clone(), node.point) {
                node.result.call_once(|| point);
                *link = node.next.take();
                node.next = ready;
                ready = Some(node);
            } else {
                link = &mut link.insert(node).next;
            }
        }
        ready
    }
}

/// Each published handle and driver lookup owns an independent reference.
pub(super) struct DrmSyncobj {
    state: spin::Mutex<SyncobjState>,
    /// Direct task waits for one object.
    waiters: WaitQueue,
    /// Composite waits register their current-task token here.
    registrations: RawSpinLock<Vec<WaitQueueWakeToken>>,
    generation: AtomicU64,
}

impl DrmSyncobj {
    fn new() -> Result<Arc<Self>, i32> {
        Arc::try_new(Self {
            state: spin::Mutex::new(SyncobjState {
                fence: None,
                pending_eventfds: FenceEvents::default(),
                subscriptions: None,
            }),
            waiters: WaitQueue::new(),
            registrations: RawSpinLock::new(Vec::new()),
            generation: AtomicU64::new(0),
        })
        .map_err(|_| -ENOMEM)
    }

    fn fence(&self) -> Option<FenceRef> {
        self.state.lock().fence.clone()
    }

    fn update(&self, next: impl FnOnce(Option<&FenceRef>) -> Option<FenceRef>) {
        let (retired, ready, mut bound) = {
            let mut state = self.state.lock();
            let fence = next(state.fence.as_ref());
            let retired = core::mem::replace(&mut state.fence, fence);
            let head = state.fence.clone();
            let ready = state.pending_eventfds.take_ready(head);
            (retired, ready, state.bind_subscriptions())
        };
        // Publish the generation before notifying either direct or composite
        // waiters. A registration that observed an older generation retries
        // before parking, closing the check-to-park race.
        self.generation.fetch_add(1, Ordering::Release);
        self.waiters.notify_all();
        self.notify_composite_waiters();
        while let Some(mut node) = bound {
            bound = node.next.take();
        }
        ready.deliver();
        drop(retired);
    }

    fn notify_composite_waiters(&self) {
        let tokens = {
            let mut registrations = self.registrations.lock_irqsave();
            registrations.retain(WaitQueueWakeToken::is_active);
            registrations.clone()
        };
        for token in tokens {
            let _ = token.notify();
        }
    }

    fn register_composite(&self, token: WaitQueueWakeToken) {
        let mut registrations = self.registrations.lock_irqsave();
        registrations.retain(WaitQueueWakeToken::is_active);
        registrations.push(token);
    }

    fn replace_fence(&self, fence: Option<FenceRef>) {
        self.update(|_| fence);
    }

    fn add_point(&self, chain: PendingChain, fence: &FenceRef, point: u64) {
        self.update(|previous| Some(chain.link(previous, fence, point)));
    }

    /// Notify once when the point is submitted (available) or completed.
    pub(super) fn register_eventfd(
        &self,
        target: Arc<dyn EventSignal>,
        point: u64,
        available: bool,
    ) -> Result<(), i32> {
        let event = FenceEvent::new(target, point, available)?;
        let ready = {
            let mut state = self.state.lock();
            let head = state.fence.clone();
            state.pending_eventfds.register(event, head)
        };
        ready.deliver();
        Ok(())
    }
}

/// Handle namespace of one DRM open description. Each lookup retains the object
/// independently of subsequent handle removal or reuse.
#[derive(Default)]
pub(super) struct SyncobjHandles(Handles<Arc<DrmSyncobj>>);

impl SyncobjHandles {
    pub(super) fn lookup(&self, handle: u32) -> Result<Arc<DrmSyncobj>, i32> {
        self.0.get(handle).ok_or(-ENOENT)
    }

    pub(super) fn insert(&self, object: Arc<DrmSyncobj>) -> Result<u32, i32> {
        self.0.insert(object)
    }

    pub(super) fn create(&self, signaled: bool) -> Result<u32, i32> {
        self.insert(create_syncobj(signaled)?)
    }

    pub(super) fn destroy(&self, handle: u32) -> Result<(), i32> {
        self.0.remove(handle).map(drop).ok_or(-EINVAL)
    }

    /// Linux reserves the descriptor before validating the source handle.
    pub(super) fn export_sync_file(&self, handle: u32, point: u64) -> Result<c_int, i32> {
        let slot = reserve_fd(linux_raw_sys::general::O_CLOEXEC as i32)?;
        let fence = self.lookup(handle)?.submitted_fence(point, false)?;
        fence.install(slot).ok_or(-EINVAL)
    }
}

impl DrmSyncobj {
    fn submitted_fence(&self, point: u64, wait_for_submit: bool) -> Result<FenceRef, i32> {
        let entry = WaitPoint::new(self, point, wait_for_submit)?;
        if entry.get().is_none() {
            self.waiters.wait_timeout_until(
                core::time::Duration::from_nanos(WAIT_FOR_SUBMIT_NS),
                || {
                    entry.get().is_some()
                        || crate::compat::drm::runtime::signal::signal_pending_current()
                },
            );
        }
        match entry.get() {
            Some(SubmittedPoint::Fence(fence)) => Ok(fence.clone()),
            Some(SubmittedPoint::AlreadySignaled) => signaled_stub(),
            None if crate::compat::drm::runtime::signal::signal_pending_current() => {
                Err(-ERESTARTSYS)
            }
            None => Err(-ETIME),
        }
    }

    /// Wait interruptibly for a submitted point and optionally clear this
    /// same object, even if its original handle was recycled during the wait.
    pub(super) fn wait_input(&self, point: u64, reset: bool) -> Result<(), i32> {
        self.submitted_fence(point, false)?.wait()?;
        if reset {
            self.replace_fence(None);
        }
        Ok(())
    }

    /// Replace the binary payload or append a timeline point.
    pub(super) fn submit(&self, fence: FenceRef, point: u64) -> Result<(), i32> {
        if point == 0 {
            self.replace_fence(Some(fence));
            return Ok(());
        }
        self.add_point(PendingChain::new()?, &fence, point);
        Ok(())
    }
}

fn create_syncobj(signaled: bool) -> Result<Arc<DrmSyncobj>, i32> {
    let object = DrmSyncobj::new()?;
    if signaled {
        object.replace_fence(Some(signaled_stub()?));
    }
    Ok(object)
}

struct CompositeSnapshot {
    objects: Vec<Arc<DrmSyncobj>>,
    generations: Vec<u64>,
}

impl CompositeSnapshot {
    fn new(objects: &[Arc<DrmSyncobj>]) -> Self {
        Self {
            objects: objects.to_vec(),
            generations: objects
                .iter()
                .map(|object| object.generation.load(Ordering::Acquire))
                .collect(),
        }
    }

    fn register(
        &mut self,
        token: WaitQueueWakeToken,
    ) -> WaitQueueRegistration<CompositeRegistration> {
        let unchanged = self
            .objects
            .iter()
            .zip(&self.generations)
            .all(|(object, generation)| {
                object.generation.load(Ordering::Acquire) == *generation
            });
        let registration = CompositeRegistration {
            objects: self.objects.clone(),
            _token: token.clone(),
        };
        if !unchanged {
            return WaitQueueRegistration::Retry(registration);
        }
        for object in &self.objects {
            object.register_composite(token.clone());
        }
        WaitQueueRegistration::Armed(registration)
    }
}

struct CompositeRegistration {
    // Keeping these leases alive retains each object's token until park
    // completion or cancellation. The token is deactivated by WaitQueue.
    objects: Vec<Arc<DrmSyncobj>>,
    _token: WaitQueueWakeToken,
}

impl Drop for CompositeRegistration {
    fn drop(&mut self) {
        // Cancellation deactivates the token before this lease is dropped.
        // Remove the inactive clone from every object so later submissions do
        // not retain a stale registration.
        for object in &self.objects {
            let mut registrations = object.registrations.lock_irqsave();
            registrations.retain(WaitQueueWakeToken::is_active);
        }
    }
}

/// Wait for a snapshot of already resolved objects without borrowing the
/// handle table or the calling process address space across a sleep.
pub(super) fn wait_syncobjs(
    objects: &[Arc<DrmSyncobj>],
    points: &[u64],
    flags: u32,
    timeout_nsec: i64,
    deadline_nsec: u64,
) -> Result<u32, i32> {
    if objects.is_empty() || points.len() != objects.len() {
        return Err(-EINVAL);
    }
    let wait_all = flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL != 0;
    let relaxed = flags
        & (DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE)
        != 0;
    let wait_available = flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE != 0;
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(objects.len())
        .map_err(|_| -ENOMEM)?;
    // New subscriptions go to the front. Drop them in reverse registration
    // order so cancelling repeated waits on one object takes linear time.
    for (object, &point) in objects.iter().zip(points).rev() {
        entries.push(WaitEntry::Point(WaitPoint::new(object, point, relaxed)?));
    }
    let deadline =
        (flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE != 0).then_some(deadline_nsec as i64);
    loop {
        let mut all = true;
        for (index, entry) in entries.iter_mut().rev().enumerate() {
            if entry.check(wait_available, deadline)? {
                if !wait_all {
                    return Ok(index as u32);
                }
            } else {
                all = false;
            }
        }
        if all {
            return Ok(0);
        }
        let remaining = timeout_nsec.saturating_sub(ax_hal::time::monotonic_time_nanos() as i64);
        if remaining <= 0 {
            return Err(-ETIME);
        }
        if crate::compat::drm::runtime::signal::signal_pending_current() {
            return Err(-ERESTARTSYS);
        }
        // The native wait queue checks the predicate again while preparing to
        // park. Both submission and completion publish before notifying it.
        let _selected = wait_until_registered(
            || {
                crate::compat::drm::runtime::signal::signal_pending_current()
                    || entries.iter().any(WaitEntry::changed)
            },
            || CompositeSnapshot::new(objects),
            |snapshot, token| snapshot.register(token),
        );
        // The registration API parks without rebasing the deadline. The
        // bounded outer loop retains Linux's timeout/error mapping and drops
        // every composite lease before returning on signal or timeout.
    }
}

enum WaitEntry<'a> {
    Point(WaitPoint<'a>),
    Completion(FenceCallbackRegistration),
    Ready,
}

impl WaitEntry<'_> {
    fn check(&mut self, available: bool, deadline: Option<i64>) -> Result<bool, i32> {
        match self {
            Self::Ready => return Ok(true),
            Self::Completion(callback) => {
                if !callback.completed() {
                    return Ok(false);
                }
            }
            Self::Point(entry) => {
                let Some(point) = entry.get() else {
                    return Ok(false);
                };
                if let SubmittedPoint::Fence(fence) = point
                    && !available
                    && let Some(callback) = fence.watch(deadline)?
                {
                    *self = Self::Completion(callback);
                    return Ok(false);
                }
            }
        }
        *self = Self::Ready;
        Ok(true)
    }

    fn changed(&self) -> bool {
        match self {
            Self::Point(entry) => entry.get().is_some(),
            Self::Completion(callback) => callback.completed(),
            Self::Ready => false,
        }
    }
}

impl DrmSyncobj {
    /// Return the latest submitted or completed timeline point.
    pub(super) fn query_point(&self, last_submitted: bool) -> u64 {
        chain_query_point(self.fence(), last_submitted)
    }

    /// Copy a submitted fence, flattening chains before appending to a timeline.
    pub(super) fn transfer_from(
        &self,
        source: &Self,
        source_point: u64,
        destination_point: u64,
        wait_for_submit: bool,
    ) -> Result<(), i32> {
        let mut fence = source.submitted_fence(source_point, wait_for_submit)?;
        if destination_point != 0 {
            fence = fence.flatten()?;
        }
        self.submit(fence, destination_point)
    }
}

/// Replace all binary payloads only after allocating the shared signaled fence.
pub(super) fn set_binary_state(objects: &[Arc<DrmSyncobj>], signaled: bool) -> Result<(), i32> {
    let fence = signaled.then(signaled_stub).transpose()?;
    for object in objects {
        object.replace_fence(fence.clone());
    }
    Ok(())
}

/// Prepare every node before publishing the first point, so an allocation
/// failure cannot leave only a prefix of the timelines signaled.
pub(super) fn signal_points(objects: &[Arc<DrmSyncobj>], points: &[u64]) -> Result<(), i32> {
    if points.len() != objects.len() {
        return Err(-EINVAL);
    }
    let mut pending = Vec::new();
    pending
        .try_reserve_exact(objects.len())
        .map_err(|_| -ENOMEM)?;
    for _ in objects {
        pending.push((signaled_stub()?, PendingChain::new()?));
    }
    for ((object, &point), (fence, chain)) in objects.iter().zip(points).zip(pending) {
        object.add_point(chain, &fence, point);
    }
    Ok(())
}

#[cfg(axtest)]
mod tests {
    use core::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    #[axtest::axtest]
    fn reset_after_first_wakeup_preserves_all_notifications_for_the_submission() {
        struct Reader {
            object: alloc::sync::Weak<DrmSyncobj>,
            count: AtomicU32,
        }
        impl EventSignal for Reader {
            fn signal(&self) {
                if self.count.fetch_add(1, Ordering::Relaxed) == 0 {
                    self.object.upgrade().unwrap().replace_fence(None);
                }
            }
        }

        crate::compat::drm::runtime::init().unwrap();
        let object = DrmSyncobj::new().unwrap();
        let reader = Arc::new(Reader {
            object: Arc::downgrade(&object),
            count: AtomicU32::new(0),
        });
        let pending = WaitPoint::new(&object, 0, true).unwrap();
        for _ in 0..2 {
            object.register_eventfd(reader.clone(), 0, false).unwrap();
        }
        object.replace_fence(Some(signaled_stub().unwrap()));
        assert_eq!(reader.count.load(Ordering::Relaxed), 2);
        assert!(object.fence().is_none());
        assert!(matches!(pending.get(), Some(SubmittedPoint::Fence(_))));
    }

    #[axtest::axtest]
    fn timeline_signaled_point_is_waitable_and_query_returns_its_point() {
        crate::compat::drm::runtime::init().unwrap();
        let objects = [create_syncobj(false).unwrap()];
        let points = [17];
        assert_eq!(wait_syncobjs(&objects, &points, 0, 0, 0), Err(-EINVAL));
        signal_points(&objects, &points).unwrap();
        assert_eq!(wait_syncobjs(&objects, &points, 0, 0, 0), Ok(0));
        assert_eq!(objects[0].query_point(false), points[0]);

        // WAIT_ANY validates every requested point before returning a ready index.
        let pair = [objects[0].clone(), create_syncobj(false).unwrap()];
        let points = [17, 19];
        assert_eq!(wait_syncobjs(&pair, &points, 0, 0, 0), Err(-EINVAL));
        assert_eq!(
            wait_syncobjs(&pair, &points, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT, 0, 0),
            Ok(0)
        );
    }
}

#[cfg(all(test, not(axtest)))]
mod composite_wait_tests {
    use super::*;

    #[test]
    fn composite_snapshot_tracks_each_object_generation_independently() {
        let first = DrmSyncobj::new().unwrap();
        let second = DrmSyncobj::new().unwrap();
        first.generation.store(3, Ordering::Release);
        second.generation.store(9, Ordering::Release);

        let snapshot = CompositeSnapshot::new(&[first, second]);
        assert_eq!(snapshot.generations, [3, 9]);
    }
}
