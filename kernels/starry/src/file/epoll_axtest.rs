//! Deterministic concurrency hooks for epoll kernel tests.

#[cfg(all(test, axtest))]
use alloc::sync::Weak;
#[cfg(all(test, not(axtest)))]
use alloc::vec;
use alloc::{borrow::Cow, boxed::Box, sync::Arc, task::Wake, vec::Vec};
#[cfg(all(test, axtest))]
use core::ptr;
#[cfg(all(test, axtest))]
use core::sync::atomic::{AtomicPtr, AtomicU64};
use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::Waker,
};

#[cfg(all(test, axtest))]
use ax_std::os::arceos::task as scheduler;
use axpoll::{ExclusiveConsumer, IoEvents, PollRegistrar, Pollable};
#[cfg(all(test, not(axtest)))]
use axpoll::{
    ExclusiveRegistrationSink, PollRegistration, PollSource, RegistrationMode,
    SharedRegistrationSink,
};
#[cfg(all(test, axtest))]
use axpoll::{PollRegistration, PollSource, RegistrationMode, SharedRegistrationSink};
#[cfg(all(test, not(axtest)))]
use axpoll_set::PollSet;
#[cfg(all(test, axtest))]
use axpoll_set::PollSet;

#[cfg(all(test, axtest))]
use super::epoll::EpollInner;
#[cfg(all(test, axtest))]
use super::epoll_topology::{epoll_topology_lock_is_held_for_test, lock_epoll_topology};
use super::{
    FileLike,
    epoll::{Epoll, EpollFlags},
};
use crate::{StarryError, sync::RawSpinLock};

#[cfg(all(test, axtest))]
static EPOLL_ADD_TEST_BARRIER_ENABLED: AtomicBool = AtomicBool::new(false);

#[cfg(all(test, axtest))]
static EPOLL_ADD_TEST_BARRIER_ARRIVALS: AtomicUsize = AtomicUsize::new(0);

#[cfg(all(test, axtest))]
pub(super) fn epoll_add_test_barrier() {
    if !EPOLL_ADD_TEST_BARRIER_ENABLED.load(Ordering::Acquire) {
        return;
    }

    EPOLL_ADD_TEST_BARRIER_ARRIVALS.fetch_add(1, Ordering::AcqRel);
    while EPOLL_ADD_TEST_BARRIER_ARRIVALS.load(Ordering::Acquire) < 2 {
        crate::task::yield_now();
    }
}

#[cfg(all(test, axtest))]
fn concurrent_reverse_add_is_serialized_for_test() -> bool {
    bind_test_cpu_area();
    let left = Arc::new(Epoll::new());
    let right = Arc::new(Epoll::new());
    let results = Arc::new(RawSpinLock::new([None, None]));

    EPOLL_ADD_TEST_BARRIER_ARRIVALS.store(0, Ordering::Release);
    EPOLL_ADD_TEST_BARRIER_ENABLED.store(true, Ordering::Release);

    let left_task = {
        let left = Arc::clone(&left);
        let right = Arc::clone(&right);
        let results = Arc::clone(&results);
        crate::task::kernel_thread_builder("epoll-axtest-left".into())
            .spawn(move || {
                results.lock_irqsave()[0] = left.add_nested_for_test(1, right).err();
            })
            .expect("failed to spawn kernel thread")
    };
    let right_task = {
        let left = Arc::clone(&left);
        let right = Arc::clone(&right);
        let results = Arc::clone(&results);
        crate::task::kernel_thread_builder("epoll-axtest-right".into())
            .spawn(move || {
                results.lock_irqsave()[1] = right.add_nested_for_test(2, left).err();
            })
            .expect("failed to spawn kernel thread")
    };

    left_task.join().expect("failed to join kernel thread");
    right_task.join().expect("failed to join kernel thread");
    EPOLL_ADD_TEST_BARRIER_ENABLED.store(false, Ordering::Release);

    let results = results.lock_irqsave();
    matches!(
        results.as_slice(),
        [None, Some(StarryError::FilesystemLoop)] | [Some(StarryError::FilesystemLoop), None]
    )
}

#[cfg(all(test, axtest))]
struct DeferredWakeWaiter {
    woken: AtomicBool,
    completion: crate::task::future::IrqNotify,
}

#[cfg(all(test, axtest))]
impl Wake for DeferredWakeWaiter {
    fn wake(self: Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.completion.notify_irq();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.completion.notify_irq();
    }
}

#[cfg(all(test, axtest))]
fn epoll_notify_worker_flushes_deferred_wake_for_test() -> bool {
    bind_test_cpu_area();
    // The worker registers its first wait only after it is scheduled. Waiting
    // for that readiness removes the startup race that could otherwise let the
    // notification land before the worker is ready to consume it.
    if !super::epoll::wait_epoll_notify_worker_ready() {
        warn!("epoll-notify worker never reached its wait loop before the deferred-wake test");
        return false;
    }

    let epoll = Epoll::new();
    let waiter = Arc::new(DeferredWakeWaiter {
        woken: AtomicBool::new(false),
        completion: crate::task::future::IrqNotify::new(),
    });
    let waker = Waker::from(Arc::clone(&waiter));
    let mut registrar = PollRegistrar::<ExclusiveConsumer>::new(&waker);
    unsafe { epoll.register_exclusive(&mut registrar, IoEvents::IN) };

    epoll.defer_ready_waiters_for_test(1);
    // Wait for the real worker callback instead of imposing a scheduler-turn
    // budget. The QEMU execution timeout still bounds a missing notification.
    waiter.completion.wait();
    waiter.woken.load(Ordering::Acquire)
}

// The parked reference simulates the fd table's strong reference to a nested
// child epoll. `release_nested_child_last_ref_for_test` drops it from inside
// `detach_nested_link` or `scan_epoll_topology` right after the topology link
// is upgraded, which reproduces a concurrent close completing at exactly that
// point without depending on scheduling.
#[cfg(all(test, axtest))]
static NESTED_CHILD_PARKED_REF: RawSpinLock<Option<Arc<Epoll>>> = RawSpinLock::new(None);

#[cfg(all(test, axtest))]
static NESTED_CHILD_RELEASED: AtomicBool = AtomicBool::new(false);

#[cfg(all(test, axtest))]
pub(super) fn park_nested_child_last_ref_for_test(child: Arc<Epoll>) {
    NESTED_CHILD_RELEASED.store(false, Ordering::Release);
    *NESTED_CHILD_PARKED_REF.lock_irqsave() = Some(child);
}

/// Releases the reference parked by [`park_nested_child_last_ref_for_test`]
/// if it names the freshly upgraded child.
#[cfg(all(test, axtest))]
pub(super) fn release_nested_child_last_ref_for_test(child: &Arc<EpollInner>) {
    let mut parked = NESTED_CHILD_PARKED_REF.lock_irqsave();
    if parked
        .as_ref()
        .is_some_and(|candidate| Arc::ptr_eq(&candidate.inner, child))
    {
        *parked = None;
        NESTED_CHILD_RELEASED.store(true, Ordering::Release);
    }
}

// A poll source whose registration lease records whether the lease is
// destroyed while the global epoll topology lock is held. The lease lives in
// the interest table of the epoll under test, so its drop runs as part of
// that epoll's destructor and records the destructor's execution context.
#[cfg(all(test, axtest))]
#[derive(Default)]
struct NestedChildWitness {
    registrations: AtomicUsize,
    destructions: AtomicUsize,
    destroyed_under_topology_lock: AtomicBool,
}

#[cfg(all(test, axtest))]
impl NestedChildWitness {
    fn registrations(&self) -> usize {
        self.registrations.load(Ordering::Acquire)
    }

    fn destructions(&self) -> usize {
        self.destructions.load(Ordering::Acquire)
    }

    fn destroyed_under_topology_lock(&self) -> bool {
        self.destroyed_under_topology_lock.load(Ordering::Acquire)
    }
}

#[cfg(all(test, axtest))]
struct NestedChildSource {
    witness: Arc<NestedChildWitness>,
}

#[cfg(all(test, axtest))]
impl PollSource for NestedChildSource {
    unsafe fn register(
        &self,
        _waker: &Waker,
        _interests: IoEvents,
        _mode: RegistrationMode,
    ) -> Option<Box<dyn PollRegistration>> {
        self.witness.registrations.fetch_add(1, Ordering::AcqRel);
        Some(Box::new(NestedChildLease {
            witness: Arc::clone(&self.witness),
        }))
    }
}

#[cfg(all(test, axtest))]
struct NestedChildLease {
    witness: Arc<NestedChildWitness>,
}

#[cfg(all(test, axtest))]
impl PollRegistration for NestedChildLease {
    fn was_notified(&self) -> bool {
        false
    }
}

#[cfg(all(test, axtest))]
impl Drop for NestedChildLease {
    fn drop(&mut self) {
        self.witness.destructions.fetch_add(1, Ordering::AcqRel);
        let under_lock = epoll_topology_lock_is_held_for_test();
        self.witness
            .destroyed_under_topology_lock
            .store(under_lock, Ordering::Release);
    }
}

#[cfg(all(test, axtest))]
struct NestedChildFile {
    source: Arc<NestedChildSource>,
}

#[cfg(all(test, axtest))]
impl FileLike for NestedChildFile {
    fn validate_write_access(&self) -> crate::StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "axtest:[epoll-nested-child-last-ref]".into()
    }
}

#[cfg(all(test, axtest))]
impl Pollable for NestedChildFile {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        // SAFETY: Only the axtest task reaches this, through
        // `Epoll::add_file_for_test`, so it runs in task context and never
        // from an IRQ or trap path. `self.source` is owned by `self`, and its
        // `register` only hands out an owned lease without waking anyone.
        unsafe { sink.register_shared(self.source.as_ref(), events) };
    }
}

