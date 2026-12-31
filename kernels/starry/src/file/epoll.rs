// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// Copyright (C) 2025 Azure-stars <Azure_stars@126.com>
// Copyright (C) 2025 Yuekai Jia <equation618@gmail.com>
// See LICENSES for license details.
//
// This file has been modified by KylinSoft on 2025.

use alloc::{
    collections::vec_deque::VecDeque,
    sync::{Arc, Weak},
    task::Wake,
    vec::Vec,
};
use core::{
    hash::{Hash, Hasher},
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering},
    task::Waker,
};

use ax_lazyinit::OnceLock;
use axpoll::{
    ExclusiveConsumer, ExclusiveRegistrationSink, IoEvents, PollRegistrar, SharedObserver,
    SharedRegistrationSink,
};
use axpoll_set::PollSet;
use bitflags::bitflags;
use hashbrown::HashMap;
use linux_raw_sys::general::{EPOLLET, EPOLLEXCLUSIVE, EPOLLONESHOT, epoll_event};

#[cfg(all(test, axtest))]
use super::epoll_axtest::{
    epoll_add_test_barrier, epoll_callback_release_parked_owner_for_test,
    record_epoll_inner_drop_for_test, record_epoll_notify_worker_thread_for_test,
};
#[cfg(all(test, axtest))]
use super::epoll_topology::epoll_topology_lock_is_held_for_test;
use super::epoll_topology::{
    EpollTopology, EpollTopologyLink, commit_nested_link, detach_nested_link, lock_epoll_topology,
    prepare_nested_link, reserve_nested_link,
};
#[cfg(not(all(test, not(axtest))))]
use crate::sync::Mutex;
use crate::{
    StarryError, StarryResult,
    file::{FileLike, get_file_like, signalfd::Signalfd},
    sync::RawSpinLock,
    task::{ProcessData, WeakUserTaskRef, current_user_task, future::IrqNotify},
};

static EPOLL_NOTIFY: IrqNotify = IrqNotify::new();
static EPOLL_NOTIFY_QUEUE: RawSpinLock<()> = RawSpinLock::new(());
static EPOLL_NOTIFY_HEAD: AtomicPtr<EpollInner> = AtomicPtr::new(ptr::null_mut());
static EPOLL_NOTIFY_STARTED: OnceLock<()> = OnceLock::new();
/// Published once by the notification worker before it first enters its wait
/// loop. Axtest uses it to wait for worker startup instead of racing the first
/// `EPOLL_NOTIFY.wait` registration; production builds compile it away.
#[cfg(all(test, axtest))]
static EPOLL_NOTIFY_WORKER_READY: AtomicBool = AtomicBool::new(false);

pub(crate) fn start_epoll_notify_worker() {
    EPOLL_NOTIFY_STARTED.call_once(|| {
        crate::task::kernel_thread_builder("epoll-notify".into())
            .spawn(|| {
                // Publish readiness before the first notification registration
                // so an axtest can observe that this thread has actually been
                // scheduled rather than racing its startup. The thread identity
                // precedes the readiness flag so an acquire on the flag also
                // publishes the identity.
                #[cfg(all(test, axtest))]
                record_epoll_notify_worker_thread_for_test();
                #[cfg(all(test, axtest))]
                EPOLL_NOTIFY_WORKER_READY.store(true, Ordering::Release);
                loop {
                    EPOLL_NOTIFY.wait();
                    let mut current = {
                        let _queue = EPOLL_NOTIFY_QUEUE.lock_irqsave();
                        EPOLL_NOTIFY_HEAD.swap(ptr::null_mut(), Ordering::AcqRel)
                    };
                    while !current.is_null() {
                        let epoll = unsafe {
                            // SAFETY: queue insertion transfers exactly one strong
                            // reference through Arc::into_raw. The queue lock gives
                            // this sole consumer exclusive ownership of the detached
                            // list, so each node is reconstructed exactly once.
                            Arc::from_raw(current)
                        };
                        let next = epoll.notify_next.swap(ptr::null_mut(), Ordering::Acquire);
                        let state = epoll.notify_state.swap(0, Ordering::SeqCst);
                        for _ in 0..state / NOTIFY_DEFERRED_REF {
                            unsafe {
                                // SAFETY: each count is a strong reference that a
                                // callback handed over without dropping it, and the
                                // reconstructed node keeps the count above zero.
                                Arc::decrement_strong_count(Arc::as_ptr(&epoll));
                            }
                        }
                        epoll.flush_ready_waiters();
                        current = next;
                    }
                }
            })
            .expect("failed to spawn epoll notification worker");
    });
}

/// Waits, with a bounded budget, for the notification worker to publish its
/// startup readiness.
///
/// Returns `false` if the worker never reached its wait loop because it was
/// never scheduled or the spawn silently failed, so an axtest can distinguish
/// a startup race from a deferred-wake delivery failure.
#[cfg(all(test, axtest))]
pub(super) fn wait_epoll_notify_worker_ready() -> bool {
    for _ in 0..EPOLL_NOTIFY_WORKER_READY_YIELDS {
        if EPOLL_NOTIFY_WORKER_READY.load(Ordering::Acquire) {
            return true;
        }
        crate::task::yield_now();
    }
    EPOLL_NOTIFY_WORKER_READY.load(Ordering::Acquire)
}

/// Bounded yield budget for the worker startup handshake.
#[cfg(all(test, axtest))]
const EPOLL_NOTIFY_WORKER_READY_YIELDS: usize = 4096;

/// `EpollInner::notify_state` bit set from queueing an epoll for the
/// notification worker until the worker takes it off the queue.
#[cfg(not(all(test, not(axtest))))]
const NOTIFY_QUEUED: usize = 1;
/// `EpollInner::notify_state` unit for one strong reference handed to the
/// notification worker by a poll callback.
const NOTIFY_DEFERRED_REF: usize = 2;

pub struct EpollEvent {
    pub events: IoEvents,
    pub user_data: u64,
}

bitflags! {
    /// Flags for the entries in the `epoll` instance.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct EpollFlags: u32 {
        const EDGE_TRIGGER = EPOLLET;
        const ONESHOT = EPOLLONESHOT;
        const EXCLUSIVE = EPOLLEXCLUSIVE;
    }
}

/// Interest trigger mode
#[derive(Debug, Clone, Copy)]
enum TriggerMode {
    /// Level-triggered: until the condition is cleared
    Level,
    /// Edge-triggered: only notify when the condition changes
    Edge,
    /// One-shot: notify only once
    OneShot { fired: bool },
}

impl TriggerMode {
    fn from_flags(flags: EpollFlags) -> Self {
        if flags.contains(EpollFlags::ONESHOT) {
            TriggerMode::OneShot { fired: false }
        } else if flags.contains(EpollFlags::EDGE_TRIGGER) {
            TriggerMode::Edge
        } else {
            TriggerMode::Level
        }
    }

    // return should notify and new mode
    fn should_notify(&self) -> (bool, Self) {
        match self {
            TriggerMode::Level => {
                // LT: always notify
                (true, *self)
            }
            // if we could wake, we need notify
            TriggerMode::Edge => (true, TriggerMode::Edge),
            TriggerMode::OneShot { fired } => {
                // ONESHOT: 只触发一次
                if *fired {
                    (false, *self)
                } else {
                    (true, TriggerMode::OneShot { fired: true })
                }
            }
        }
    }

    fn is_enabled(&self) -> bool {
        match self {
            TriggerMode::OneShot { fired } => !fired,
            _ => true,
        }
    }
}

enum ConsumeResult {
    Event {
        event: EpollEvent,
        old_mode: TriggerMode,
        keep_ready: bool,
    },
    // no event and should remove ready list
    NoEvent,
}

/// Result of rechecking one interest's readiness in the calling task's
/// context.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InterestReadiness {
    /// The current context observed matching readiness.
    Ready,
    /// Not ready here, and this context owns the interest's registration, so
    /// the candidate may be retired and its lease re-armed.
    Stale,
    /// Not ready here, but the registration lease belongs to another thread or
    /// to the forked parent process, so this context must preserve the
    /// candidate for its owner.
    Foreign,
}

/// Whether a recheck found a matching event after a stale candidate was
/// re-armed, or only cleaned it up. The stale handler decides the wake
/// accounting from this outcome.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StaleCleanup {
    /// The recheck observed a new match and restored the candidate at the
    /// head of the queue.
    Republished,
    /// No match was visible; the candidate was released (or kept as a new tail
    /// candidate when a notification arrived while it was owned).
    Retired,
}

fn match_ready_events(current: IoEvents, interested: IoEvents) -> IoEvents {
    (current & interested) | (current & IoEvents::ALWAYS_POLL)
}

fn register_events(interested: IoEvents) -> IoEvents {
    interested | IoEvents::ALWAYS_POLL
}

#[derive(Clone)]
struct EntryKey {
    fd: i32,
    file: Weak<dyn FileLike>,
}

impl EntryKey {
    fn is_live(&self) -> bool {
        self.file.strong_count() != 0
    }

