// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Per-client Linux DRM sync objects and the lifetime of submitted points.
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{cell::Cell, ffi::c_int};

use ax_task::{
    sync::{WaitQueue, WaitQueueRegistration, wait_until_registered_deadline},
    time::MonotonicDeadline,
};
use linux_drm_uapi::uapi_drm_consts::{
    DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE,
    DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
};

use crate::compat::drm::{
    runtime::{
        config::{EINVAL, ENOENT, ENOMEM, ERESTARTSYS, ETIME},
        signal::signal_pending_current,
    },
    session::{descriptor::reserve_fd, handles::Handles},
    sync::fence::{
        EventSignal, FenceCallbackRegistration, FenceEvent, FenceEvents, FenceRef, PendingChain,
        SubmittedPoint, SyncobjWaitWake, chain_query_point, resolve_point, signaled_stub,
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
    wake: Option<Arc<SyncobjWaitWake>>,
    next: Option<Box<Subscription>>,
}

impl<'a> WaitPoint<'a> {
    fn new(
        object: &'a DrmSyncobj,
        point: u64,
        allow_future: bool,
        wake: Option<&Arc<SyncobjWaitWake>>,
    ) -> Result<Self, i32> {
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
            wake: wake.cloned(),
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
        self.waiters.notify_all();
        while let Some(mut node) = bound {
            bound = node.next.take();
            if let Some(wake) = &node.wake {
                wake.notify();
            }
        }
        ready.deliver();
        drop(retired);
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
        let entry = WaitPoint::new(self, point, wait_for_submit, None)?;
        if entry.get().is_none() {
            self.waiters
                .wait_timeout_until(core::time::Duration::from_nanos(WAIT_FOR_SUBMIT_NS), || {
                    entry.get().is_some() || signal_pending_current()
                });
        }
        match entry.get() {
            Some(SubmittedPoint::Fence(fence)) => Ok(fence.clone()),
            Some(SubmittedPoint::AlreadySignaled) => signaled_stub(),
            None if signal_pending_current() => Err(-ERESTARTSYS),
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
    let timeout = MonotonicDeadline::from_nanos(timeout_nsec.max(0) as u64)
        .expect("nonnegative Linux ktime fits the scheduler clock");
    let wake = Arc::try_new(SyncobjWaitWake::default()).map_err(|_| -ENOMEM)?;
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(objects.len())
        .map_err(|_| -ENOMEM)?;
    // New subscriptions go to the front. Drop them in reverse registration
    // order so cancelling repeated waits on one object takes linear time.
    for (object, &point) in objects.iter().zip(points).rev() {
        entries.push(WaitEntry::Point(WaitPoint::new(
            object,
            point,
            relaxed,
            Some(&wake),
        )?));
    }
    let deadline_hint =
        (flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE != 0).then_some(deadline_nsec as i64);
    let interrupted = Cell::new(false);
    loop {
        let mut all = true;
        for (index, entry) in entries.iter_mut().rev().enumerate() {
            if entry.check(wait_available, deadline_hint, &wake)? {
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
        if interrupted.get() {
            return Err(-ERESTARTSYS);
        }
        let changed = || entries.iter().any(WaitEntry::changed);
        let ready = &|| {
            if changed() {
                return true;
            }
            // Preserve Linux's zero-time poll and timeout-before-signal order
            // when there is no progress. The scheduler owns the actual timer.
            let pending = signal_pending_current()
                && ax_hal::time::monotonic_time_nanos() < timeout.as_nanos();
            interrupted.set(pending);
            pending
        };
        if wait_until_registered_deadline(
            timeout,
            ready,
            || (),
            |_, token| {
                let lease = wake.register(token);
                // Both producers publish before looking for a token. Rechecking
                // after publication closes the race without a per-object queue.
                if ready() {
                    WaitQueueRegistration::Retry(lease)
                } else {
                    WaitQueueRegistration::Armed(lease)
                }
            },
        ) {
            return Err(-ETIME);
        }
    }
}

enum WaitEntry<'a> {
    Point(WaitPoint<'a>),
    Completion(FenceCallbackRegistration),
    Ready,
}

impl WaitEntry<'_> {
    fn check(
        &mut self,
        available: bool,
        deadline_hint: Option<i64>,
        wake: &Arc<SyncobjWaitWake>,
    ) -> Result<bool, i32> {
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
                    && let Some(callback) = fence.watch(deadline_hint, wake)?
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
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use ax_hal::time::monotonic_time_nanos as now_ns;
    use ax_task::{
        sync::wait_until_registered,
        thread::{ThreadState, current::sleep_until},
    };
    use starry_signal::{SignalDisposition, SignalInfo, Signo};

    use super::*;
    use crate::{
        compat::drm::sync::dma_fence::dma_fence_signal,
        task::{
            PidReservation, PidReservationKind, ROOT_PID_NS, Tgid, Thread, Tid, UserThreadOptions,
            kernel_thread_builder, prepare_user_thread,
        },
    };

    fn deadline_at(ns: u64) -> MonotonicDeadline {
        MonotonicDeadline::from_nanos(ns).unwrap()
    }

    fn await_blocked(state: impl Fn() -> ThreadState) {
        let end = now_ns() + 2_000_000_000;
        while state() != ThreadState::Blocked {
            assert!(now_ns() < end, "syncobj waiter did not park");
            crate::task::yield_now();
        }
    }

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
        let pending = WaitPoint::new(&object, 0, true, None).unwrap();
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

    #[axtest::axtest]
    fn registered_wait_keeps_absolute_deadline_across_notifications() {
        use core::cell::RefCell;

        use ax_task::sync::WaitQueueWakeOutcome;

        let reject = |_: &mut (), _| -> WaitQueueRegistration<()> {
            panic!("already expired wait must not register a token")
        };
        assert!(wait_until_registered_deadline(
            MonotonicDeadline::ORIGIN,
            || false,
            || (),
            reject,
        ));
        assert!(!wait_until_registered_deadline(
            MonotonicDeadline::ORIGIN,
            || true,
            || (),
            reject,
        ));

        let wake = Arc::new(SyncobjWaitWake::default());
        let watchdog = Arc::new(AtomicBool::new(false));
        let attempts = Cell::new(0);
        let expired_token = RefCell::new(None);
        let start = now_ns();
        let deadline = deadline_at(start + 600_000_000);
        let notifier = kernel_thread_builder("registered-wait-notifier".into())
            .spawn({
                let wake = wake.clone();
                let watchdog = watchdog.clone();
                move || {
                    for offset in [200_000_000, 400_000_000] {
                        sleep_until(deadline_at(start + offset));
                        wake.notify();
                    }
                    // Escape a broken unbounded or rebased wait without passing it.
                    sleep_until(deadline_at(start + 800_000_000));
                    watchdog.store(true, Ordering::Release);
                    wake.notify();
                }
            })
            .unwrap();
        let timed_out = wait_until_registered_deadline(
            deadline,
            || watchdog.load(Ordering::Acquire),
            || (),
            |_, token| {
                attempts.set(attempts.get() + 1);
                *expired_token.borrow_mut() = Some(token.clone());
                let lease = wake.register(token);
                if watchdog.load(Ordering::Acquire) {
                    WaitQueueRegistration::Retry(lease)
                } else {
                    WaitQueueRegistration::Armed(lease)
                }
            },
        );
        notifier.join().unwrap();
        assert!(timed_out);
        assert!(attempts.get() >= 3, "both wakeups must precede expiry");
        let expired_token = expired_token.into_inner().unwrap();
        assert!(!expired_token.is_active());
        assert_eq!(expired_token.notify(), WaitQueueWakeOutcome::Stale);

        // Reuse the slot after timeout; the untimed API still reports selection.
        let done = Cell::new(false);
        assert!(wait_until_registered(
            || done.get(),
            || (),
            |_, token| {
                let lease = wake.register(token);
                // A prior timeout cannot select the newly registered wait.
                assert_eq!(expired_token.notify(), WaitQueueWakeOutcome::Stale);
                done.set(true);
                // Deliver before the registration callback returns/parks.
                wake.notify();
                WaitQueueRegistration::Armed(lease)
            },
        ));
    }

    #[axtest::axtest]
    fn syncobj_zero_and_finite_waits_time_out_without_completion() {
        let object = create_syncobj(false).unwrap();
        let fence = FenceRef::software().unwrap();
        object.submit(fence.clone(), 0).unwrap();
        let objects = [object];
        assert_eq!(wait_syncobjs(&objects, &[0], 0, 0, 0), Err(-ETIME));

        let end = now_ns() + 50_000_000;
        let fallback = kernel_thread_builder("syncobj-timeout-fallback".into())
            .spawn(move || {
                sleep_until(deadline_at(end + 250_000_000));
                // SAFETY: This thread owns a live reference to the fence.
                unsafe { dma_fence_signal(fence.as_ptr()) };
            })
            .unwrap();
        let outcome = wait_syncobjs(&objects, &[0], 0, end as i64, 0);
        assert!(now_ns() >= end, "syncobj wait returned before expiry");
        fallback.join().unwrap();
        assert_eq!(outcome, Err(-ETIME));
    }

    #[axtest::axtest]
    fn syncobj_availability_and_completion_wake_their_registered_waiters() {
        let pending = create_syncobj(false).unwrap();
        let other = create_syncobj(true).unwrap();
        let fence = FenceRef::software().unwrap();
        let available = kernel_thread_builder("syncobj-available".into())
            .spawn({
                let objects = [create_syncobj(false).unwrap(), pending.clone()];
                move || {
                    let end = now_ns() + 2_000_000_000;
                    assert_eq!(
                        wait_syncobjs(
                            &objects,
                            &[0, 0],
                            DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE,
                            end as i64,
                            0,
                        ),
                        Ok(1),
                    );
                    assert!(now_ns() < end, "submission did not wake the waiter");
                }
            })
            .unwrap();
        await_blocked(|| available.state());
        pending.submit(fence.clone(), 0).unwrap();
        available.join().unwrap();

        let completed = kernel_thread_builder("syncobj-completed".into())
            .spawn(move || {
                let end = now_ns() + 2_000_000_000;
                assert_eq!(
                    wait_syncobjs(
                        &[other, pending],
                        &[0, 0],
                        DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
                        end as i64,
                        0,
                    ),
                    Ok(0),
                );
                assert!(now_ns() < end, "fence completion did not wake the waiter");
            })
            .unwrap();
        await_blocked(|| completed.state());
        // SAFETY: This test retains the live software fence through signaling.
        unsafe { dma_fence_signal(fence.as_ptr()) };
        completed.join().unwrap();
    }

    #[axtest::axtest]
    fn syncobj_signal_cancels_a_pending_submission() {
        let object = create_syncobj(false).unwrap();
        let waiter = object.clone();
        let reservation =
            PidReservation::reserve(&ROOT_PID_NS, PidReservationKind::ProcessLeader).unwrap();
        let identity = reservation.identity();
        let process = crate::task::new_test_process_data(
            identity.clone(),
            identity.acquire_role::<Tgid>().unwrap(),
        );
        crate::mm::copy_from_kernel(&mut process.pin_aspace().unwrap().lock()).unwrap();
        let thread = Thread::new(
            identity.clone(),
            identity.acquire_role::<Tid>().unwrap(),
            process,
            None,
            Default::default(),
            scope_local::Scope::new(),
        )
        .unwrap();
        let task = prepare_user_thread(
            move || {
                // A caught signal remains deliverable even if the fixture has PID 1.
                unsafe extern "C" fn handler(_: i32) {}
                let current = crate::task::current_user_task();
                current
                    .as_thread()
                    .signal()
                    .process()
                    .actions()
                    .lock_irqsave()[Signo::SIGUSR1]
                    .disposition = SignalDisposition::Handler(handler);
                let objects = [waiter];
                let flags = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT;
                let timeout = (now_ns() + 2_000_000_000) as i64;
                assert_eq!(
                    wait_syncobjs(&objects, &[0], flags, timeout, 0),
                    Err(-ERESTARTSYS)
                );
                assert_eq!(wait_syncobjs(&objects, &[0], flags, 0, 0), Err(-ETIME));
            },
            thread,
            UserThreadOptions::new("syncobj-signal").unwrap(),
        )
        .unwrap()
        .stage()
        .unwrap()
        .activate();
        await_blocked(|| task.state());
        crate::task::send_signal_to_task(&task, None, Some(SignalInfo::new_kernel(Signo::SIGUSR1)))
            .unwrap();
        assert_eq!(task.join(), 0);
        assert!(object.state.lock().subscriptions.is_none());
        drop(reservation);
    }
}