/// Deletes a nested link whose upgraded reference is the last one, and proves
/// the child epoll is destroyed outside the global topology lock.
///
/// Determinism: the parked reference is released from inside
/// `detach_nested_link` itself, immediately after the upgrade, so the
/// "concurrent close completed" interleaving is forced rather than raced. The
/// child's destruction context is observed by the interest lease above; no
/// scheduling, barriers, or repetition are involved.
#[cfg(all(test, axtest))]
fn nested_child_last_ref_drops_outside_topology_lock_for_test() -> bool {
    bind_test_cpu_area();
    // The lock-held sampler must observe a real acquisition, otherwise the
    // final assertion would be vacuous.
    {
        let _topology = lock_epoll_topology();
        if !epoll_topology_lock_is_held_for_test() {
            return false;
        }
    }
    if epoll_topology_lock_is_held_for_test() {
        return false;
    }

    let parent = Epoll::new();
    let child = Arc::new(Epoll::new());
    let witness = Arc::new(NestedChildWitness::default());
    let file: Arc<dyn FileLike> = Arc::new(NestedChildFile {
        source: Arc::new(NestedChildSource {
            witness: Arc::clone(&witness),
        }),
    });

    // The child epoll owns one interest; its lease is destroyed together
    // with the child's interest table.
    if child
        .add_file_for_test(7, file, 0x77, EpollFlags::empty())
        .is_err()
    {
        return false;
    }
    if witness.registrations() != 1 {
        return false;
    }

    // The topology link keeps only a weak reference to the child.
    if parent.add_nested_for_test(3, child.clone()).is_err() {
        return false;
    }

    // Park the only remaining strong reference and drop the test's own, so
    // the reference upgraded inside `detach_nested_link` is the last one.
    let inner_weak = Arc::downgrade(&child.inner);
    let child_weak = Arc::downgrade(&child);
    park_nested_child_last_ref_for_test(child);
    if inner_weak.strong_count() != 1 {
        return false;
    }

    let deleted = parent.delete_nested_for_test(3, &child_weak).is_ok();

    deleted
        && NESTED_CHILD_RELEASED.load(Ordering::Acquire)
        && inner_weak.strong_count() == 0
        && witness.destructions() == 1
        && !witness.destroyed_under_topology_lock()
}

/// Adds a nested epoll while one epolls it watches holds only the test's
/// parked reference, and proves that scanned epoll is destroyed outside the
/// global topology lock.
///
/// Determinism: the parked reference is released from inside
/// `scan_epoll_topology` itself, immediately after the upgrade, so the
/// "concurrent close completed" interleaving is forced rather than raced. The
/// scanned epoll's destruction context is observed by the interest lease
/// above; no scheduling, barriers, or repetition are involved.
#[cfg(all(test, axtest))]
fn scanned_child_last_ref_drops_outside_topology_lock_for_test() -> bool {
    bind_test_cpu_area();
    // The lock-held sampler must observe a real acquisition, otherwise the
    // final assertion would be vacuous.
    {
        let _topology = lock_epoll_topology();
        if !epoll_topology_lock_is_held_for_test() {
            return false;
        }
    }
    if epoll_topology_lock_is_held_for_test() {
        return false;
    }

    let parent = Epoll::new();
    let target = Arc::new(Epoll::new());
    let child = Arc::new(Epoll::new());
    let witness = Arc::new(NestedChildWitness::default());
    let file: Arc<dyn FileLike> = Arc::new(NestedChildFile {
        source: Arc::new(NestedChildSource {
            witness: Arc::clone(&witness),
        }),
    });

    // The scanned epoll owns one interest; its lease is destroyed together
    // with the scanned epoll's interest table.
    if child
        .add_file_for_test(7, file, 0x77, EpollFlags::empty())
        .is_err()
    {
        return false;
    }
    if witness.registrations() != 1 {
        return false;
    }

    // The target already nests the scanned epoll, so adding the target to the
    // parent upgrades the scanned epoll while walking the topology.
    if target.add_nested_for_test(5, child.clone()).is_err() {
        return false;
    }

    // Park the only remaining strong reference and drop the test's own, so
    // the reference upgraded inside `scan_epoll_topology` is the last one.
    let inner_weak = Arc::downgrade(&child.inner);
    park_nested_child_last_ref_for_test(child);
    if inner_weak.strong_count() != 1 {
        return false;
    }

    let added = parent.add_nested_for_test(3, target.clone()).is_ok();
    drop(target);

    added
        && NESTED_CHILD_RELEASED.load(Ordering::Acquire)
        && inner_weak.strong_count() == 0
        && witness.destructions() == 1
        && !witness.destroyed_under_topology_lock()
}

// Set whenever `EntryKey::get_file` upgrades its target while the global
// epoll topology lock is held: the ADD and MOD regression tests assert it
// stays clear on their respective paths.
#[cfg(all(test, axtest))]
static ENTRY_KEY_UPGRADE_UNDER_TOPOLOGY_LOCK: AtomicBool = AtomicBool::new(false);

// The last external strong reference of a file whose interest is being
// classified. The `EntryKey::get_file` observation point below releases it
// when the upgrade happens under the topology lock, which reproduces a
// concurrent close completing at exactly that point without depending on
// scheduling.
#[cfg(all(test, axtest))]
static CLASSIFIED_FILE_PARKED_REF: RawSpinLock<Option<Arc<dyn FileLike>>> = RawSpinLock::new(None);

#[cfg(all(test, axtest))]
pub(super) fn park_classified_file_last_ref_for_test(file: Arc<dyn FileLike>) {
    *CLASSIFIED_FILE_PARKED_REF.lock_irqsave() = Some(file);
}

/// Takes the reference parked by [`park_classified_file_last_ref_for_test`],
/// so the test can destroy the file at a chosen point outside the epoll locks.
#[cfg(all(test, axtest))]
pub(super) fn unpark_classified_file_for_test() -> Option<Arc<dyn FileLike>> {
    CLASSIFIED_FILE_PARKED_REF.lock_irqsave().take()
}

/// Observation point called by `EntryKey::get_file` before upgrading the
/// target while the global topology lock is held.
///
/// Records the violation. When the test parked the file's last external
/// reference and it names the key's target, also releases it: the pending
/// upgrade then either observes a dead key or becomes the last reference
/// itself, and the file's destructor runs right here — exactly as a
/// concurrent close of the target fd completing at this point would.
#[cfg(all(test, axtest))]
pub(super) fn observe_entry_key_upgrade_under_topology_lock_for_test(key: &Weak<dyn FileLike>) {
    ENTRY_KEY_UPGRADE_UNDER_TOPOLOGY_LOCK.store(true, Ordering::Release);
    let parked = {
        let mut slot = CLASSIFIED_FILE_PARKED_REF.lock_irqsave();
        match slot.as_ref() {
            Some(candidate) if Weak::ptr_eq(&Arc::downgrade(candidate), key) => slot.take(),
            _ => None,
        }
    };
    drop(parked);
}

#[cfg(all(test, axtest))]
fn reset_entry_key_upgrade_observation_for_test() {
    ENTRY_KEY_UPGRADE_UNDER_TOPOLOGY_LOCK.store(false, Ordering::Release);
}

#[cfg(all(test, axtest))]
fn entry_key_upgraded_under_topology_lock_for_test() -> bool {
    bind_test_cpu_area();
    ENTRY_KEY_UPGRADE_UNDER_TOPOLOGY_LOCK.load(Ordering::Acquire)
}

// A file whose destructor records whether it runs while the global epoll
// topology lock is held and local interrupts are disabled. The MOD and ADD
// paths classify the interest target with both held, so its destruction
// context is exactly the hazard under test.
#[cfg(all(test, axtest))]
#[derive(Default)]
struct ClassifiedWitness {
    destructions: AtomicUsize,
    destroyed_under_topology_lock: AtomicBool,
    destroyed_with_irqs_disabled: AtomicBool,
}

#[cfg(all(test, axtest))]
impl ClassifiedWitness {
    fn destructions(&self) -> usize {
        self.destructions.load(Ordering::Acquire)
    }

    fn destroyed_under_topology_lock(&self) -> bool {
        self.destroyed_under_topology_lock.load(Ordering::Acquire)
    }

    fn destroyed_with_irqs_disabled(&self) -> bool {
        self.destroyed_with_irqs_disabled.load(Ordering::Acquire)
    }
}

#[cfg(all(test, axtest))]
struct ClassifiedFile {
    witness: Arc<ClassifiedWitness>,
}

#[cfg(all(test, axtest))]
impl Drop for ClassifiedFile {
    fn drop(&mut self) {
        self.witness.destructions.fetch_add(1, Ordering::AcqRel);
        self.witness
            .destroyed_under_topology_lock
            .store(epoll_topology_lock_is_held_for_test(), Ordering::Release);
        self.witness
            .destroyed_with_irqs_disabled
            .store(!ax_cpu::interrupt::irqs_enabled(), Ordering::Release);
    }
}

#[cfg(all(test, axtest))]
impl FileLike for ClassifiedFile {
    fn validate_write_access(&self) -> crate::StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "axtest:[epoll-classified-file-last-ref]".into()
    }
}

#[cfg(all(test, axtest))]
impl Pollable for ClassifiedFile {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    unsafe fn register_shared(&self, _sink: &mut dyn SharedRegistrationSink, _events: IoEvents) {
        // Deliberately registers nothing: the fixture never becomes ready,
        // so no registration outlives the file. The regression below
        // destroys the file while an interest is still installed, exactly
        // like a concurrent close would.
    }
}

/// Runs one interest construction under the epoll locks with the target
/// file's last external reference parked, then destroys the file and proves
/// both that the path never upgraded the target under the topology lock and
/// that the destruction happened outside the locks.
///
/// Determinism: the observation point inside `EntryKey::get_file` releases
/// the parked reference and records the violation whenever the upgrade
/// happens under the topology lock, so the "concurrent close completed while
/// the path held the lock" interleaving is forced rather than raced. The
/// destruction context is observed by the fixture's destructor above; no
/// scheduling, barriers, or repetition are involved.
#[cfg(all(test, axtest))]
fn classified_file_survives_interest_construction_for_test(
    install: impl FnOnce(&Epoll, &Arc<dyn FileLike>) -> bool,
    classify: impl FnOnce(&Epoll, &Weak<dyn FileLike>) -> bool,
) -> bool {
    // The lock-held sampler must observe a real acquisition, otherwise the
    // final assertion would be vacuous.
    {
        let _topology = lock_epoll_topology();
        if !epoll_topology_lock_is_held_for_test() {
            return false;
        }
    }
    if epoll_topology_lock_is_held_for_test() {
        return false;
    }

    let epoll = Epoll::new();
    let witness = Arc::new(ClassifiedWitness::default());
    let file: Arc<dyn FileLike> = Arc::new(ClassifiedFile {
        witness: Arc::clone(&witness),
    });
    if !install(&epoll, &file) {
        return false;
    }

    // Park the only remaining strong reference and hand ownership to the
    // parking slot, so the classification path cannot hide behind an extra
    // reference held by the test.
    let file_weak = Arc::downgrade(&file);
    park_classified_file_last_ref_for_test(file);
    if file_weak.strong_count() != 1 {
        return false;
    }

    reset_entry_key_upgrade_observation_for_test();
    let classified = classify(&epoll, &file_weak);
    let upgraded_under_lock = entry_key_upgraded_under_topology_lock_for_test();

    // Destroy the file at a point where no epoll lock can be held and
    // collect what the destructor observed.
    drop(unpark_classified_file_for_test());

    classified
        && !upgraded_under_lock
        && file_weak.strong_count() == 0
        && witness.destructions() == 1
        && !witness.destroyed_under_topology_lock()
        && !witness.destroyed_with_irqs_disabled()
}