    fn new(fd: i32) -> StarryResult<Self> {
        let file = get_file_like(fd)?;
        if !file.supports_epoll() {
            return Err(StarryError::OperationNotPermitted);
        }
        Ok(Self {
            fd,
            file: Arc::downgrade(&file),
        })
    }

    #[inline]
    fn get_file(&self) -> Option<Arc<dyn FileLike>> {
        // Axtest-only observation point: upgrading the target while the
        // global topology lock is held can turn that temporary reference
        // into the last one and destroy the file under the lock. Record the
        // violation and, when a test parked the file's last external
        // reference, release it so the destruction happens here, exactly as
        // a concurrent close of the target fd completing at this point
        // would. Production builds compile this away.
        #[cfg(all(test, axtest))]
        {
            if epoll_topology_lock_is_held_for_test() {
                super::epoll_axtest::observe_entry_key_upgrade_under_topology_lock_for_test(
                    &self.file,
                );
            }
        }
        self.file.upgrade()
    }

    #[cfg(test)]
    fn for_test(fd: i32, file: &Arc<dyn FileLike>) -> Self {
        Self {
            fd,
            file: Arc::downgrade(file),
        }
    }
}

impl Hash for EntryKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.fd, self.file.as_ptr()).hash(state);
    }
}

impl PartialEq for EntryKey {
    fn eq(&self, other: &Self) -> bool {
        self.fd == other.fd && Weak::ptr_eq(&self.file, &other.file)
    }
}

impl Eq for EntryKey {}

/// Membership of an interest in the epoll ready queue.
///
/// Every transition that also changes the queue contents runs while the
/// `ready_queue` lock is held, so the queue contents and the membership always
/// agree; the ownership-only transitions between `Claimed` and `Idle` run
/// without that lock and rely on the same compare-and-swap protocol as the
/// publishers:
///
/// * `Idle -> Queued` by the one publisher that marks the interest ready;
/// * `Queued -> Claimed` by the scan that pops the entry to deliver it;
/// * `Queued -> Idle` by the scan that drops a stale entry;
/// * `Claimed -> ClaimedNotified` by a publisher that finds the interest owned
///   by a delivering scan, remembering the new readiness;
/// * `Claimed|ClaimedNotified -> Queued` when the delivering scan re-appends a
///   level-ready entry or a readiness published while it owned the interest,
///   and `Claimed|ClaimedNotified -> Idle` when it is done with it.
///
/// A publisher that finds `Queued` must not append a duplicate, one that finds
/// `Claimed` records the readiness instead of appending, and a cleaner that
/// finds `Claimed` must not touch the entry: the scan that claimed it owns the
/// decision. The delivering scan is the only one that re-appends an interest it
/// claimed, so one wait never delivers the same interest twice. This is Linux'
/// `EP_UNACTIVE_PTR` link ownership expressed as an explicit state.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum ReadyMembership {
    /// Not linked in the ready queue and not owned by any scan.
    Idle            = 0,
    /// Linked in `EpollInner::ready_queue` exactly once.
    Queued          = 1,
    /// Popped from the ready queue and owned by the scanning waiter.
    Claimed         = 2,
    /// Owned by the scanning waiter, with a readiness published while the scan
    /// still held the interest. The scan queues it for the next wait.
    ClaimedNotified = 3,
}

struct EpollInterest {
    key: EntryKey,
    event: EpollEvent,
    nested_link: Option<EpollTopologyLink>,
    // Linux keeps inherited signalfd descriptors readable after fork, but an
    // inherited epoll interest must not observe signals directed to the child.
    // A weak owner preserves same-process waiter refreshes without extending
    // the originating process lifetime.
    signalfd_registration_owner: Option<Weak<ProcessData>>,
    // Thread that owns the current signalfd registration lease. The reference
    // is weak and generation-checked, so a dead thread or a reused registry
    // slot never matches the caller. It is written together with the
    // registration under the instance scan guard.
    registration_thread: RawSpinLock<Option<WeakUserTaskRef>>,
    mode: RawSpinLock<TriggerMode>,
    exclusive: bool,
    ready_membership: AtomicU8,
    owner_repoll_pending: AtomicBool,
    registration: RawSpinLock<Option<InterestRegistration>>,
}

enum InterestRegistration {
    Shared(PollRegistrar<SharedObserver>),
    Exclusive(PollRegistrar<ExclusiveConsumer>),
}

impl EpollInterest {
    fn new(
        key: EntryKey,
        event: EpollEvent,
        flags: EpollFlags,
        nested_link: Option<EpollTopologyLink>,
        is_signalfd: bool,
    ) -> Self {
        Self {
            signalfd_registration_owner: is_signalfd
                .then(|| Arc::downgrade(&current_user_task().as_thread().proc_data)),
            registration_thread: RawSpinLock::new(None),
            key,
            event,
            nested_link,
            mode: RawSpinLock::new(TriggerMode::from_flags(flags)),
            exclusive: flags.contains(EpollFlags::EXCLUSIVE),
            ready_membership: AtomicU8::new(ReadyMembership::Idle as u8),
            owner_repoll_pending: AtomicBool::new(false),
            registration: RawSpinLock::new(None),
        }
    }

    #[inline]
    fn is_exclusive(&self) -> bool {
        self.exclusive
    }

    #[inline]
    fn is_enabled(&self) -> bool {
        self.mode.lock_irqsave().is_enabled()
    }

    #[inline]
    fn is_edge_triggered(&self) -> bool {
        matches!(*self.mode.lock_irqsave(), TriggerMode::Edge)
    }

    #[inline]
    fn ready_membership(&self) -> ReadyMembership {
        match self.ready_membership.load(Ordering::Acquire) {
            0 => ReadyMembership::Idle,
            1 => ReadyMembership::Queued,
            2 => ReadyMembership::Claimed,
            3 => ReadyMembership::ClaimedNotified,
            _ => unreachable!("invalid epoll ready membership"),
        }
    }

    /// Whether this interest is linked in the ready queue.
    #[cfg(all(test, not(axtest)))]
    #[inline]
    fn is_in_queue(&self) -> bool {
        self.ready_membership() == ReadyMembership::Queued
    }