/// The MOD path must not destroy the classified target file while the epoll
/// locks are held, even when its interest construction is the last reference.
#[cfg(all(test, axtest))]
fn modify_classified_file_last_ref_drops_outside_locks_for_test() -> bool {
    bind_test_cpu_area();
    classified_file_survives_interest_construction_for_test(
        |epoll, file| {
            epoll
                .add_file_for_test(5, file.clone(), 0x55, EpollFlags::empty())
                .is_ok()
        },
        |epoll, file_weak| {
            epoll
                .modify_parked_file_for_test(5, file_weak, 0x56)
                .is_ok()
        },
    )
}

/// The ADD path must not destroy the classified target file while the epoll
/// locks are held, even when its interest construction is the last reference.
#[cfg(all(test, axtest))]
fn add_classified_file_last_ref_drops_outside_locks_for_test() -> bool {
    bind_test_cpu_area();
    classified_file_survives_interest_construction_for_test(
        |_epoll, _file| true,
        |epoll, file_weak| epoll.add_parked_file_for_test(6, file_weak, 0x66).is_ok(),
    )
}

// The ownership-handoff harness proves, without scheduler timing, that a poll
// callback hands its strong epoll reference to the notification worker instead
// of releasing it in the callback's own context.

/// Parked strong reference the callback hook drops inside `publish`.
#[cfg(all(test, axtest))]
static EPOLL_CALLBACK_RELEASE_PARKED: RawSpinLock<Option<Arc<EpollInner>>> = RawSpinLock::new(None);

/// Whether the next poll callback must drop the parked owner reference.
#[cfg(all(test, axtest))]
static EPOLL_CALLBACK_RELEASE_ARMED: AtomicBool = AtomicBool::new(false);

/// Strong count the hook observed after dropping the parked owner; stays
/// `usize::MAX` until a parked callback actually ran.
#[cfg(all(test, axtest))]
static EPOLL_CALLBACK_RELEASE_COUNT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Watched epoll allocation whose destructor records its releasing context.
#[cfg(all(test, axtest))]
static EPOLL_DROP_WATCH: AtomicPtr<EpollInner> = AtomicPtr::new(ptr::null_mut());

/// Thread id of the watched destructor, valid once `EPOLL_DROP_RECORDED` is
/// set.
#[cfg(all(test, axtest))]
static EPOLL_DROP_THREAD: AtomicU64 = AtomicU64::new(0);

#[cfg(all(test, axtest))]
static EPOLL_DROP_RECORDED: AtomicBool = AtomicBool::new(false);

/// Completion the watched destructor signals; parked per test run.
#[cfg(all(test, axtest))]
static EPOLL_DROP_DONE: RawSpinLock<Option<Arc<crate::task::future::IrqNotify>>> =
    RawSpinLock::new(None);

/// Thread id the notification worker published at startup, once known.
#[cfg(all(test, axtest))]
static EPOLL_NOTIFY_WORKER_THREAD: AtomicU64 = AtomicU64::new(0);

#[cfg(all(test, axtest))]
static EPOLL_NOTIFY_WORKER_KNOWN: AtomicBool = AtomicBool::new(false);

/// Publishes the calling worker thread for `epoll_notify_worker_thread_for_test`.
#[cfg(all(test, axtest))]
pub(super) fn record_epoll_notify_worker_thread_for_test() {
    if let Ok(thread) = scheduler::thread::current::current_thread_id() {
        EPOLL_NOTIFY_WORKER_THREAD.store(thread.as_u64(), Ordering::Release);
        EPOLL_NOTIFY_WORKER_KNOWN.store(true, Ordering::Release);
    }
}

/// Returns the notification worker's thread id once it published startup.
#[cfg(all(test, axtest))]
fn epoll_notify_worker_thread_for_test() -> Option<u64> {
    EPOLL_NOTIFY_WORKER_KNOWN
        .load(Ordering::Acquire)
        .then(|| EPOLL_NOTIFY_WORKER_THREAD.load(Ordering::Acquire))
}

/// Drops the parked owner reference inside the calling poll callback.
///
/// The callback has just upgraded its weak epoll reference. Dropping the
/// parked owner at that point makes the callback's reference deterministically
/// the last strong one, which is the interleaving a concurrent epoll close
/// produces by racing this callback; the observed count is recorded for the
/// test's precondition. Only the watched epoll's callback consumes the hook:
/// an unrelated waker firing while the hook is armed must not release the
/// parked owner or consume the release.
#[cfg(all(test, axtest))]
pub(super) fn epoll_callback_release_parked_owner_for_test(epoll: &Arc<EpollInner>) {
    if EPOLL_DROP_WATCH.load(Ordering::Acquire) != Arc::as_ptr(epoll).cast_mut() {
        return;
    }
    if !EPOLL_CALLBACK_RELEASE_ARMED.swap(false, Ordering::AcqRel) {
        return;
    }
    drop(EPOLL_CALLBACK_RELEASE_PARKED.lock_irqsave().take());
    EPOLL_CALLBACK_RELEASE_COUNT.store(Arc::strong_count(epoll), Ordering::Release);
}

/// Records the releasing context of the watched epoll and signals completion.
#[cfg(all(test, axtest))]
pub(super) fn record_epoll_inner_drop_for_test(epoll: &EpollInner) {
    if EPOLL_DROP_RECORDED.load(Ordering::Acquire)
        || EPOLL_DROP_WATCH.load(Ordering::Acquire) != ptr::from_ref(epoll).cast_mut()
    {
        return;
    }
    if let Ok(thread) = scheduler::thread::current::current_thread_id() {
        EPOLL_DROP_THREAD.store(thread.as_u64(), Ordering::Release);
        EPOLL_DROP_RECORDED.store(true, Ordering::Release);
    }
    if let Some(done) = EPOLL_DROP_DONE.lock_irqsave().clone() {
        done.notify_irq();
    }
}

/// Parks `owner` as the watched epoll's only other strong reference.
#[cfg(all(test, axtest))]
fn arm_epoll_callback_release_for_test(
    epoll: &Arc<EpollInner>,
    owner: Arc<EpollInner>,
    done: Arc<crate::task::future::IrqNotify>,
) {
    EPOLL_CALLBACK_RELEASE_COUNT.store(usize::MAX, Ordering::Relaxed);
    EPOLL_DROP_RECORDED.store(false, Ordering::Release);
    EPOLL_DROP_THREAD.store(0, Ordering::Relaxed);
    EPOLL_DROP_WATCH.store(Arc::as_ptr(epoll).cast_mut(), Ordering::Release);
    *EPOLL_DROP_DONE.lock_irqsave() = Some(done);
    *EPOLL_CALLBACK_RELEASE_PARKED.lock_irqsave() = Some(owner);
    EPOLL_CALLBACK_RELEASE_ARMED.store(true, Ordering::Release);
}

/// Strong count the parked callback observed, or `usize::MAX`.
#[cfg(all(test, axtest))]
fn epoll_callback_release_count_for_test() -> usize {
    EPOLL_CALLBACK_RELEASE_COUNT.load(Ordering::Acquire)
}

/// Waits for the watched epoll's destructor and returns its thread id.
#[cfg(all(test, axtest))]
fn wait_for_watched_epoll_drop_for_test(done: &Arc<crate::task::future::IrqNotify>) -> Option<u64> {
    done.wait();
    EPOLL_DROP_WATCH.store(ptr::null_mut(), Ordering::Release);
    *EPOLL_DROP_DONE.lock_irqsave() = None;
    EPOLL_DROP_RECORDED
        .load(Ordering::Acquire)
        .then(|| EPOLL_DROP_THREAD.load(Ordering::Acquire))
}

// The handoff file is registered but never becomes ready: the test drives the
// stored callback directly, like a waking source would.
#[cfg(all(test, axtest))]
struct HandoffFile {
    source: Arc<HandoffSource>,
}

#[cfg(all(test, axtest))]
impl FileLike for HandoffFile {
    fn validate_write_access(&self) -> crate::StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "axtest:[epoll-handoff-file]".into()
    }
}

#[cfg(all(test, axtest))]
impl Pollable for HandoffFile {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        unsafe { sink.register_shared(self.source.as_ref(), events) };
    }
}

#[cfg(all(test, axtest))]
struct HandoffSource {
    waiters: PollSet,
    registered: RawSpinLock<Vec<Waker>>,
}

#[cfg(all(test, axtest))]
impl HandoffSource {
    fn new() -> Self {
        Self {
            waiters: PollSet::new(),
            registered: RawSpinLock::new(Vec::new()),
        }
    }

    fn registered_waker(&self) -> Option<Waker> {
        self.registered.lock_irqsave().last().cloned()
    }
}

#[cfg(all(test, axtest))]
impl PollSource for HandoffSource {
    unsafe fn register(
        &self,
        waker: &Waker,
        interests: IoEvents,
        mode: RegistrationMode,
    ) -> Option<Box<dyn PollRegistration>> {
        self.registered.lock_irqsave().push(waker.clone());
        unsafe { self.waiters.register(waker, interests, mode) }
    }
}

/// A poll callback must release its last epoll reference in the worker.
///
/// The epoll's only other strong reference is parked and then dropped inside
/// the callback right after its weak upgrade, and the interest was deleted
/// first, so the callback's upgraded reference is deterministically the final
/// one: exactly the state a concurrent close racing this callback leaves
/// behind. An implementation that drops that reference in the callback
/// destroys the epoll there, while the fix hands it to the notification
/// worker, so the destructor must run in the worker's thread.
#[cfg(all(test, axtest))]
fn callback_releases_last_reference_in_notify_worker_for_test() -> bool {
    bind_test_cpu_area();
    if !super::epoll::wait_epoll_notify_worker_ready() {
        warn!("epoll-notify worker never reached its wait loop before the handoff test");
        return false;
    }
    let Some(worker_thread) = epoll_notify_worker_thread_for_test() else {
        warn!("epoll-notify worker never published its thread");
        return false;
    };

    let epoll = Epoll::new();
    let source = Arc::new(HandoffSource::new());
    let file: Arc<dyn FileLike> = Arc::new(HandoffFile {
        source: Arc::clone(&source),
    });
    if epoll
        .add_file_for_test(1, file.clone(), 0x71, EpollFlags::empty())
        .is_err()
    {
        return false;
    }
    let Some(waker) = source.registered_waker() else {
        return false;
    };

    // The EPOLL_CTL_DEL side of the race finished first, so the callback finds
    // nothing to publish; the stored waker keeps the InterestWaker itself
    // alive across the deletion.
    if epoll.delete_file_for_test(1, &file).is_err() {
        return false;
    }

    let done = Arc::new(crate::task::future::IrqNotify::new());
    arm_epoll_callback_release_for_test(&epoll.inner, Arc::clone(&epoll.inner), Arc::clone(&done));
    // The epoll fd close finished before the callback ran: the parked owner
    // is now the only other strong reference.
    drop(epoll);

    let callback_thread =
        scheduler::thread::current::current_thread_id().expect("axtest must run in task context");

    // Runs InterestWaker::publish in this task, in the callback's context.
    waker.wake_by_ref();

    let last_count = epoll_callback_release_count_for_test();
    let Some(drop_thread) = wait_for_watched_epoll_drop_for_test(&done) else {
        return false;
    };
    // The callback's reference must be the last one (a concurrent close could
    // not have left more), and the destructor must run in the worker rather
    // than in the callback's context.
    last_count == 1 && drop_thread == worker_thread && drop_thread != callback_thread.as_u64()
}

#[cfg(all(test, not(axtest)))]
struct ReadyFile {
    ready: AtomicBool,
    poll_waiters: PollSet,
}

#[cfg(all(test, not(axtest)))]
impl ReadyFile {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(false),
            poll_waiters: PollSet::new(),
        })
    }

    fn make_ready(&self) {
        self.ready.store(true, Ordering::Release);
        unsafe { self.poll_waiters.wake(IoEvents::IN) };
    }
}

#[cfg(all(test, not(axtest)))]
impl FileLike for ReadyFile {
    fn validate_write_access(&self) -> crate::StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "axtest:[epoll-ready-file]".into()
    }
}

#[cfg(all(test, not(axtest)))]
impl Pollable for ReadyFile {
    fn poll(&self) -> IoEvents {
        if self.ready.load(Ordering::Acquire) {
            IoEvents::IN
        } else {
            IoEvents::empty()
        }
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        unsafe { sink.register_shared(&self.poll_waiters, events) };
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        unsafe { sink.register_exclusive(&self.poll_waiters, events) };
    }
}

#[cfg(all(test, not(axtest)))]
struct CallbackBoundaryFile {
    ready: AtomicBool,
    waking: AtomicBool,
    callback_reentered_file: AtomicBool,
    poll_waiters: PollSet,
}

#[cfg(all(test, not(axtest)))]
impl CallbackBoundaryFile {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(false),
            waking: AtomicBool::new(false),
            callback_reentered_file: AtomicBool::new(false),
            poll_waiters: PollSet::new(),
        })
    }

    fn make_ready(&self) {
        self.ready.store(true, Ordering::Release);
        self.waking.store(true, Ordering::Release);
        unsafe { self.poll_waiters.wake(IoEvents::IN) };
        self.waking.store(false, Ordering::Release);
    }

    fn callback_reentered_file(&self) -> bool {
        self.callback_reentered_file.load(Ordering::Acquire)
    }

    fn record_callback_reentry(&self) {
        if self.waking.load(Ordering::Acquire) {
            self.callback_reentered_file.store(true, Ordering::Release);
        }
    }
}

#[cfg(all(test, not(axtest)))]
impl FileLike for CallbackBoundaryFile {
    fn validate_write_access(&self) -> crate::StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "axtest:[epoll-callback-boundary-file]".into()
    }
}

#[cfg(all(test, not(axtest)))]
impl Pollable for CallbackBoundaryFile {
    fn poll(&self) -> IoEvents {
        self.record_callback_reentry();
        if self.ready.load(Ordering::Acquire) {
            IoEvents::IN
        } else {
            IoEvents::empty()
        }
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        self.record_callback_reentry();
        unsafe { sink.register_shared(&self.poll_waiters, events) };
    }
}

#[cfg(all(test, not(axtest)))]
struct EpollWaiter {
    epoll: Arc<Epoll>,
    result_index: usize,
    results: Arc<RawSpinLock<[Option<u64>; 2]>>,
}

#[cfg(all(test, not(axtest)))]
impl EpollWaiter {
    fn collect_one(&self) {
        let mut user_data = None;
        let result = self.epoll.poll_events_with(1, |_index, event| {
            user_data = Some(event.data);
            Ok(())
        });
        if matches!(result, Ok(1)) {
            self.results.lock_irqsave()[self.result_index] = user_data;
        }
    }
}

#[cfg(all(test, not(axtest)))]
impl Wake for EpollWaiter {
    fn wake(self: Arc<Self>) {
        self.collect_one();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.collect_one();
    }
}

#[cfg(all(test, not(axtest)))]
struct TestPollRegistration;

#[cfg(all(test, not(axtest)))]
impl PollRegistration for TestPollRegistration {
    fn was_notified(&self) -> bool {
        false
    }
}

#[cfg(all(test, not(axtest)))]
struct WakeDuringRegisterSource {
    registrations: AtomicUsize,
    wakers: RawSpinLock<Vec<Waker>>,
}

#[cfg(all(test, not(axtest)))]
impl PollSource for WakeDuringRegisterSource {
    unsafe fn register(
        &self,
        waker: &Waker,
        _interests: IoEvents,
        _mode: RegistrationMode,
    ) -> Option<Box<dyn PollRegistration>> {
        let previous = {
            let mut wakers = self.wakers.lock_irqsave();
            let previous = wakers.last().cloned();
            wakers.push(waker.clone());
            previous
        };
        if self.registrations.fetch_add(1, Ordering::AcqRel) == 1
            && let Some(previous) = previous
        {
            previous.wake_by_ref();
        }
        Some(Box::new(TestPollRegistration))
    }
}

#[cfg(all(test, not(axtest)))]
struct WakeDuringRegisterFile {
    registering: AtomicBool,
    callback_reentered_file: AtomicBool,
    source: WakeDuringRegisterSource,
}

#[cfg(all(test, not(axtest)))]
impl WakeDuringRegisterFile {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            registering: AtomicBool::new(false),
            callback_reentered_file: AtomicBool::new(false),
            source: WakeDuringRegisterSource {
                registrations: AtomicUsize::new(0),
                wakers: RawSpinLock::new(Vec::new()),
            },
        })
    }

    fn record_callback_reentry(&self) {
        if self.registering.load(Ordering::Acquire) {
            self.callback_reentered_file.store(true, Ordering::Release);
        }
    }
}

#[cfg(all(test, not(axtest)))]
impl FileLike for WakeDuringRegisterFile {
    fn validate_write_access(&self) -> crate::StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "axtest:[epoll-wake-during-register]".into()
    }
}

#[cfg(all(test, not(axtest)))]
impl Pollable for WakeDuringRegisterFile {
    fn poll(&self) -> IoEvents {
        self.record_callback_reentry();
        IoEvents::empty()
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        self.registering.store(true, Ordering::Release);
        unsafe { sink.register_shared(&self.source, events) };
        self.registering.store(false, Ordering::Release);
    }
}

/// In-kernel axtest runs get every CPU area bound by boot initialization; this
/// hook exists so readiness paths can request the binding uniformly.
#[cfg(all(test, axtest))]
fn bind_test_cpu_area() {}

/// Host std tests run on plain OS threads with no bound CPU-local area, while
/// the readiness publish path queries `ax_irq::in_irq_context()`, whose
/// contract requires an installed CPU area on the calling thread. Initialize
/// the host per-CPU layout and install CPU 0's area on the calling thread
/// before touching any readiness publish or drop path.
#[cfg(all(test, not(axtest)))]
fn bind_test_cpu_area() {
    use core::num::NonZeroU32;

    std::thread_local! {
        static BOUND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    BOUND.with(|bound| {
        if bound.get() {
            return;
        }
        bound.set(true);
        // A bare CPU-area prefix would leave every typed per-CPU object
        // uninitialized and out of range for symbol-offset lookups; the
        // layout initializer constructs those objects in each allocated area.
        ax_percpu::host_test::initialize(NonZeroU32::new(1).unwrap())
            .expect("host per-CPU layout must initialize once per process");
        let cpu0 =
            ax_percpu::area(ax_percpu::CpuIndex::try_from(0).unwrap()).expect("CPU 0 must exist");
        // SAFETY: the host-test allocation remains live until process shutdown,
        // and this test thread models offline CPU 0 and never migrates.
        unsafe { cpu_local::install_cpu_area(cpu0.cpu_area().unwrap()) }.unwrap();
    });
}

#[cfg(all(test, not(axtest)))]
fn wake_during_registration_is_deferred_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Arc::new(Epoll::new());
    let target = WakeDuringRegisterFile::new();
    let target_file: Arc<dyn FileLike> = target.clone();

    if epoll
        .add_file_for_test(1, target_file, 0x46, EpollFlags::empty())
        .is_err()
    {
        return false;
    }

    let waiter = Arc::new(EpollWaiter {
        epoll: epoll.clone(),
        result_index: 0,
        results: Arc::new(RawSpinLock::new([None, None])),
    });
    let waker = Waker::from(waiter);
    let mut registrar = PollRegistrar::<ExclusiveConsumer>::new(&waker);
    unsafe { epoll.register_exclusive(&mut registrar, IoEvents::IN) };

    epoll.register_waiter_wakers().is_ok()
        && !target.callback_reentered_file.load(Ordering::Acquire)
}