    #[inline]
    fn transition_ready(&self, from: ReadyMembership, to: ReadyMembership) -> bool {
        self.ready_membership
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Returns the events of `file` that match this interest.
    ///
    /// A nested epoll target is rechecked through its depth-aware query
    /// instead of `Pollable::poll`, so the child scan runs at the real nesting
    /// depth and never re-enters the top-level entry point.
    fn matched_events(&self, file: &dyn FileLike, depth: usize) -> IoEvents {
        let current = match file.downcast_ref::<Epoll>() {
            Some(child) => {
                if child.inner.has_ready_events_at_depth(depth + 1) {
                    IoEvents::IN
                } else {
                    IoEvents::empty()
                }
            }
            None => file.poll(),
        };
        match_ready_events(current, self.event.events)
    }

    /// Classifies this interest's readiness in the calling task's context.
    ///
    /// The current context always governs readiness (signalfd readiness
    /// includes the calling thread's pending signals), but it may only destroy
    /// or re-arm a candidate it owns: another thread of the same process or a
    /// forked child must not steal the owner's registration lease.
    fn recheck_readiness(&self, file: &dyn FileLike, depth: usize) -> InterestReadiness {
        if !self.matched_events(file, depth).is_empty() {
            return InterestReadiness::Ready;
        }
        if self.registration_belongs_to_current_context() {
            InterestReadiness::Stale
        } else {
            InterestReadiness::Foreign
        }
    }

    /// Whether the current task may retire or re-arm this interest's
    /// candidate when its own poll does not see readiness.
    fn registration_belongs_to_current_context(&self) -> bool {
        if self.signalfd_registration_owner.is_none() {
            return true;
        }
        if !self.can_refresh_waker_from_current_process() {
            return false;
        }
        match *self.registration_thread.lock_irqsave() {
            Some(thread) => match thread.upgrade() {
                Ok(Some(owner)) => owner.id() == current_user_task().id(),
                _ => false,
            },
            // No lease is bound to a thread yet, so there is nothing to steal.
            None => true,
        }
    }

    fn consume(&self, file: &dyn FileLike, depth: usize) -> ConsumeResult {
        let matched = self.matched_events(file, depth);

        // not ready
        if matched.is_empty() {
            return ConsumeResult::NoEvent;
        }

        let mut mode = self.mode.lock_irqsave();
        let old_mode = *mode;
        let (should_notify, new_mode) = mode.should_notify();
        trace!(
            "consume fd: {} matches {:?} should notify: {} ",
            self.key.fd, matched, should_notify
        );

        if !should_notify {
            return ConsumeResult::NoEvent;
        }

        *mode = new_mode;

        let event = EpollEvent {
            events: matched,
            user_data: self.event.user_data,
        };

        ConsumeResult::Event {
            event,
            old_mode,
            keep_ready: matches!(*mode, TriggerMode::Level),
        }
    }

    fn restore_mode(&self, mode: TriggerMode) {
        *self.mode.lock_irqsave() = mode;
    }

    fn can_refresh_waker_from_current_process(&self) -> bool {
        self.signalfd_registration_owner
            .as_ref()
            .is_none_or(|owner| {
                owner.upgrade().is_some_and(|owner| {
                    Arc::ptr_eq(&owner, &current_user_task().as_thread().proc_data)
                })
            })
    }

    fn request_owner_repoll(&self) -> bool {
        self.owner_repoll_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn requires_owner_repoll(&self) -> bool {
        self.is_edge_triggered() && self.signalfd_registration_owner.is_some()
    }

    fn take_owner_repoll_request(&self) -> bool {
        self.can_refresh_waker_from_current_process()
            && self.owner_repoll_pending.swap(false, Ordering::AcqRel)
    }

    fn registration_is_armed(&self) -> bool {
        match &*self.registration.lock_irqsave() {
            Some(InterestRegistration::Shared(registrar)) => registrar.is_armed(),
            Some(InterestRegistration::Exclusive(registrar)) => registrar.is_armed(),
            None => false,
        }
    }

    /// Whether the thread that installed the current signalfd registration
    /// still exists. A lease bound to an exited thread can never wake any
    /// waiter, so a legal epoll waiter may replace it even while armed.
    fn registration_owner_thread_is_live(&self) -> bool {
        if self.signalfd_registration_owner.is_none() {
            return true;
        }
        match *self.registration_thread.lock_irqsave() {
            Some(thread) => matches!(thread.upgrade(), Ok(Some(_))),
            // No task-bound lease exists.
            None => true,
        }
    }

    fn replace_registration(&self, registration: Option<InterestRegistration>) {
        let previous = core::mem::replace(&mut *self.registration.lock_irqsave(), registration);
        if let Some(mut previous) = previous {
            previous.clear();
        }
    }

    /// Releases the registration lease and the thread binding it carried.
    fn clear_registration(&self) {
        self.replace_registration(None);
        *self.registration_thread.lock_irqsave() = None;
    }

    /// Records the calling thread as the owner of the registration lease that
    /// was just installed. Only signalfd registrations bind to a thread; every
    /// other registration leaves the binding empty.
    fn record_registration_thread(&self) {
        let binding = if self.signalfd_registration_owner.is_some() {
            Some(current_user_task().downgrade())
        } else {
            None
        };
        *self.registration_thread.lock_irqsave() = binding;
    }
}

impl InterestRegistration {
    fn clear(&mut self) {
        match self {
            Self::Shared(registrar) => registrar.clear(),
            Self::Exclusive(registrar) => registrar.clear(),
        }
    }
}

const REGISTRATION_WAKE_REGISTERING: u8 = 0;
const REGISTRATION_WAKE_PENDING: u8 = 1;
const REGISTRATION_WAKE_REGISTERED: u8 = 2;

struct RegistrationWakeState(AtomicU8);

impl RegistrationWakeState {
    fn new() -> Self {
        Self(AtomicU8::new(REGISTRATION_WAKE_REGISTERING))
    }

    fn request_publish(&self) -> bool {
        let mut state = self.0.load(Ordering::Acquire);
        loop {
            match state {
                REGISTRATION_WAKE_REGISTERING => match self.0.compare_exchange(
                    REGISTRATION_WAKE_REGISTERING,
                    REGISTRATION_WAKE_PENDING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return false,
                    Err(observed) => state = observed,
                },
                REGISTRATION_WAKE_PENDING => return false,
                REGISTRATION_WAKE_REGISTERED => return true,
                _ => unreachable!("invalid epoll registration wake state"),
            }
        }
    }

    fn finish_register(&self) -> bool {
        let previous = self.0.swap(REGISTRATION_WAKE_REGISTERED, Ordering::AcqRel);
        debug_assert_ne!(previous, REGISTRATION_WAKE_REGISTERED);
        previous == REGISTRATION_WAKE_PENDING
    }
}

struct InterestWaker {
    epoll: Weak<EpollInner>,
    key: EntryKey,
    interest: Weak<EpollInterest>,
    registration_wake: RegistrationWakeState,
}

impl Wake for InterestWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // The single state modification order hands each wake to exactly one
        // publisher: registration completion or this callback.
        if self.registration_wake.request_publish() {
            self.publish();
        }
    }
}

impl InterestWaker {
    fn new(epoll: &Arc<EpollInner>, interest: &Arc<EpollInterest>) -> Arc<Self> {
        Arc::new(Self {
            epoll: Arc::downgrade(epoll),
            key: interest.key.clone(),
            interest: Arc::downgrade(interest),
            registration_wake: RegistrationWakeState::new(),
        })
    }

    fn finish_register(&self, ready: bool) {
        let had_deferred_wake = self.registration_wake.finish_register();
        if ready || had_deferred_wake {
            self.publish();
        }
    }

    fn publish(&self) {
        let Some(epoll) = self.epoll.upgrade() else {
            return;
        };
        // Gives the ownership-handoff axtest a deterministic last-reference
        // window inside the callback; a no-op unless that test armed it.
        #[cfg(all(test, axtest))]
        epoll_callback_release_parked_owner_for_test(&epoll);
        epoll.publish_from_callback(&self.key, &self.interest);
        // Callbacks may run with interrupts disabled under the waking source's
        // lock. A concurrent close can leave this reference as the last one,
        // and destroying the interests there may sleep.
        EpollInner::release_from_callback(epoll);
    }
}

pub(super) struct EpollInner {
    interests: RawSpinLock<HashMap<EntryKey, Arc<EpollInterest>>>,
    pub(super) topology: EpollTopology,
    ready_queue: RawSpinLock<VecDeque<ReadyEntry>>,
    /// Task-context owner of this instance's scan/delivery/control
    /// transaction. `has_ready_events`, `poll_events_with`, ADD/MOD/DEL and the
    /// task-context registration refresh all run under this guard, so at most
    /// one task scans or mutates the ready queue at a time. Callbacks never
    /// take it: they merge readiness using the short IRQ-safe `ready_queue`
    /// critical section and hand references to the notification worker.
    #[cfg(not(all(test, not(axtest))))]
    scan_lock: Mutex<()>,
    #[cfg(all(test, not(axtest)))]
    scan_lock: std::sync::Mutex<()>,
    poll_ready: PollSet,
    pending_wakes: AtomicUsize,
    /// Nesting depth of in-flight wake delivery. A waker callback re-enters
    /// this epoll through its collect scan; a nested delivery would consume
    /// exclusive waiters before the current publish wave finished enqueuing
    /// its interests. Nested calls accumulate into `pending_wakes` and the
    /// outermost delivery owns the fan-out.
    wake_delivery_depth: AtomicUsize,
    notify_state: AtomicUsize,
    notify_next: AtomicPtr<EpollInner>,
}

/// Outcome of appending an interest to the ready queue.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadyEnqueue {
    /// The interest was appended to the ready queue.
    Enqueued,
    /// The interest was already queued, so nothing changed.
    AlreadyQueued,
    /// A scan owns the interest, so the readiness was recorded for it to queue
    /// the interest for the next wait.
    Noted,
}

/// A ready-queue slot. `rearmed` marks a candidate linked back after a
/// scan visited it (level-triggered re-arm, merged notifications, and
/// candidates preserved for another context); slots without it are
/// unvisited. The queue keeps every unvisited slot ahead of every
/// re-armed one, so claim order always visits fresh readiness before
/// re-armed candidates, exactly as `poll_events_with_locked` documents.
#[derive(Clone)]
struct ReadyEntry {
    interest: Weak<EpollInterest>,
    rearmed: bool,
}

impl ReadyEntry {
    fn fresh(interest: Weak<EpollInterest>) -> Self {
        Self {
            interest,
            rearmed: false,
        }
    }

    fn rearmed(interest: Weak<EpollInterest>) -> Self {
        Self {
            interest,
            rearmed: true,
        }
    }
}

/// Outcome of taking the next candidate from the ready queue.
enum ReadyClaim {
    /// The front candidate was popped and is now owned by the scanning task.
    Claimed(Arc<EpollInterest>),
    /// The front entry named an already destroyed interest and was discarded.
    Skipped,
    /// No queued entry remains.
    Empty,
}

/// Queue position a finished candidate is linked back to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkPosition {
    /// Original FIFO position: used to restore a ready or failed candidate.
    Front,
    /// Behind every unvisited entry: used for LT re-arm, merged notifications,
    /// and candidates preserved for another context.
    Tail,
}

/// Result of finishing a claimed candidate by linking it back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FinishLink {
    /// The candidate was not owned by the scanner, so nothing was linked.
    Ignored,
    /// The scanner linked the candidate itself.
    Linked,
    /// A notification arrived while the scanner owned the candidate and was
    /// merged into this single link; its callback already published the wake.
    MergedNotified,
}

impl Default for EpollInner {
    fn default() -> Self {
        Self {
            interests: RawSpinLock::new(HashMap::new()),
            topology: EpollTopology::default(),
            ready_queue: RawSpinLock::new(VecDeque::new()),
            #[cfg(not(all(test, not(axtest))))]
            scan_lock: Mutex::new(()),
            #[cfg(all(test, not(axtest)))]
            scan_lock: std::sync::Mutex::new(()),
            poll_ready: PollSet::new(),
            pending_wakes: AtomicUsize::new(0),
            wake_delivery_depth: AtomicUsize::new(0),
            notify_state: AtomicUsize::new(0),
            notify_next: AtomicPtr::new(ptr::null_mut()),
        }
    }
}