#[cfg(all(test, not(axtest)))]
fn level_aliases_are_both_delivered_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Arc::new(Epoll::new());
    let target = ReadyFile::new();
    let target_file: Arc<dyn FileLike> = target.clone();
    let results = Arc::new(RawSpinLock::new([None, None]));

    epoll
        .add_file_for_test(1, target_file.clone(), 0x11, EpollFlags::empty())
        .expect("first test interest must be added");
    epoll
        .add_file_for_test(2, target_file, 0x22, EpollFlags::empty())
        .expect("second test interest must be added");

    let mut registrations = Vec::new();
    for result_index in 0..2 {
        let waiter = Arc::new(EpollWaiter {
            epoll: epoll.clone(),
            result_index,
            results: results.clone(),
        });
        let waker = Waker::from(waiter);
        let mut registrar = PollRegistrar::<ExclusiveConsumer>::new(&waker);
        unsafe { epoll.register_exclusive(&mut registrar, IoEvents::IN) };
        registrations.push(registrar);
    }

    target.make_ready();
    epoll.flush_ready_waiters_for_test();
    matches!(
        results.lock_irqsave().as_slice(),
        [Some(0x11), Some(0x22)] | [Some(0x22), Some(0x11)]
    )
}

#[cfg(all(test, not(axtest)))]
fn exclusive_aliases_publish_only_one_interest_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let target = ReadyFile::new();
    let target_file: Arc<dyn FileLike> = target.clone();

    epoll
        .add_file_for_test(1, target_file.clone(), 0x51, EpollFlags::EXCLUSIVE)
        .expect("first exclusive test interest must be added");
    epoll
        .add_file_for_test(2, target_file, 0x52, EpollFlags::EXCLUSIVE)
        .expect("second exclusive test interest must be added");

    target.make_ready();
    let mut user_data = Vec::new();
    epoll
        .poll_events_with(2, |_index, event| {
            user_data.push(event.data);
            Ok(())
        })
        .is_ok_and(|count| count == 1 && matches!(user_data.as_slice(), [0x51] | [0x52]))
}

#[cfg(all(test, not(axtest)))]
fn edge_readiness_requires_a_new_notification_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let target = ReadyFile::new();
    let target_file: Arc<dyn FileLike> = target.clone();

    epoll
        .add_file_for_test(1, target_file, 0x33, EpollFlags::EDGE_TRIGGER)
        .expect("edge-triggered test interest must be added");

    target.make_ready();
    let first = collect_one_event(&epoll);
    let without_new_notification = collect_one_event(&epoll);
    target.make_ready();
    let after_new_notification = collect_one_event(&epoll);

    matches!(first, Ok((1, Some(0x33))))
        && matches!(without_new_notification, Err(StarryError::WouldBlock))
        && matches!(after_new_notification, Ok((1, Some(0x33))))
}

#[cfg(all(test, not(axtest)))]
fn edge_callback_does_not_reenter_target_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let target = CallbackBoundaryFile::new();
    let target_file: Arc<dyn FileLike> = target.clone();

    epoll
        .add_file_for_test(1, target_file, 0x44, EpollFlags::EDGE_TRIGGER)
        .expect("edge-triggered test interest must be added");

    target.make_ready();

    !target.callback_reentered_file()
}

#[cfg(all(test, not(axtest)))]
fn level_callback_does_not_reenter_target_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let target = CallbackBoundaryFile::new();
    let target_file: Arc<dyn FileLike> = target.clone();

    epoll
        .add_file_for_test(1, target_file, 0x45, EpollFlags::empty())
        .expect("level-triggered test interest must be added");

    target.make_ready();

    !target.callback_reentered_file()
}

#[cfg(all(test, not(axtest)))]
fn collect_one_event(epoll: &Epoll) -> Result<(usize, Option<u64>), StarryError> {
    let mut user_data = None;
    let count = epoll.poll_events_with(1, |_index, event| {
        user_data = Some(event.data);
        Ok(())
    })?;
    Ok((count, user_data))
}

#[cfg(all(test, not(axtest)))]
struct ReadyDuringRegisterFile {
    ready: AtomicBool,
}

#[cfg(all(test, not(axtest)))]
impl ReadyDuringRegisterFile {
    fn new() -> Self {
        Self {
            ready: AtomicBool::new(true),
        }
    }

    fn clear_ready(&self) {
        self.ready.store(false, Ordering::Release);
    }
}

#[cfg(all(test, not(axtest)))]
impl FileLike for ReadyDuringRegisterFile {
    fn validate_write_access(&self) -> crate::StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "axtest:[epoll-rearm-race]".into()
    }
}

#[cfg(all(test, not(axtest)))]
impl Pollable for ReadyDuringRegisterFile {
    fn poll(&self) -> IoEvents {
        if self.ready.load(Ordering::Acquire) {
            IoEvents::IN
        } else {
            IoEvents::empty()
        }
    }

    unsafe fn register_shared(&self, _sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        if events.contains(IoEvents::IN) {
            // Model readiness becoming visible after the old wake was consumed
            // but before the replacement waker can observe a new transition.
            self.ready.store(true, Ordering::Release);
        }
    }
}

#[cfg(all(test, not(axtest)))]
fn epoll_requeues_readiness_observed_during_rearm_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let file = Arc::new(ReadyDuringRegisterFile::new());
    let file_like: Arc<dyn FileLike> = file.clone();

    if epoll
        .add_file_for_test(17, file_like, 17, EpollFlags::empty())
        .is_err()
    {
        return false;
    }
    file.clear_ready();

    if !matches!(
        epoll.poll_events_with(1, |_, _| Ok(())).err(),
        Some(StarryError::WouldBlock)
    ) {
        return false;
    }

    let mut observed = None;
    epoll
        .poll_events_with(1, |_, event| {
            observed = Some(event);
            Ok(())
        })
        .is_ok_and(|count| {
            count == 1
                && observed.is_some_and(|event| {
                    event.data == 17
                        && IoEvents::from_bits_retain(event.events).contains(IoEvents::IN)
                })
        })
}

#[cfg(all(test, not(axtest)))]
struct CountedLease {
    lease: Box<dyn PollRegistration>,
    live: Arc<AtomicUsize>,
}

#[cfg(all(test, not(axtest)))]
impl PollRegistration for CountedLease {
    fn was_notified(&self) -> bool {
        self.lease.was_notified()
    }
}

#[cfg(all(test, not(axtest)))]
impl Drop for CountedLease {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(all(test, not(axtest)))]
struct CountedSource {
    waiters: PollSet,
    registered: AtomicUsize,
    live: Arc<AtomicUsize>,
}

#[cfg(all(test, not(axtest)))]
impl CountedSource {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            waiters: PollSet::new(),
            registered: AtomicUsize::new(0),
            live: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn registered(&self) -> usize {
        self.registered.load(Ordering::Acquire)
    }

    fn live(&self) -> usize {
        self.live.load(Ordering::Acquire)
    }
}

#[cfg(all(test, not(axtest)))]
impl PollSource for CountedSource {
    unsafe fn register(
        &self,
        waker: &Waker,
        interests: IoEvents,
        mode: RegistrationMode,
    ) -> Option<Box<dyn PollRegistration>> {
        let lease = unsafe { self.waiters.register(waker, interests, mode) }?;
        self.registered.fetch_add(1, Ordering::AcqRel);
        self.live.fetch_add(1, Ordering::AcqRel);
        Some(Box::new(CountedLease {
            lease,
            live: Arc::clone(&self.live),
        }))
    }
}

// The source is shared rather than owned so a test can keep it alive after the
// file is gone, like a FIFO buffer that outlives one of its open files.
#[cfg(all(test, not(axtest)))]
struct CountedFile {
    ready: AtomicBool,
    source: Arc<CountedSource>,
}

#[cfg(all(test, not(axtest)))]
impl CountedFile {
    fn new(ready: bool, source: &Arc<CountedSource>) -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(ready),
            source: Arc::clone(source),
        })
    }

    fn make_ready(&self) {
        self.ready.store(true, Ordering::Release);
        unsafe { self.source.waiters.wake(IoEvents::IN) };
    }
}

#[cfg(all(test, not(axtest)))]
impl FileLike for CountedFile {
    fn validate_write_access(&self) -> crate::StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "axtest:[epoll-counted-file]".into()
    }
}

#[cfg(all(test, not(axtest)))]
impl Pollable for CountedFile {
    fn poll(&self) -> IoEvents {
        if self.ready.load(Ordering::Acquire) {
            IoEvents::IN
        } else {
            IoEvents::empty()
        }
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        unsafe { sink.register_shared(self.source.as_ref(), events) };
    }
}

#[cfg(all(test, not(axtest)))]
fn armed_lease_survives_repeated_waits_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let source = CountedSource::new();
    let target = CountedFile::new(false, &source);
    let target_file: Arc<dyn FileLike> = target.clone();

    epoll
        .add_file_for_test(1, target_file, 0x61, EpollFlags::empty())
        .expect("level-triggered test interest must be added");
    for _ in 0..8 {
        if epoll.register_waiter_wakers().is_err() {
            return false;
        }
    }
    let registered_once = source.registered() == 1 && source.live() == 1;

    target.make_ready();
    registered_once && matches!(collect_one_event(&epoll), Ok((1, Some(0x61))))
}

#[cfg(all(test, not(axtest)))]
fn notified_lease_is_registered_again_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let source = CountedSource::new();
    let target = CountedFile::new(false, &source);
    let target_file: Arc<dyn FileLike> = target.clone();

    epoll
        .add_file_for_test(1, target_file, 0x62, EpollFlags::EDGE_TRIGGER)
        .expect("edge-triggered test interest must be added");
    target.make_ready();
    let first = collect_one_event(&epoll);
    let registered_again = source.registered() == 2 && source.live() == 1;
    let waits_ok = epoll.register_waiter_wakers().is_ok();
    target.make_ready();
    let second = collect_one_event(&epoll);

    matches!(first, Ok((1, Some(0x62))))
        && registered_again
        && waits_ok
        && matches!(second, Ok((1, Some(0x62))))
}

#[cfg(all(test, not(axtest)))]
fn one_shot_queued_by_recheck_releases_its_lease_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let source = CountedSource::new();
    let target = CountedFile::new(true, &source);
    let target_file: Arc<dyn FileLike> = target.clone();

    // Readiness seen by the registration recheck queues the interest while
    // its lease has not been notified, so the lease is still armed when the
    // one-shot event is consumed.
    epoll
        .add_file_for_test(1, target_file, 0x63, EpollFlags::ONESHOT)
        .expect("one-shot test interest must be added");
    let armed = source.live() == 1;
    let event = collect_one_event(&epoll);

    armed && matches!(event, Ok((1, Some(0x63)))) && source.live() == 0
}

#[cfg(all(test, not(axtest)))]
fn closed_file_releases_its_armed_lease_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let source = CountedSource::new();
    let target = CountedFile::new(false, &source);
    let target_file: Arc<dyn FileLike> = target.clone();

    epoll
        .add_file_for_test(1, target_file.clone(), 0x64, EpollFlags::empty())
        .expect("level-triggered test interest must be added");
    let armed = source.live() == 1;
    drop(target_file);
    drop(target);

    armed && epoll.register_waiter_wakers().is_ok() && source.live() == 0
}

/// A file whose readiness can be flipped between stale and ready while a test
/// rechecks it, and which counts the wakers registered with it.
#[cfg(all(test, not(axtest)))]
struct FlappingReadyFile {
    ready: AtomicBool,
    stale_polls: AtomicUsize,
    registrations: AtomicUsize,
    poll_waiters: PollSet,
}

#[cfg(all(test, not(axtest)))]
impl FlappingReadyFile {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(false),
            stale_polls: AtomicUsize::new(0),
            registrations: AtomicUsize::new(0),
            poll_waiters: PollSet::new(),
        })
    }

    fn make_ready(&self) {
        self.ready.store(true, Ordering::Release);
        unsafe { self.poll_waiters.wake(IoEvents::IN) };
    }

    fn make_stale(&self) {
        self.ready.store(false, Ordering::Release);
    }

    /// Makes the next `count` readiness checks report the file as stale.
    fn arm_stale_polls(&self, count: usize) {
        self.stale_polls.store(count, Ordering::Release);
    }

    fn registration_count(&self) -> usize {
        self.registrations.load(Ordering::Acquire)
    }
}

#[cfg(all(test, not(axtest)))]
impl FileLike for FlappingReadyFile {
    fn validate_write_access(&self) -> crate::StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "axtest:[epoll-flapping-ready-file]".into()
    }
}

#[cfg(all(test, not(axtest)))]
impl Pollable for FlappingReadyFile {
    fn poll(&self) -> IoEvents {
        loop {
            let remaining = self.stale_polls.load(Ordering::Acquire);
            if remaining == 0 {
                break;
            }
            if self
                .stale_polls
                .compare_exchange_weak(
                    remaining,
                    remaining - 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return IoEvents::empty();
            }
        }
        if self.ready.load(Ordering::Acquire) {
            IoEvents::IN
        } else {
            IoEvents::empty()
        }
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        self.registrations.fetch_add(1, Ordering::AcqRel);
        unsafe { sink.register_shared(&self.poll_waiters, events) };
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        self.registrations.fetch_add(1, Ordering::AcqRel);
        unsafe { sink.register_exclusive(&self.poll_waiters, events) };
    }
}

#[cfg(all(test, not(axtest)))]
fn stale_recheck_rearms_and_republishes_for_context_free_source_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Arc::new(Epoll::new());
    let target = FlappingReadyFile::new();
    let target_file: Arc<dyn FileLike> = target.clone();
    if epoll
        .add_file_for_test(1, target_file, 0x61, EpollFlags::empty())
        .is_err()
    {
        return false;
    }
    // A source that is not ready yet only registers its waker.
    if target.registration_count() != 1 || epoll.ready_queue_probe_for_test(1) != (0, false) {
        return false;
    }
    // The notification links the interest once and consumes its lease.
    target.make_ready();
    if epoll.ready_queue_probe_for_test(1) != (1, true) {
        return false;
    }

    // The first recheck sees the stale file and the recheck after the queue
    // removal sees it ready again, as when a writer lands in between.
    target.arm_stale_polls(1);
    if !epoll.inner.has_ready_events() {
        return false;
    }
    // The notification that queued the entry consumed the registration, so a
    // context-free source must be armed again for the next readiness to wake
    // the waiter. Only signalfd, which binds its waker to the waiting thread,
    // is excluded from this refresh and covered by the QEMU system test.
    if target.registration_count() != 2 {
        return false;
    }
    if epoll.ready_queue_probe_for_test(1) != (1, true) {
        return false;
    }
    if !matches!(collect_one_event(&epoll), Ok((1, Some(0x61)))) {
        return false;
    }
    // Level-triggered readiness is delivered again without a new callback.
    if !matches!(collect_one_event(&epoll), Ok((1, Some(0x61)))) {
        return false;
    }

    // Draining the file makes the queued entry stale; cleaning it must drop
    // both the entry and its flag so a later wakeup can queue it again.
    target.make_stale();
    if epoll.inner.has_ready_events() {
        return false;
    }
    if epoll.ready_queue_probe_for_test(1) != (0, false) {
        return false;
    }
    target.make_ready();
    if epoll.ready_queue_probe_for_test(1) != (1, true) {
        return false;
    }
    matches!(collect_one_event(&epoll), Ok((1, Some(0x61))))
}

#[cfg(all(test, not(axtest)))]
fn concurrent_stale_cleaners_keep_ready_queue_invariants_for_test() -> bool {
    bind_test_cpu_area();
    const ROUNDS: usize = 64;

    let epoll = Arc::new(Epoll::new());
    let target = FlappingReadyFile::new();
    target.make_ready();
    let target_file: Arc<dyn FileLike> = target.clone();
    if epoll
        .add_file_for_test(1, target_file, 0x62, EpollFlags::empty())
        .is_err()
    {
        return false;
    }

    let barrier = Arc::new(std::sync::Barrier::new(4));
    let invariant_broken = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let epoll = Arc::clone(&epoll);
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            bind_test_cpu_area();
            for _ in 0..ROUNDS {
                barrier.wait();
                let _ = epoll.inner.has_ready_events();
                barrier.wait();
            }
        }));
    }
    {
        let target = Arc::clone(&target);
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            bind_test_cpu_area();
            for _ in 0..ROUNDS {
                barrier.wait();
                target.make_stale();
                std::thread::yield_now();
                target.make_ready();
                barrier.wait();
            }
        }));
    }
    for _ in 0..ROUNDS {
        barrier.wait();
        barrier.wait();
        let (entries, flagged) = epoll.ready_queue_probe_for_test(1);
        if entries > 1 || (entries > 0) != flagged {
            invariant_broken.store(true, Ordering::Release);
        }
    }
    for worker in workers {
        if worker.join().is_err() {
            return false;
        }
    }
    if invariant_broken.load(Ordering::Acquire) {
        return false;
    }

    // Readiness survives the racing cleanups: the interest is queued, delivers
    // exactly one event, and level-triggered delivery repeats.
    target.make_ready();
    if epoll.ready_queue_probe_for_test(1) != (1, true) {
        return false;
    }
    matches!(collect_one_event(&epoll), Ok((1, Some(0x62))))
        && matches!(collect_one_event(&epoll), Ok((1, Some(0x62))))
}

#[cfg(all(test, not(axtest)))]
fn stale_ready_queue_walk_handles_many_dead_entries_for_test() -> bool {
    bind_test_cpu_area();
    const INTERESTS: usize = 64;

    let epoll = Epoll::new();
    let mut targets = Vec::new();
    for index in 0..INTERESTS {
        let target = FlappingReadyFile::new();
        let target_file: Arc<dyn FileLike> = target.clone();
        if epoll
            .add_file_for_test(
                100 + index as i32,
                target_file,
                index as u64,
                EpollFlags::empty(),
            )
            .is_err()
        {
            return false;
        }
        targets.push(target);
    }
    // Every interest is linked by a source notification, which consumes its
    // registration lease.
    for target in &targets {
        target.make_ready();
    }
    for target in &targets {
        target.make_stale();
    }

    // One query pass drops every stale entry, so a ready queue full of dead
    // entries is walked as one bounded pass rather than rescanning the
    // remainder for each removal.
    if epoll.inner.has_ready_events() {
        return false;
    }
    for (index, target) in targets.iter().enumerate() {
        if epoll.ready_queue_probe_for_test(100 + index as i32) != (0, false) {
            return false;
        }
        // The dropped notification consumed the registration, so the source
        // must be armed again for the next readiness to reach the waiter.
        if target.registration_count() != 2 {
            return false;
        }
    }

    // The re-armed interests publish again as soon as their sources report
    // readiness, so dropping the stale entries did not silence them.
    for target in &targets {
        target.make_ready();
    }
    epoll.inner.has_ready_events()
}

#[cfg(all(test, not(axtest)))]
fn ready_queue_capacity_holds_every_recorded_interest_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let targets: Vec<Arc<FlappingReadyFile>> = (0..4).map(|_| FlappingReadyFile::new()).collect();
    for (index, target) in targets.iter().enumerate() {
        let target_file: Arc<dyn FileLike> = target.clone();
        if epoll
            .add_file_for_test(
                index as i32 + 1,
                target_file,
                index as u64 + 1,
                EpollFlags::empty(),
            )
            .is_err()
        {
            return false;
        }
    }

    // All interests ready at once: the pre-reserved queue holds every one.
    for target in &targets {
        target.make_ready();
    }
    let mut queued_count = 0;
    for (index, _) in targets.iter().enumerate() {
        let (entries, flagged) = epoll.ready_queue_probe_for_test(index as i32 + 1);
        if entries != 1 || !flagged {
            return false;
        }
        queued_count += entries;
    }
    if queued_count != targets.len() || !epoll.inner.has_ready_events() {
        return false;
    }

    // Every entry goes stale: a query-only pass must report not ready and
    // clear every membership, without a delivery pass or any overflow flag.
    for target in &targets {
        target.make_stale();
    }
    if epoll.inner.has_ready_events() {
        return false;
    }
    for (index, _) in targets.iter().enumerate() {
        if epoll.ready_queue_probe_for_test(index as i32 + 1) != (0, false) {
            return false;
        }
    }

    // A fresh notification after the cleanup can queue and be observed again.
    targets[0].make_ready();
    epoll.ready_queue_probe_for_test(1) == (1, true) && epoll.inner.has_ready_events()
}

#[cfg(all(test, not(axtest)))]
fn stale_ready_queue_walk_keeps_live_entries_in_place_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let stale = FlappingReadyFile::new();
    let live = FlappingReadyFile::new();
    stale.make_ready();
    live.make_ready();
    for (fd, target) in [(1, stale.clone()), (2, live.clone())] {
        let target_file: Arc<dyn FileLike> = target;
        if epoll
            .add_file_for_test(fd, target_file, fd as u64, EpollFlags::empty())
            .is_err()
        {
            return false;
        }
    }
    stale.make_stale();

    // The stale entry is removed without disturbing the ready entry beside
    // it, and the surviving entry still delivers its event.
    epoll.inner.has_ready_events()
        && epoll.ready_queue_probe_for_test(1) == (0, false)
        && epoll.ready_queue_probe_for_test(2) == (1, true)
        && matches!(collect_one_event(&epoll), Ok((1, Some(2))))
}