/// Acquires this instance's scan-owner lock for a task-context operation at
/// `depth` (0 for a top-level operation, +1 per nested epoll edge for lockdep
/// subclass validation).
#[cfg(not(all(test, not(axtest))))]
fn lock_epoll_scan(inner: &EpollInner, depth: usize) -> crate::sync::MutexGuard<'_, ()> {
    if depth == 0 {
        inner.scan_lock.lock()
    } else {
        inner.scan_lock.lock_nested(depth as u32)
    }
}

/// Acquires this instance's scan-owner lock; the host test build has no
/// lockdep subclass validation.
#[cfg(all(test, not(axtest)))]
fn lock_epoll_scan<'a>(inner: &'a EpollInner, _depth: usize) -> std::sync::MutexGuard<'a, ()> {
    inner.scan_lock.lock().expect("epoll scan lock poisoned")
}

/// Records the releasing context of a watched epoll for the ownership-handoff
/// axtest; production builds compile this away.
#[cfg(all(test, axtest))]
impl Drop for EpollInner {
    fn drop(&mut self) {
        record_epoll_inner_drop_for_test(self);
    }
}

impl EpollInner {
    /// Reports whether at least one queued interest is still ready.
    ///
    /// A queued entry can go stale without an epoll_wait cycle: a direct
    /// read() of the watched file drains the pending data, but the interest
    /// stays in the ready queue. An entry that is no longer ready (or whose
    /// target is gone or disabled) is dropped from the queue here, matching
    /// Linux' `__ep_eventpoll_poll()` recheck: keeping its queue membership
    /// would suppress the next legitimate wakeup.
    ///
    /// This is the query operation and owns nothing it finds: it holds this
    /// instance's scan guard, claims the candidates present when the scan
    /// starts in one bounded linear pass, and stops at the first entry that is
    /// really ready (leaving the rest of the queue untouched). It never
    /// consumes an event or changes an ONESHOT/EDGE commitment, and retires
    /// only the candidates it may own; tombstones and rotations only move a
    /// candidate that belongs to another context to the tail.
    pub(super) fn has_ready_events(self: &Arc<Self>) -> bool {
        self.has_ready_events_at_depth(0)
    }