#[cfg(all(test, not(axtest)))]
fn ready_scan_rotates_unvisited_entries_behind_level_triggered_ones_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let mut targets = Vec::new();
    for index in 0..3 {
        let target = FlappingReadyFile::new();
        target.make_ready();
        let target_file: Arc<dyn FileLike> = target.clone();
        if epoll
            .add_file_for_test(
                index + 1,
                target_file,
                index as u64 + 1,
                EpollFlags::empty(),
            )
            .is_err()
        {
            return false;
        }
        // The epoll interest holds the target weakly, so keep it alive for
        // the duration of the test.
        targets.push(target);
    }

    let mut first = Vec::new();
    if epoll
        .poll_events_with(2, |_, event| {
            first.push(event.data);
            Ok(())
        })
        .is_err()
    {
        return false;
    }
    let mut second = Vec::new();
    if epoll
        .poll_events_with(2, |_, event| {
            second.push(event.data);
            Ok(())
        })
        .is_err()
    {
        return false;
    }

    // The scan stops at maxevents with the third entry still queued, and the
    // level-triggered entries it re-arms queue behind it. The next wait visits
    // the untouched entry first, so repeated waits make progress across the
    // ready list instead of delivering the same first entries every time.
    first == vec![1, 2] && second == vec![3, 1]
}

#[cfg(all(test, not(axtest)))]
fn failed_event_delivery_requeues_the_claimed_interest_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let target = FlappingReadyFile::new();
    target.make_ready();
    let target_file: Arc<dyn FileLike> = target.clone();
    if epoll
        .add_file_for_test(1, target_file, 0x66, EpollFlags::empty())
        .is_err()
    {
        return false;
    }
    // The epoll interest holds the target weakly, so `target` stays alive
    // here to keep the interest valid for the duration of the test.

    let failed = epoll.poll_events_with(1, |_, _| Err(StarryError::NoMemory));
    // The scan had already claimed the interest, so the failed delivery must
    // publish it again instead of leaving it out of the ready queue.
    matches!(failed, Err(StarryError::NoMemory))
        && epoll.ready_queue_probe_for_test(1) == (1, true)
        && matches!(collect_one_event(&epoll), Ok((1, Some(0x66))))
}

/// Blocks the first armed readiness poll until the test releases it, so a
/// concurrent scan can be paused inside a specific window.
#[cfg(all(test, not(axtest)))]
struct PollGate {
    state: std::sync::Mutex<PollGateState>,
    cv: std::sync::Condvar,
}

#[cfg(all(test, not(axtest)))]
struct PollGateState {
    armed: bool,
    entered: bool,
    released: bool,
}

#[cfg(all(test, not(axtest)))]
impl PollGate {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(PollGateState {
                armed: false,
                entered: false,
                released: false,
            }),
            cv: std::sync::Condvar::new(),
        }
    }

    fn arm(&self) {
        let mut state = self.state.lock().expect("poll gate poisoned");
        state.armed = true;
        state.entered = false;
        state.released = false;
    }

    fn maybe_block(&self) {
        let mut state = self.state.lock().expect("poll gate poisoned");
        if !state.armed {
            return;
        }
        state.armed = false;
        state.entered = true;
        self.cv.notify_all();
        while !state.released {
            state = self.cv.wait(state).expect("poll gate poisoned");
        }
    }

    fn wait_entered(&self) {
        let mut state = self.state.lock().expect("poll gate poisoned");
        while !state.entered {
            state = self.cv.wait(state).expect("poll gate poisoned");
        }
    }

    fn release(&self) {
        let mut state = self.state.lock().expect("poll gate poisoned");
        state.released = true;
        self.cv.notify_all();
    }
}

/// Readiness mock that records concurrent polls and can pause one poll.
#[cfg(all(test, not(axtest)))]
struct GatedReadyFile {
    ready: AtomicBool,
    active_polls: AtomicUsize,
    max_concurrent_polls: AtomicUsize,
    gate: PollGate,
    poll_waiters: PollSet,
}

#[cfg(all(test, not(axtest)))]
impl GatedReadyFile {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(false),
            active_polls: AtomicUsize::new(0),
            max_concurrent_polls: AtomicUsize::new(0),
            gate: PollGate::new(),
            poll_waiters: PollSet::new(),
        })
    }

    fn make_ready(&self) {
        self.ready.store(true, Ordering::Release);
        unsafe { self.poll_waiters.wake(IoEvents::IN) };
    }

    fn make_stale(&self) {
        self.ready.store(false, Ordering::Release);
    }

    fn notify(&self) {
        unsafe { self.poll_waiters.wake(IoEvents::IN) };
    }

    fn arm_next_poll(&self) {
        self.gate.arm();
    }

    fn wait_poll_entered(&self) {
        self.gate.wait_entered();
    }

    fn release_poll(&self) {
        self.gate.release();
    }

    fn max_concurrent_polls(&self) -> usize {
        self.max_concurrent_polls.load(Ordering::Acquire)
    }
}

#[cfg(all(test, not(axtest)))]
impl FileLike for GatedReadyFile {
    fn validate_write_access(&self) -> crate::StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "axtest:[epoll-gated-ready-file]".into()
    }
}

#[cfg(all(test, not(axtest)))]
impl Pollable for GatedReadyFile {
    fn poll(&self) -> IoEvents {
        let active = self.active_polls.fetch_add(1, Ordering::AcqRel) + 1;
        self.max_concurrent_polls
            .fetch_max(active, Ordering::AcqRel);
        self.gate.maybe_block();
        self.active_polls.fetch_sub(1, Ordering::AcqRel);
        if self.ready.load(Ordering::Acquire) {
            IoEvents::IN
        } else {
            IoEvents::empty()
        }
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        unsafe { sink.register_shared(&self.poll_waiters, events) };
    }
}

/// One-shot gate held by a delivery closure until the test releases it.
#[cfg(all(test, not(axtest)))]
struct CopyGate {
    state: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
}

#[cfg(all(test, not(axtest)))]
impl CopyGate {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(false),
            cv: std::sync::Condvar::new(),
        }
    }

    fn wait(&self) {
        let mut state = self.state.lock().expect("copy gate poisoned");
        while !*state {
            state = self.cv.wait(state).expect("copy gate poisoned");
        }
    }

    fn open(&self) {
        let mut state = self.state.lock().expect("copy gate poisoned");
        *state = true;
        self.cv.notify_all();
    }
}

#[cfg(all(test, not(axtest)))]
fn dual_query_waits_for_inflight_candidate_for_test() -> bool {
    bind_test_cpu_area();
    use std::{sync::mpsc, time::Duration};

    let epoll = Arc::new(Epoll::new());
    let target = GatedReadyFile::new();
    target.make_ready();
    let target_file: Arc<dyn FileLike> = target.clone();
    if epoll
        .add_file_for_test(1, target_file, 0x71, EpollFlags::empty())
        .is_err()
    {
        return false;
    }
    target.arm_next_poll();
    let epoll_a = Arc::clone(&epoll);
    let a = std::thread::spawn(move || {
        bind_test_cpu_area();
        epoll_a.inner.has_ready_events()
    });
    target.wait_poll_entered();

    let epoll_b = Arc::clone(&epoll);
    let (sender, receiver) = mpsc::channel();
    let b = std::thread::spawn(move || {
        bind_test_cpu_area();
        let _ = sender.send(epoll_b.inner.has_ready_events());
    });
    // A second query must wait for A's scan ownership instead of observing an
    // empty queue while A holds the only candidate in flight.
    let early = receiver.recv_timeout(Duration::from_millis(100));
    target.release_poll();
    let a_result = a.join().unwrap_or(false);
    let b_result = match early {
        Ok(result) => Some(result),
        Err(_) => receiver.recv_timeout(Duration::from_secs(10)).ok(),
    };
    let b_joined = b.join().is_ok();
    early.is_err()
        && a_result
        && b_joined
        && b_result == Some(true)
        && target.max_concurrent_polls() <= 1
}

#[cfg(all(test, not(axtest)))]
fn query_waits_for_delivery_inflight_candidate_for_test() -> bool {
    bind_test_cpu_area();
    use std::{sync::mpsc, time::Duration};

    let epoll = Arc::new(Epoll::new());
    let target = GatedReadyFile::new();
    target.make_ready();
    let target_file: Arc<dyn FileLike> = target.clone();
    if epoll
        .add_file_for_test(1, target_file, 0x72, EpollFlags::empty())
        .is_err()
    {
        return false;
    }
    let copy_gate = Arc::new(CopyGate::new());
    let (entered_sender, entered_receiver) = mpsc::channel();
    let epoll_delivery = Arc::clone(&epoll);
    let gate = Arc::clone(&copy_gate);
    let delivery = std::thread::spawn(move || {
        bind_test_cpu_area();
        let mut delivered = None;
        let result = epoll_delivery.poll_events_with(1, |_index, event| {
            let _ = entered_sender.send(());
            gate.wait();
            delivered = Some(event.data);
            Ok(())
        });
        (result, delivered)
    });
    if entered_receiver
        .recv_timeout(Duration::from_secs(10))
        .is_err()
    {
        copy_gate.open();
        let _ = delivery.join();
        return false;
    }

    let epoll_query = Arc::clone(&epoll);
    let (sender, receiver) = mpsc::channel();
    let query = std::thread::spawn(move || {
        bind_test_cpu_area();
        let _ = sender.send(epoll_query.inner.has_ready_events());
    });
    // The delivery owns the candidate while it is in the user-copy window; a
    // concurrent query must wait instead of observing a false empty queue.
    let early = receiver.recv_timeout(Duration::from_millis(100));
    copy_gate.open();
    let delivery_ok = matches!(delivery.join(), Ok((Ok(1), Some(0x72))));
    let query_result = match early {
        Ok(result) => Some(result),
        Err(_) => receiver.recv_timeout(Duration::from_secs(10)).ok(),
    };
    let query_joined = query.join().is_ok();
    // The level-triggered candidate is re-linked behind the unvisited entries,
    // so the query sees its real readiness once the scan guard is released.
    early.is_err()
        && delivery_ok
        && query_joined
        && query_result == Some(true)
        && target.max_concurrent_polls() <= 1
}

#[cfg(all(test, not(axtest)))]
fn callback_during_claimed_scan_keeps_tail_candidate_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Arc::new(Epoll::new());
    let target = GatedReadyFile::new();
    target.make_ready();
    let target_file: Arc<dyn FileLike> = target.clone();
    if epoll
        .add_file_for_test(1, target_file, 0x76, EpollFlags::empty())
        .is_err()
    {
        return false;
    }
    // The add recheck queued the interest with an armed lease. Turning the
    // file stale keeps that candidate, and arming the gate pauses the next
    // readiness check while the scan owns it.
    target.make_stale();
    target.arm_next_poll();
    let epoll_scan = Arc::clone(&epoll);
    let scan = std::thread::spawn(move || {
        bind_test_cpu_area();
        epoll_scan.inner.has_ready_events()
    });
    target.wait_poll_entered();
    // A notification lands while the candidate is claimed: it must merge into
    // the ownership state instead of being dropped or duplicating the entry.
    target.notify();
    target.release_poll();
    let scanned = scan.join().unwrap_or(true);
    let merged = epoll.ready_queue_probe_for_test(1) == (1, true);
    // The merged notification stays a candidate; the next query observes real
    // readiness instead of a permanently lost wakeup.
    target.make_ready();
    !scanned && merged && epoll.inner.has_ready_events()
}

#[cfg(all(test, not(axtest)))]
fn query_after_edge_delivery_reports_no_stale_readiness_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let target = GatedReadyFile::new();
    let target_file: Arc<dyn FileLike> = target.clone();
    if epoll
        .add_file_for_test(1, target_file, 0x73, EpollFlags::EDGE_TRIGGER)
        .is_err()
    {
        return false;
    }
    target.make_ready();
    let delivered = matches!(collect_one_event(&epoll), Ok((1, Some(0x73))));
    // The edge was consumed and no new notification arrived, so the still
    // readable file must not be reported by a query.
    let not_ready = !epoll.inner.has_ready_events();
    target.make_ready();
    delivered && not_ready && matches!(collect_one_event(&epoll), Ok((1, Some(0x73))))
}

#[cfg(all(test, not(axtest)))]
fn oneshot_delivery_disables_until_mod_rearms_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let target = GatedReadyFile::new();
    target.make_ready();
    let target_file: Arc<dyn FileLike> = target.clone();
    if epoll
        .add_file_for_test(1, target_file.clone(), 0x74, EpollFlags::ONESHOT)
        .is_err()
    {
        return false;
    }
    // The add recheck queued the ready interest; delivering it fires the shot.
    let delivered = matches!(collect_one_event(&epoll), Ok((1, Some(0x74))));
    let disabled_query = !epoll.inner.has_ready_events();
    let empty_queue = epoll.ready_queue_probe_for_test(1) == (0, false);
    // A still-readable file stays silent until MOD re-arms and rechecks it.
    let silent_again = matches!(
        collect_one_event(&epoll).err(),
        Some(StarryError::WouldBlock)
    );
    let rearmed = epoll
        .modify_file_for_test(1, &target_file, 0x75, EpollFlags::ONESHOT)
        .is_ok();
    let redelivered = matches!(collect_one_event(&epoll), Ok((1, Some(0x75))));
    delivered && disabled_query && empty_queue && silent_again && rearmed && redelivered
}

#[cfg(all(test, not(axtest)))]
fn failed_event_copy_restores_candidate_at_front_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let first = FlappingReadyFile::new();
    let second = FlappingReadyFile::new();
    first.make_ready();
    second.make_ready();
    let first_file: Arc<dyn FileLike> = first.clone();
    let second_file: Arc<dyn FileLike> = second.clone();
    if epoll
        .add_file_for_test(1, first_file, 0x81, EpollFlags::empty())
        .is_err()
        || epoll
            .add_file_for_test(2, second_file, 0x82, EpollFlags::empty())
            .is_err()
    {
        return false;
    }
    let mut delivered = None;
    let mut calls = 0usize;
    let result = epoll.poll_events_with(2, |_index, event| {
        calls += 1;
        if calls == 1 {
            delivered = Some(event.data);
            Ok(())
        } else {
            Err(StarryError::NoMemory)
        }
    });
    // One event was already recorded, so the wait reports it; the failed
    // candidate is restored at the front while the delivered LT one sits
    // behind it, so the next wait visits the failed candidate first.
    matches!(result, Ok(1))
        && delivered == Some(0x81)
        && matches!(collect_one_event(&epoll), Ok((1, Some(0x82))))
        && matches!(collect_one_event(&epoll), Ok((1, Some(0x81))))
}

#[cfg(all(test, not(axtest)))]
fn modify_and_delete_replace_queued_candidate_identity_for_test() -> bool {
    bind_test_cpu_area();
    let epoll = Epoll::new();
    let target = FlappingReadyFile::new();
    target.make_ready();
    let target_file: Arc<dyn FileLike> = target.clone();
    if epoll
        .add_file_for_test(1, target_file.clone(), 0x91, EpollFlags::empty())
        .is_err()
    {
        return false;
    }
    // MOD replaces the queued interest once: the old generation never delivers.
    let modified = epoll
        .modify_file_for_test(1, &target_file, 0x92, EpollFlags::empty())
        .is_ok();
    let after_modify = epoll.ready_queue_probe_for_test(1) == (1, true)
        && matches!(collect_one_event(&epoll), Ok((1, Some(0x92))));
    // DEL removes the exact queued candidate and its map entry together.
    let deleted = epoll.delete_file_for_test(1, &target_file).is_ok();
    let after_delete =
        !epoll.inner.has_ready_events() && epoll.ready_queue_probe_for_test(1) == (0, false);
    // Re-adding the same fd queues the fresh interest and delivers its data.
    let fresh = FlappingReadyFile::new();
    fresh.make_ready();
    let fresh_file: Arc<dyn FileLike> = fresh.clone();
    let readded = epoll
        .add_file_for_test(1, fresh_file, 0x93, EpollFlags::empty())
        .is_ok();
    modified
        && after_modify
        && deleted
        && after_delete
        && readded
        && matches!(collect_one_event(&epoll), Ok((1, Some(0x93))))
}

#[cfg(test)]
mod tests {
    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn concurrent_reverse_add_is_serialized() {
        assert!(super::concurrent_reverse_add_is_serialized_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn epoll_notify_worker_flushes_deferred_wake() {
        assert!(super::epoll_notify_worker_flushes_deferred_wake_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn nested_child_last_ref_drops_outside_topology_lock() {
        assert!(
            super::nested_child_last_ref_drops_outside_topology_lock_for_test(),
            "the last nested child epoll reference must be dropped after the topology lock"
        );
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn scanned_child_last_ref_drops_outside_topology_lock() {
        assert!(
            super::scanned_child_last_ref_drops_outside_topology_lock_for_test(),
            "the last reference upgraded by the topology scan must be dropped after the lock"
        );
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn modify_classified_file_last_ref_drops_outside_locks() {
        assert!(
            super::modify_classified_file_last_ref_drops_outside_locks_for_test(),
            "MOD must not upgrade or last-release the interest target under the topology lock"
        );
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn add_classified_file_last_ref_drops_outside_locks() {
        assert!(
            super::add_classified_file_last_ref_drops_outside_locks_for_test(),
            "ADD must not upgrade or last-release the interest target under the topology lock"
        );
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn callback_releases_last_reference_in_notify_worker() {
        assert!(super::callback_releases_last_reference_in_notify_worker_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn level_aliases_are_both_delivered() {
        assert!(super::level_aliases_are_both_delivered_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn exclusive_aliases_publish_only_one_interest() {
        assert!(super::exclusive_aliases_publish_only_one_interest_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn edge_readiness_requires_a_new_notification() {
        assert!(super::edge_readiness_requires_a_new_notification_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn edge_callback_does_not_reenter_target() {
        assert!(super::edge_callback_does_not_reenter_target_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn level_callback_does_not_reenter_target() {
        assert!(super::level_callback_does_not_reenter_target_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn wake_during_registration_is_deferred() {
        assert!(super::wake_during_registration_is_deferred_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn requeues_readiness_observed_during_rearm() {
        assert!(super::epoll_requeues_readiness_observed_during_rearm_for_test());
    }
    #[cfg(all(test, not(axtest)))]
    #[test]
    fn armed_lease_survives_repeated_waits() {
        assert!(super::armed_lease_survives_repeated_waits_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn notified_lease_is_registered_again() {
        assert!(super::notified_lease_is_registered_again_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn one_shot_queued_by_recheck_releases_its_lease() {
        assert!(super::one_shot_queued_by_recheck_releases_its_lease_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn closed_file_releases_its_armed_lease() {
        assert!(super::closed_file_releases_its_armed_lease_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn stale_recheck_rearms_and_republishes_for_context_free_source() {
        assert!(super::stale_recheck_rearms_and_republishes_for_context_free_source_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn concurrent_stale_cleaners_keep_ready_queue_invariants() {
        assert!(super::concurrent_stale_cleaners_keep_ready_queue_invariants_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn stale_ready_queue_walk_handles_many_dead_entries() {
        assert!(super::stale_ready_queue_walk_handles_many_dead_entries_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn stale_ready_queue_walk_keeps_live_entries_in_place() {
        assert!(super::stale_ready_queue_walk_keeps_live_entries_in_place_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn ready_queue_capacity_holds_every_recorded_interest() {
        assert!(super::ready_queue_capacity_holds_every_recorded_interest_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn ready_scan_rotates_unvisited_entries_behind_level_triggered_ones() {
        assert!(super::ready_scan_rotates_unvisited_entries_behind_level_triggered_ones_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn failed_event_delivery_requeues_the_claimed_interest() {
        assert!(super::failed_event_delivery_requeues_the_claimed_interest_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn dual_query_waits_for_inflight_candidate() {
        assert!(super::dual_query_waits_for_inflight_candidate_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn query_waits_for_delivery_inflight_candidate() {
        assert!(super::query_waits_for_delivery_inflight_candidate_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn callback_during_claimed_scan_keeps_tail_candidate() {
        assert!(super::callback_during_claimed_scan_keeps_tail_candidate_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn query_after_edge_delivery_reports_no_stale_readiness() {
        assert!(super::query_after_edge_delivery_reports_no_stale_readiness_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn oneshot_delivery_disables_until_mod_rearms() {
        assert!(super::oneshot_delivery_disables_until_mod_rearms_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn failed_event_copy_restores_candidate_at_front() {
        assert!(super::failed_event_copy_restores_candidate_at_front_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn modify_and_delete_replace_queued_candidate_identity() {
        assert!(super::modify_and_delete_replace_queued_candidate_identity_for_test());
    }
}