    /// Depth-aware readiness query used for nested epoll edges; `depth` is the
    /// current nesting depth for lockdep subclass validation.
    pub(super) fn has_ready_events_at_depth(self: &Arc<Self>, depth: usize) -> bool {
        let _scan = lock_epoll_scan(self, depth);
        // Bound the walk by the entries present when the scan starts: every
        // claim removes one entry, so candidates linked while the pass runs
        // are never visited a second time.
        let mut budget = self.ready_queue_len();
        while budget > 0 {
            let interest = match self.claim_next_ready() {
                ReadyClaim::Claimed(interest) => interest,
                ReadyClaim::Skipped => {
                    budget -= 1;
                    continue;
                }
                ReadyClaim::Empty => break,
            };
            budget -= 1;

            if !interest.is_enabled() {
                let _ = self.refresh_waker(&interest, false, depth);
                self.finish_ready_discarded(&interest);
                continue;
            }
            let Some(file) = interest.key.get_file() else {
                let _ = self.refresh_waker(&interest, false, depth);
                self.finish_ready_discarded(&interest);
                continue;
            };
            match interest.recheck_readiness(file.as_ref(), depth) {
                InterestReadiness::Ready => {
                    // First confirmed ready entry: restore its position at the
                    // head and stop; unvisited entries keep their order and a
                    // repeated poll of a ready interest wakes nobody.
                    let _ = self.finish_ready_linked(&interest, LinkPosition::Front);
                    return true;
                }
                InterestReadiness::Foreign => {
                    // The registration belongs to another thread or process:
                    // report this context's real result and keep the candidate
                    // by rotating it to the tail. A consumed lease is re-armed
                    // by its owner, so only ask that owner to refresh once.
                    let _ = self.finish_ready_linked(&interest, LinkPosition::Tail);
                    if !interest.registration_is_armed() && interest.request_owner_repoll() {
                        self.defer_ready_waiters(1);
                    }
                }
                InterestReadiness::Stale => {
                    if self.retire_stale_candidate(&interest, depth) == StaleCleanup::Republished {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Retires or re-arms one claimed candidate that was stale in the owning
    /// context, then finishes it under the ready-queue lock.
    ///
    /// A source without a waiter-context binding can be re-armed from any
    /// context. A signalfd lease belongs to the thread that installed it, so
    /// only that owner thread reaches this path; another thread or a forked
    /// child keeps the candidate in place through `InterestReadiness::Foreign`.
    fn retire_stale_candidate(
        self: &Arc<Self>,
        interest: &Arc<EpollInterest>,
        depth: usize,
    ) -> StaleCleanup {
        // Only a consumed lease is re-registered; an armed lease is kept.
        let _ = self.refresh_waker(interest, false, depth);
        let ready = interest.is_enabled()
            && interest
                .key
                .get_file()
                .is_some_and(|file| !interest.matched_events(file.as_ref(), depth).is_empty());
        if ready {
            // Readiness observed after the re-arm closes the retire window.
            // Restore the candidate at the head and defer one wake for the
            // new match unless a callback already published that wake.
            let link = self.finish_ready_linked(interest, LinkPosition::Front);
            if link == FinishLink::Linked {
                self.defer_ready_waiters(1);
            }
            StaleCleanup::Republished
        } else {
            // A notification that arrived while the candidate was owned is
            // kept as a new tail candidate; its callback already published
            // that wake.
            let _ = self.finish_ready_retired(interest);
            StaleCleanup::Retired
        }
    }

    pub(super) unsafe fn register_shared_poll_waiter(&self, sink: &mut dyn SharedRegistrationSink) {
        unsafe { sink.register_shared(&self.poll_ready, IoEvents::IN) };
    }

    pub(super) unsafe fn register_exclusive_poll_waiter(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
    ) {
        unsafe { sink.register_exclusive(&self.poll_ready, IoEvents::IN) };
    }

    /// Registers or replaces the source registration of one interest.
    ///
    /// This is the single task-context registration helper: callers already
    /// hold this instance's scan guard, which serializes refreshes. A lease that
    /// no source has notified is still queued on its source, so an armed lease
    /// is kept unless `recheck` asks to replace it; disabled interests and
    /// interests whose file is gone take the refresh to release their lease.
    /// `recheck` also reports readiness observed right after registering.
    fn refresh_waker(
        self: &Arc<Self>,
        interest: &Arc<EpollInterest>,
        recheck: bool,
        depth: usize,
    ) -> Option<Arc<InterestWaker>> {
        if !interest.can_refresh_waker_from_current_process() {
            return None;
        }
        if !recheck
            && interest.is_enabled()
            && interest.key.is_live()
            && interest.registration_is_armed()
            && interest.registration_owner_thread_is_live()
        {
            return None;
        }
        let Some(file) = interest.key.get_file() else {
            interest.clear_registration();
            return None;
        };

        if !interest.is_enabled() {
            interest.clear_registration();
            return None;
        }

        // A selected callback from the previous registration remains valid
        // until it runs; replace_registration cancels the old lease after the
        // new one is installed.
        let interest_waker = InterestWaker::new(self, interest);
        let waker = Waker::from(Arc::clone(&interest_waker));
        let events = register_events(interest.event.events);
        let registration = if interest.is_exclusive() {
            let mut registrar = PollRegistrar::<ExclusiveConsumer>::new(&waker);
            unsafe { file.register_exclusive(&mut registrar, events) };
            InterestRegistration::Exclusive(registrar)
        } else {
            let mut registrar = PollRegistrar::<SharedObserver>::new(&waker);
            unsafe { file.register_shared(&mut registrar, events) };
            InterestRegistration::Shared(registrar)
        };
        interest.replace_registration(Some(registration));
        interest.record_registration_thread();
        let ready = recheck && !interest.matched_events(file.as_ref(), depth).is_empty();
        interest_waker.finish_register(ready);
        Some(interest_waker)
    }

    /// Remove an interest while the global topology mutex is held.
    ///
    /// The second element is the nested child upgraded while detaching the
    /// link; the caller must drop it after releasing the topology mutex.
    fn remove_interest_locked(
        &self,
        key: &EntryKey,
    ) -> Option<(Arc<EpollInterest>, Option<Arc<EpollInner>>)> {
        let interest = self.interests.lock_irqsave().remove(key)?;
        let nested_child = interest
            .nested_link
            .as_ref()
            .and_then(|link| detach_nested_link(self, link));
        Some((interest, nested_child))
    }

    /// Remove a stale snapshot only if it is still the current map entry.
    fn remove_invalid_interest(&self, candidate: &Arc<EpollInterest>) {
        let removed = {
            let _topology = lock_epoll_topology();
            let should_remove = self
                .interests
                .lock_irqsave()
                .get(&candidate.key)
                .is_some_and(|current| Arc::ptr_eq(current, candidate));
            should_remove
                .then(|| self.remove_interest_locked(&candidate.key))
                .flatten()
        };
        drop(removed);
    }

    fn reserve_ready_capacity(&self, min_capacity: usize) -> StarryResult<()> {
        loop {
            if self.ready_queue.lock_irqsave().capacity() >= min_capacity {
                return Ok(());
            }

            let mut replacement = VecDeque::new();
            replacement
                .try_reserve(min_capacity)
                .map_err(|_| StarryError::NoMemory)?;

            let mut queue = self.ready_queue.lock_irqsave();
            if queue.capacity() >= min_capacity {
                return Ok(());
            }
            if queue.len() > replacement.capacity() {
                continue;
            }
            while let Some(entry) = queue.pop_front() {
                replacement.push_back(entry);
            }
            *queue = replacement;
            return Ok(());
        }
    }

    fn ready_queue_len(&self) -> usize {
        self.ready_queue.lock_irqsave().len()
    }

    /// Marks `interest` ready and appends it to the ready queue in one
    /// `ready_queue` critical section. Only the publisher that wins the
    /// `Idle -> Queued` transition may append, so a scan-owned interest is
    /// never enqueued twice and the queue contents and the membership never
    /// disagree with a concurrent cleanup.
    fn try_enqueue_ready(&self, interest: &Arc<EpollInterest>) -> ReadyEnqueue {
        let mut queue = self.ready_queue.lock_irqsave();
        match interest.ready_membership() {
            ReadyMembership::Idle => {
                if !interest.transition_ready(ReadyMembership::Idle, ReadyMembership::Queued) {
                    return ReadyEnqueue::AlreadyQueued;
                }
            }
            ReadyMembership::Claimed => {
                // The delivering scan owns this interest. Record the new
                // readiness so it re-links the interest for the next wait
                // instead of dropping the notification.
                return if interest
                    .transition_ready(ReadyMembership::Claimed, ReadyMembership::ClaimedNotified)
                {
                    ReadyEnqueue::Noted
                } else {
                    ReadyEnqueue::AlreadyQueued
                };
            }
            ReadyMembership::Queued | ReadyMembership::ClaimedNotified => {
                return ReadyEnqueue::AlreadyQueued;
            }
        }
        debug_assert!(
            queue.len() < queue.capacity(),
            "epoll ready queue capacity is reserved for every registered interest"
        );
        // Unvisited slots claim ahead of re-armed ones: insert before the
        // first re-armed slot so a candidate re-linked mid-burst cannot be
        // re-claimed ahead of readiness published after that link.
        let entry = ReadyEntry::fresh(Arc::downgrade(interest));
        let at = queue
            .iter()
            .position(|slot| slot.rearmed)
            .unwrap_or(queue.len());
        queue.insert(at, entry);
        ReadyEnqueue::Enqueued
    }

    /// Pops the front candidate and takes ownership of it for the scanning
    /// task.
    ///
    /// The pop and the `Queued -> Claimed` transition happen in one
    /// `ready_queue` critical section, so a publisher cannot append a duplicate
    /// while the scan owns the interest. A tombstone or an interest that is
    /// being destroyed is discarded and reported as `Skipped`, so the scan's
    /// initial budget covers every entry it popped.
    fn claim_next_ready(&self) -> ReadyClaim {
        loop {
            let head = {
                let queue = self.ready_queue.lock_irqsave();
                queue.front().cloned()
            };
            let Some(head) = head else {
                return ReadyClaim::Empty;
            };
            // Upgrading under the queue lock could drop the last reference to
            // an epoll interest, whose destructor may sleep.
            let Some(interest) = head.interest.upgrade() else {
                let mut queue = self.ready_queue.lock_irqsave();
                if queue
                    .front()
                    .is_some_and(|front| Weak::ptr_eq(&front.interest, &head.interest))
                {
                    queue.pop_front();
                    return ReadyClaim::Skipped;
                }
                continue;
            };
            let claimed = {
                let mut queue = self.ready_queue.lock_irqsave();
                if !queue
                    .front()
                    .is_some_and(|front| Weak::ptr_eq(&front.interest, &head.interest))
                {
                    // A publisher replaced the entry; re-read the head instead
                    // of processing a stale snapshot.
                    continue;
                }
                queue.pop_front();
                interest.transition_ready(ReadyMembership::Queued, ReadyMembership::Claimed)
            };
            if claimed {
                return ReadyClaim::Claimed(interest);
            }
        }
    }

    /// Finishes a claimed candidate by linking it back into the ready queue at
    /// `position`, merging a notification that arrived while the scanner owned
    /// it into the same single entry.
    ///
    /// The membership transition and the queue mutation run in one
    /// `ready_queue` critical section, so the queue contents and membership
    /// never disagree. Capacity is reserved for every registered interest, and
    /// a claimed interest holds no queue slot, so linking it always fits.
    fn finish_ready_linked(
        &self,
        interest: &Arc<EpollInterest>,
        position: LinkPosition,
    ) -> FinishLink {
        let mut queue = self.ready_queue.lock_irqsave();
        let (from, link) = match interest.ready_membership() {
            ReadyMembership::Claimed => (ReadyMembership::Claimed, FinishLink::Linked),
            ReadyMembership::ClaimedNotified => {
                (ReadyMembership::ClaimedNotified, FinishLink::MergedNotified)
            }
            // Another publisher already queued it, or it was never claimed.
            _ => return FinishLink::Ignored,
        };
        if !interest.transition_ready(from, ReadyMembership::Queued) {
            return FinishLink::Ignored;
        }
        debug_assert!(
            queue.len() < queue.capacity(),
            "epoll ready queue capacity is reserved for every registered interest"
        );
        let entry = Arc::downgrade(interest);
        match position {
            // Front restores the original FIFO position of a ready or
            // failed candidate: it is still unvisited.
            LinkPosition::Front => queue.push_front(ReadyEntry::fresh(entry)),
            // Tail lands behind every unvisited entry, per LinkPosition's
            // contract.
            LinkPosition::Tail => queue.push_back(ReadyEntry::rearmed(entry)),
        }
        link
    }

    /// Finishes a claimed candidate by retiring it. A notification recorded
    /// while the scanner owned it becomes a fresh tail candidate; otherwise the
    /// membership returns to `Idle` so the next readiness can enqueue again.
    fn finish_ready_retired(&self, interest: &Arc<EpollInterest>) -> bool {
        let mut queue = self.ready_queue.lock_irqsave();
        match interest.ready_membership() {
            ReadyMembership::Claimed => {
                interest.transition_ready(ReadyMembership::Claimed, ReadyMembership::Idle);
                false
            }
            ReadyMembership::ClaimedNotified => {
                if !interest
                    .transition_ready(ReadyMembership::ClaimedNotified, ReadyMembership::Queued)
                {
                    return false;
                }
                debug_assert!(
                    queue.len() < queue.capacity(),
                    "epoll ready queue capacity is reserved for every registered interest"
                );
                queue.push_back(ReadyEntry::rearmed(Arc::downgrade(interest)));
                true
            }
            _ => false,
        }
    }

    /// Finishes a claimed candidate by dropping it without linking it back.
    /// Used for disabled interests, deleted interests, and a fired ONESHOT
    /// interest whose pending readiness must not resurrect it.
    fn finish_ready_discarded(&self, interest: &Arc<EpollInterest>) {
        let _queue = self.ready_queue.lock_irqsave();
        if !interest.transition_ready(ReadyMembership::Claimed, ReadyMembership::Idle) {
            let _ =
                interest.transition_ready(ReadyMembership::ClaimedNotified, ReadyMembership::Idle);
        }
    }

    fn wake_ready_waiters(&self, published: usize) {
        for _ in 0..published {
            // Each registered epoll waiter is exclusive. Stop once no waiter
            // remains instead of needlessly walking an empty poll set.
            if unsafe { self.poll_ready.wake(IoEvents::IN) } == 0 {
                break;
            }
        }
    }

    fn defer_ready_waiters(self: &Arc<Self>, published: usize) {
        if published == 0 {
            return;
        }

        // Task-context producers can fan out readiness immediately: the
        // registered epoll waiters are ordinary tasks, and waking them here
        // avoids a round trip through the single notification worker. That
        // worker is only required for hard-IRQ producers, where `PollSet`
        // fan-out is not safe. Routing task-context wakes through it made
        // every readiness delivery wait for the worker to be scheduled, which
        // showed up as multi-second `epoll_wait` latencies under load.
        //
        // Fan-out is batched per wake wave. A waker callback re-enters this
        // epoll through its collect scan and links claimed candidates back;
        // fanning out from that nested point would consume exclusive waiters
        // while the current publish wave is still enqueuing its interests, so
        // one interest could be delivered twice and another never. Nested
        // calls therefore only accumulate into `pending_wakes`; the outermost
        // delivery fans the accumulated batch out in one round.
        self.pending_wakes.fetch_add(published, Ordering::SeqCst);
        if ax_irq::in_irq_context() {
            #[cfg(not(all(test, not(axtest))))]
            if self.notify_state.fetch_or(NOTIFY_QUEUED, Ordering::SeqCst) & NOTIFY_QUEUED == 0 {
                Arc::clone(self).queue_notify();
            }
            return;
        }
        if self.wake_delivery_depth.fetch_add(1, Ordering::SeqCst) == 0 {
            let batched = self.pending_wakes.swap(0, Ordering::SeqCst);
            self.wake_ready_waiters(batched);
        } else {
            // The outermost delivery owns this wave's fan-out. Anything
            // enqueued by collect scans during that fan-out stays pending for
            // the next delivery point (scan tail, `flush_ready_waiters`, or
            // the notification worker).
            #[cfg(not(all(test, not(axtest))))]
            if self.notify_state.fetch_or(NOTIFY_QUEUED, Ordering::SeqCst) & NOTIFY_QUEUED == 0 {
                Arc::clone(self).queue_notify();
            }
        }
        self.wake_delivery_depth.fetch_sub(1, Ordering::SeqCst);
    }

    /// Hands a poll callback's strong reference to the notification worker,
    /// which drops it in task context.
    #[cfg(not(all(test, not(axtest))))]
    fn release_from_callback(this: Arc<Self>) {
        let this = core::mem::ManuallyDrop::new(this);
        let mut state = this.notify_state.load(Ordering::SeqCst);
        loop {
            let next = if state & NOTIFY_QUEUED == 0 {
                state | NOTIFY_QUEUED
            } else {
                state + NOTIFY_DEFERRED_REF
            };
            match this.notify_state.compare_exchange_weak(
                state,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(observed) => state = observed,
            }
        }
        // When already queued, the update gave the reference to the worker that
        // clears the queued bit, and `this` must not be touched again.
        if state & NOTIFY_QUEUED == 0 {
            core::mem::ManuallyDrop::into_inner(this).queue_notify();
        }
    }

    #[cfg(all(test, not(axtest)))]
    fn release_from_callback(this: Arc<Self>) {
        drop(this);
    }

    /// Publishes this epoll to the notification worker, transferring `self`.
    #[cfg(not(all(test, not(axtest))))]
    fn queue_notify(self: Arc<Self>) {
        {
            // The queue lock serializes publication with list detachment.
            // The transferred Arc keeps this embedded link alive until the
            // notification worker reconstructs and drops that reference.
            let _queue = EPOLL_NOTIFY_QUEUE.lock_irqsave();
            let head = EPOLL_NOTIFY_HEAD.load(Ordering::Relaxed);
            self.notify_next.store(head, Ordering::Relaxed);
            EPOLL_NOTIFY_HEAD.store(Arc::into_raw(self).cast_mut(), Ordering::Release);
        }
        EPOLL_NOTIFY.notify_irq();
    }

    fn flush_ready_waiters(&self) {
        let published = self.pending_wakes.swap(0, Ordering::SeqCst);
        self.wake_ready_waiters(published);
    }

    fn publish_ready_interest(self: &Arc<Self>, interest: &Arc<EpollInterest>) {
        let published = {
            let interests = self.interests.lock_irqsave();
            let is_current = interests
                .get(&interest.key)
                .is_some_and(|current| Arc::ptr_eq(current, interest));
            if !is_current
                || !interest.is_enabled()
                || self.try_enqueue_ready(interest) == ReadyEnqueue::AlreadyQueued
            {
                0
            } else {
                1
            }
        };
        self.defer_ready_waiters(published);
    }

    /// Publishes the interest a poll callback was registered for.
    ///
    /// The interest is borrowed from the interest map rather than upgraded, so
    /// a callback never holds a reference that outlives the map's. `target`
    /// keeps its allocation, so its address cannot name a newer interest.
    fn publish_from_callback(self: &Arc<Self>, key: &EntryKey, target: &Weak<EpollInterest>) {
        let published = {
            let interests = self.interests.lock_irqsave();
            let Some(interest) = interests.get(key).filter(|current| {
                ptr::eq(Arc::as_ptr(current), target.as_ptr()) && current.is_enabled()
            }) else {
                return;
            };
            // signalfd readiness includes the calling thread's pending signals,
            // so even a callback running in the same process cannot safely poll
            // or re-register on behalf of the epoll waiter. A child after fork
            // is an additional case where doing so would steal the parent's
            // registration. Wake the original waiter and let it refresh exactly
            // once in context.
            //
            // An edge-triggered signalfd interest still publishes a verification
            // candidate through the same reserved ready queue and records the
            // owner recheck request. The owner context revalidates the candidate
            // and restores the consumed registration, while a foreign context
            // preserves it. Queue membership merging keeps one edge from being
            // published twice.
            if interest.requires_owner_repoll() {
                let repoll = interest.request_owner_repoll();
                let queued = self.try_enqueue_ready(interest) != ReadyEnqueue::AlreadyQueued;
                usize::from(repoll || queued)
            } else if self.try_enqueue_ready(interest) != ReadyEnqueue::AlreadyQueued {
                1
            } else {
                0
            }
        };
        self.defer_ready_waiters(published);
    }

    /// Removes every ready-queue entry that names `interest` and releases its
    /// membership in the same `ready_queue` critical section, so the queue
    /// contents and the membership cannot disagree. Returns whether an entry
    /// was removed.
    fn remove_ready_entries_for(&self, interest: &Arc<EpollInterest>) -> bool {
        let target = Arc::downgrade(interest);
        let mut queue = self.ready_queue.lock_irqsave();
        let mut removed = false;
        queue.retain(|entry| {
            if entry.interest.strong_count() == 0 {
                return false;
            }
            if Weak::ptr_eq(&entry.interest, &target) {
                removed = true;
                return false;
            }
            true
        });
        if removed {
            interest.transition_ready(ReadyMembership::Queued, ReadyMembership::Idle);
        }
        removed
    }

    fn snapshot_interests(&self) -> StarryResult<Vec<Arc<EpollInterest>>> {
        loop {
            let len = self.interests.lock_irqsave().len();
            let mut snapshot = Vec::new();
            snapshot
                .try_reserve(len)
                .map_err(|_| StarryError::NoMemory)?;

            let interests = self.interests.lock_irqsave();
            if interests.len() > snapshot.capacity() {
                continue;
            }
            for interest in interests.values() {
                snapshot.push(Arc::clone(interest));
            }
            return Ok(snapshot);
        }
    }
}

#[derive(Default)]
pub struct Epoll {
    pub(super) inner: Arc<EpollInner>,
}

impl Epoll {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers enabled interests with the thread currently waiting in epoll.
    #[cfg(all(test, not(axtest)))]
    pub fn register_waiter_wakers(&self) -> StarryResult {
        let _scan = lock_epoll_scan(&self.inner, 0);
        self.register_waiter_wakers_locked()
    }

    /// Refreshes waiter wakers for the task that already holds this instance's
    /// scan-owner guard.
    fn register_waiter_wakers_locked(&self) -> StarryResult {
        let interests = self.inner.snapshot_interests()?;
        for interest in &interests {
            if interest.take_owner_repoll_request() {
                // A callback consumed outside owner context cannot safely poll
                // signalfd readiness there. Recheck exactly once in the owner
                // waiter without turning ordinary EPOLLET waits into LT polls.
                let registered = self.inner.refresh_waker(interest, false, 0);
                let live = interest.is_enabled() && interest.key.is_live();
                if registered.is_some() || live {
                    self.inner.publish_ready_interest(interest);
                }
            } else {
                let _ = self.inner.refresh_waker(interest, false, 0);
            }
        }
        Ok(())
    }

    pub fn add(&self, fd: i32, event: EpollEvent, flags: EpollFlags) -> StarryResult<()> {
        let key = EntryKey::new(fd)?;
        self.add_interest(key, event, flags)
    }

    fn add_interest(
        &self,
        key: EntryKey,
        event: EpollEvent,
        flags: EpollFlags,
    ) -> StarryResult<()> {
        let _scan = lock_epoll_scan(&self.inner, 0);
        // Do not upgrade the target file under the epoll locks below: that
        // temporary strong reference may be the last one and its destructor
        // can sleep.
        let target_file = key.get_file();
        let is_signalfd = target_file
            .as_ref()
            .is_some_and(|file| file.is::<Signalfd>());
        let nested_target = target_file
            .and_then(|file| file.downcast_arc::<Epoll>().ok())
            .map(|epoll| Arc::clone(&epoll.inner));

        #[cfg(all(test, axtest))]
        epoll_add_test_barrier();

        // Nodes upgraded by the topology scan may hold the last reference to
        // an epoll closed concurrently, and dropping an epoll can sleep. They
        // are declared before the guard so that they are dropped after it on
        // every return path.
        let mut scanned_nodes = Vec::new();

        // Lock order for topology mutation is global topology mutex, then one
        // node's interests/parents/children spinlock. Poll and registration
        // callbacks run only after the global mutex is released.
        let topology = lock_epoll_topology();
        let target_capacity = {
            let mut interests = self.inner.interests.lock_irqsave();
            if interests.contains_key(&key) {
                return Err(StarryError::AlreadyExists);
            }
            interests
                .try_reserve(1)
                .map_err(|_| StarryError::NoMemory)?;
            interests.len() + 1
        };

        let nested_link = nested_target
            .as_ref()
            .map(|target| prepare_nested_link(&self.inner, target, &mut scanned_nodes))
            .transpose()?;

        // Complete all fallible allocations before changing either the
        // interest map or the bidirectional topology.
        self.inner.reserve_ready_capacity(target_capacity)?;
        if let Some(target) = &nested_target {
            reserve_nested_link(&self.inner, target)?;
        }

        let interest = Arc::new(EpollInterest::new(
            key.clone(),
            event,
            flags,
            nested_link.clone(),
            is_signalfd,
        ));
        self.inner
            .interests
            .lock_irqsave()
            .insert(key.clone(), Arc::clone(&interest));
        if let (Some(link), Some(target)) = (&nested_link, &nested_target) {
            commit_nested_link(&self.inner, target, link);
        }
        drop(topology);
        drop(scanned_nodes);

        trace!(
            "Epoll add fd: {} interest {:?} ",
            key.fd, interest.event.events
        );
        let _ = self.inner.refresh_waker(&interest, true, 0);
        Ok(())
    }

    #[cfg(all(test, axtest))]
    pub(super) fn add_nested_for_test(&self, fd: i32, target: Arc<Epoll>) -> StarryResult<()> {
        let target: Arc<dyn FileLike> = target;
        self.add_interest(
            EntryKey::for_test(fd, &target),
            EpollEvent {
                events: IoEvents::IN,
                user_data: 0,
            },
            EpollFlags::empty(),
        )
    }

    /// Adds an interest whose target file is only kept alive by a reference
    /// parked by the test.
    ///
    /// The target identity only builds the insertion key: the strong
    /// reference taken here is released before the insertion path runs, so
    /// a reference parked by the test remains the last external one.
    #[cfg(all(test, axtest))]
    pub(super) fn add_parked_file_for_test(
        &self,
        fd: i32,
        target: &Weak<dyn FileLike>,
        user_data: u64,
    ) -> StarryResult<()> {
        let key = {
            let target = target
                .upgrade()
                .expect("parked target must be alive while building the add key");
            EntryKey::for_test(fd, &target)
        };
        self.add_interest(
            key,
            EpollEvent {
                events: IoEvents::IN,
                user_data,
            },
            EpollFlags::empty(),
        )
    }

    #[cfg(test)]
    pub(super) fn add_file_for_test(
        &self,
        fd: i32,
        target: Arc<dyn FileLike>,
        user_data: u64,
        flags: EpollFlags,
    ) -> StarryResult<()> {
        self.add_interest(
            EntryKey::for_test(fd, &target),
            EpollEvent {
                events: IoEvents::IN,
                user_data,
            },
            flags,
        )
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn modify_file_for_test(
        &self,
        fd: i32,
        target: &Arc<dyn FileLike>,
        user_data: u64,
        flags: EpollFlags,
    ) -> StarryResult<()> {
        self.modify_interest(
            EntryKey::for_test(fd, target),
            EpollEvent {
                events: IoEvents::IN,
                user_data,
            },
            flags,
        )
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn flush_ready_waiters_for_test(&self) {
        self.inner.flush_ready_waiters();
    }

    /// Reports how many ready-queue entries name `fd` and whether its interest
    /// is marked as queued. The two values must always agree.
    #[cfg(all(test, not(axtest)))]
    pub(super) fn ready_queue_probe_for_test(&self, fd: i32) -> (usize, bool) {
        let interest = {
            let interests = self.inner.interests.lock_irqsave();
            interests
                .values()
                .find(|interest| interest.key.fd == fd)
                .cloned()
        };
        let Some(interest) = interest else {
            return (0, false);
        };
        let target = Arc::downgrade(&interest);
        let queue = self.inner.ready_queue.lock_irqsave();
        let entries = queue
            .iter()
            .filter(|entry| Weak::ptr_eq(&entry.interest, &target))
            .count();
        (entries, interest.is_in_queue())
    }

    /// Removes an interest by its synthetic key, mirroring EPOLL_CTL_DEL.
    #[cfg(test)]
    pub(super) fn delete_file_for_test(
        &self,
        fd: i32,
        target: &Arc<dyn FileLike>,
    ) -> StarryResult<()> {
        self.delete_interest(&EntryKey::for_test(fd, target))
    }

    #[cfg(all(test, axtest))]
    pub(super) fn defer_ready_waiters_for_test(&self, published: usize) {
        self.inner.defer_ready_waiters(published);
    }

    pub fn modify(&self, fd: i32, event: EpollEvent, flags: EpollFlags) -> StarryResult<()> {
        let key = EntryKey::new(fd)?;
        self.modify_interest(key, event, flags)
    }

    // for modify
    fn modify_interest(
        &self,
        key: EntryKey,
        event: EpollEvent,
        flags: EpollFlags,
    ) -> StarryResult<()> {
        let _scan = lock_epoll_scan(&self.inner, 0);
        // Classify the target before taking the topology mutex and the
        // interests spinlock: upgrading the file under them may release the
        // last reference to a file whose destructor can sleep.
        let is_signalfd = key.get_file().is_some_and(|file| file.is::<Signalfd>());

        let topology = lock_epoll_topology();
        let mut guard = self.inner.interests.lock_irqsave();
        let old = guard.get_mut(&key).ok_or(StarryError::NotFound)?;
        // Linux forbids modifying an entry that was added as exclusive.
        if old.is_exclusive() {
            return Err(StarryError::InvalidInput);
        }
        let interest = Arc::new(EpollInterest::new(
            key.clone(),
            event,
            flags,
            old.nested_link.clone(),
            is_signalfd,
        ));

        // Preserve ready-queue membership across the swap. The ready_queue
        // only holds Weak<EpollInterest> pointing at the old Arc, so
        // dropping that Arc below turns those Weaks into dangling handles
        // that upgrade() can't resolve. poll_events() would then silently
        // skip the stale entry and the fd's pending event would be lost —
        // which is how PostgreSQL's EPOLL_CTL_MOD after the first query
        // ended up never waking the backend for the next client packet.
        // Push a fresh Weak for the replacement interest so poll_events()
        // still finds something to consume.
        let was_in_queue = old.ready_membership() != ReadyMembership::Idle;
        let old_interest = core::mem::replace(old, Arc::clone(&interest));
        drop(guard);
        drop(topology);
        if was_in_queue {
            self.inner.remove_ready_entries_for(&old_interest);
            self.inner.publish_ready_interest(&interest);
        }
        drop(old_interest);
        trace!(
            "Epoll: modify fd={}, events={:?}",
            key.fd, interest.event.events
        );
        // Reset the waker and recheck the new interest once in task context.
        let _ = self.inner.refresh_waker(&interest, true, 0);
        Ok(())
    }

    /// Modifies an interest whose target file is only kept alive by a
    /// reference parked by the test.
    ///
    /// The target identity only builds the modification key: the strong
    /// reference taken here is released before the modification path runs,
    /// so a reference parked by the test remains the last external one.
    #[cfg(all(test, axtest))]
    pub(super) fn modify_parked_file_for_test(
        &self,
        fd: i32,
        target: &Weak<dyn FileLike>,
        user_data: u64,
    ) -> StarryResult<()> {
        let key = {
            let target = target
                .upgrade()
                .expect("parked target must be alive while building the modify key");
            EntryKey::for_test(fd, &target)
        };
        self.modify_interest(
            key,
            EpollEvent {
                events: IoEvents::IN,
                user_data,
            },
            EpollFlags::empty(),
        )
    }

    pub fn delete(&self, fd: i32) -> StarryResult<()> {
        let key = EntryKey::new(fd)?;
        self.delete_interest(&key)
    }

    /// Removes one interest by key, without consulting the fd table.
    fn delete_interest(&self, key: &EntryKey) -> StarryResult<()> {
        let _scan = lock_epoll_scan(&self.inner, 0);
        let topology = lock_epoll_topology();
        let (interest, nested_child) = self
            .inner
            .remove_interest_locked(key)
            .ok_or(StarryError::NotFound)?;
        drop(topology);
        // Dropping the child epoll may be the last reference to it, and its
        // destructor can sleep; it must run after the topology lock.
        drop(nested_child);
        self.inner.remove_ready_entries_for(&interest);
        trace!("Epoll: delete fd={}", key.fd);
        Ok(())
    }

    /// Deletes an interest installed by `add_nested_for_test`.
    ///
    /// The child identity only builds the deletion key: the strong reference
    /// taken here is released before the deletion path runs, so a reference
    /// parked by the test remains the last external one.
    #[cfg(all(test, axtest))]
    pub(super) fn delete_nested_for_test(&self, fd: i32, target: &Weak<Epoll>) -> StarryResult<()> {
        let key = {
            let target = target
                .upgrade()
                .expect("nested test child must be alive while building the delete key");
            let file: Arc<dyn FileLike> = target;
            EntryKey::for_test(fd, &file)
        };
        self.delete_interest(&key)
    }

    #[cfg(test)]
    pub fn poll_events_with(
        &self,
        max_events: usize,
        put_event: impl FnMut(usize, epoll_event) -> StarryResult<()>,
    ) -> StarryResult<usize> {
        let outcome = {
            let _scan = lock_epoll_scan(&self.inner, 0);
            self.poll_events_with_locked(max_events, put_event)
        };
        self.inner.defer_ready_waiters(outcome.1);
        outcome.0
    }

    /// Delivery entry used by `epoll_wait`: refreshes waiter waker
    /// registrations and runs the delivery scan under one scan-owner guard, so
    /// a refresh cannot interleave with another scan or control operation.
    pub fn wait_events_with(
        &self,
        max_events: usize,
        put_event: impl FnMut(usize, epoll_event) -> StarryResult<()>,
    ) -> StarryResult<usize> {
        let outcome = {
            let _scan = lock_epoll_scan(&self.inner, 0);
            match self.register_waiter_wakers_locked() {
                Ok(()) => self.poll_events_with_locked(max_events, put_event),
                Err(err) => (Err(err), 0),
            }
        };
        self.inner.defer_ready_waiters(outcome.1);
        outcome.0
    }

    /// Runs the delivery scan for a caller that already holds the scan guard
    /// and returns its result together with the number of waiters to wake.
    /// Waker notification stays outside the guard so a waker callback can
    /// re-enter this epoll instance.
    fn poll_events_with_locked(
        &self,
        max_events: usize,
        mut put_event: impl FnMut(usize, epoll_event) -> StarryResult<()>,
    ) -> (StarryResult<usize>, usize) {
        trace!("Epoll: poll_events_with called, max_events={max_events}");

        // Mirrors Linux's ep_send_events: each interest queued when the wait
        // starts is claimed and visited at most once; candidates linked while
        // the scan runs land behind the unvisited entries of the initial list
        // and stay for the next wait. Unvisited entries keep their position,
        // so they are visited before the level-triggered entries this scan
        // re-arms — that rotation lets successive epoll_wait callers make
        // progress across the ready list.
        let mut budget = self.inner.ready_queue_len();
        let mut count = 0usize;
        // Candidates linked back for another waiter: level-triggered re-arm,
        // a failed copy restored at the head, and a readiness merged while the
        // scan owned the interest. They are woken after the scan guard is
        // released so a waker callback can re-enter this epoll instance.
        let mut published = 0usize;

        while count < max_events && budget > 0 {
            let interest = match self.inner.claim_next_ready() {
                ReadyClaim::Claimed(interest) => interest,
                ReadyClaim::Skipped => {
                    budget -= 1;
                    continue;
                }
                ReadyClaim::Empty => break,
            };
            budget -= 1;

            let Some(file) = interest.key.get_file() else {
                // Target already closed: remove the interest and drop the
                // candidate; a deleted interest must not come back.
                self.inner.remove_invalid_interest(&interest);
                self.inner.finish_ready_discarded(&interest);
                continue;
            };

            trace!(
                "Epoll: consuming ready interest for fd={}, events={:?}",
                interest.key.fd, interest.event.events
            );

            match interest.consume(file.as_ref(), 0) {
                ConsumeResult::Event {
                    event,
                    old_mode,
                    keep_ready,
                } => {
                    let event = epoll_event {
                        events: event.events.bits(),
                        data: event.user_data,
                    };

                    if let Err(err) = put_event(count, event) {
                        interest.restore_mode(old_mode);
                        // Restore the failed candidate at its original FIFO
                        // position, merging a notification it received while
                        // owned, so the next wait retries it first.
                        if self
                            .inner
                            .finish_ready_linked(&interest, LinkPosition::Front)
                            != FinishLink::Ignored
                        {
                            published += 1;
                        }
                        let result = if count == 0 { Err(err) } else { Ok(count) };
                        return (result, published);
                    }

                    count += 1;
                    if keep_ready {
                        // Level-triggered: link the interest behind the
                        // unvisited entries, so this wait cannot deliver it
                        // twice and the next waiter makes progress.
                        if self
                            .inner
                            .finish_ready_linked(&interest, LinkPosition::Tail)
                            != FinishLink::Ignored
                        {
                            published += 1;
                        }
                    } else {
                        // Re-arm without polling again: an edge-triggered
                        // readiness is delivered once per transition, so a
                        // recheck would turn it into a level-triggered one.
                        let _ = self.inner.refresh_waker(&interest, false, 0);
                        if !interest.is_enabled() {
                            // A fired ONESHOT interest is disabled: drop a
                            // pending notification instead of resurrecting it.
                            self.inner.finish_ready_discarded(&interest);
                        } else if self.inner.finish_ready_retired(&interest) {
                            // A readiness was published while this scan owned
                            // the interest; it is now a fresh tail candidate.
                            published += 1;
                        }
                    }
                }
                ConsumeResult::NoEvent => {
                    // Register before rechecking only this interest's event
                    // mask. This closes the consume-to-register lost-wakeup
                    // window without treating an unrelated persistent event
                    // such as EPOLLOUT as a phantom match.
                    if !interest.is_enabled() {
                        let _ = self.inner.refresh_waker(&interest, false, 0);
                        self.inner.finish_ready_discarded(&interest);
                        continue;
                    }
                    if !interest.registration_belongs_to_current_context() {
                        // Foreign context: the owner's candidate must survive.
                        // Keep it at the tail and let its owner refresh a
                        // consumed lease once.
                        let _ = self
                            .inner
                            .finish_ready_linked(&interest, LinkPosition::Tail);
                        if !interest.registration_is_armed() && interest.request_owner_repoll() {
                            self.inner.defer_ready_waiters(1);
                        }
                        continue;
                    }
                    // The stale handler re-arms a consumed lease, rechecks the
                    // interest's own mask, and finishes the candidate (restored
                    // at the head with a deferred wake, or retired with a merged
                    // notification). It publishes that wake itself.
                    let _ = self.inner.retire_stale_candidate(&interest, 0);
                }
            }
        }

        let result = if count == 0 {
            Err(StarryError::WouldBlock)
        } else {
            Ok(count)
        };
        (result, published)
    }
}

#[cfg(all(test, not(axtest)))]
fn epoll_event_matching_rules_hold_for_test() -> bool {
    use axpoll::IoEvents as E;

    // No overlap between current and interested (and no ALWAYS_POLL bits in
    // current) yields the empty set.
    let no_overlap = match_ready_events(E::OUT, E::IN);
    !no_overlap.contains(E::IN) && !no_overlap.contains(E::OUT)
        // Always-poll bits (ERR/HUP) in current are forwarded regardless of
        // the caller's interest mask.
        && match_ready_events(E::HUP, E::OUT).contains(E::HUP)
        && match_ready_events(E::ERR, E::empty()).contains(E::ERR)
        // HUP alone does not synthesize IN. Linux still forwards HUP even if
        // the caller only subscribed to another readiness class.
        && !match_ready_events(E::HUP, E::OUT).contains(E::IN)
        // A source that explicitly reports both HUP and IN preserves both.
        && {
            let m = match_ready_events(E::HUP | E::IN, E::IN);
            m.contains(E::IN) && m.contains(E::HUP)
        }
        // Interested IN with current IN matches.
        && match_ready_events(E::IN, E::IN).contains(E::IN)
        // register_events merges interested with ALWAYS_POLL.
        && (register_events(E::IN).contains(E::IN) && register_events(E::IN).contains(E::ALWAYS_POLL))
        && (register_events(E::empty()).contains(E::ALWAYS_POLL) && !register_events(E::empty()).contains(E::IN))
        // TriggerMode transitions: Level always notifies; Edge always notifies;
        // OneShot notifies once and then goes silent until restored.
        && matches!(TriggerMode::from_flags(EpollFlags::empty()), TriggerMode::Level)
        && matches!(TriggerMode::from_flags(EpollFlags::EDGE_TRIGGER), TriggerMode::Edge)
        && matches!(
            TriggerMode::from_flags(EpollFlags::ONESHOT),
            TriggerMode::OneShot { fired: false }
        )
        // should_notify: LT always true; Edge always true; OneShot true once.
        && TriggerMode::Level.should_notify().0
        && TriggerMode::Edge.should_notify().0
        && {
            let (first, new) = TriggerMode::OneShot { fired: false }.should_notify();
            let (second, _) = new.should_notify();
            first && !second
        }
        // is_enabled: LT and Edge always enabled; OneShot enabled only before fired.
        && TriggerMode::Level.is_enabled()
        && TriggerMode::Edge.is_enabled()
        && TriggerMode::OneShot { fired: false }.is_enabled()
        && !TriggerMode::OneShot { fired: true }.is_enabled()
}

#[cfg(all(test, not(axtest)))]
fn epoll_hup_does_not_synthesize_readable_for_test() -> bool {
    let matched = match_ready_events(IoEvents::HUP, IoEvents::IN);

    matched.bits() == IoEvents::HUP.bits()
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn registration_wake_state_preserves_both_handoff_orders() {
        let wake_first = super::RegistrationWakeState::new();
        assert!(!wake_first.request_publish());
        assert!(wake_first.finish_register());
        assert!(wake_first.request_publish());

        let register_first = super::RegistrationWakeState::new();
        assert!(!register_first.finish_register());
        assert!(register_first.request_publish());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn epoll_event_matching_rules_hold() {
        assert!(super::epoll_event_matching_rules_hold_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn epoll_hup_does_not_synthesize_readable() {
        assert!(super::epoll_hup_does_not_synthesize_readable_for_test());
    }
}
