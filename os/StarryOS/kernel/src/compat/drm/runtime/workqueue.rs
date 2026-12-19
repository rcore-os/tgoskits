// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Shared executor for display commits, connector teardown and GPU completions.
//! All producers share one allocation-free FIFO. A worker
//! can release the storage containing its item, so after dispatch the pool only
//! compares its address until the worker retires the execution slot.

use alloc::{boxed::Box, string::String};
use core::{
    fmt::Write as _,
    hint::spin_loop,
    ops::{Deref, DerefMut},
    ptr,
    sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
};

use crate::compat::drm::runtime::locks::NoPreemptIrqSave;

const WORKER_UNINITIALIZED: u8 = 0;
const WORKER_STARTING: u8 = 1;
const WORKER_READY: u8 = 2;
/// Failure from an operation which needs the asynchronous work runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkqueueError {
    /// No task-context worker could be published.
    WorkerUnavailable,
    /// A blocking operation was attempted from a context that cannot block.
    ContextCannotBlock,
    /// The native wait provider could not block the caller.
    WaitFailed,
}

/// Intrusive item embedded in a stable owner. The link belongs to WORK_QUEUE.
/// A zeroed record in a newly allocated DRM object is inert until initialized.
#[repr(C)]
pub struct WorkItem {
    next: *mut WorkItem,
    function: Option<unsafe fn(*mut WorkItem)>,
}

impl WorkItem {
    /// Install a callback before exposing the item to any producer.
    pub const fn new(function: unsafe fn(*mut WorkItem)) -> Self {
        Self {
            next: ptr::null_mut(),
            function: Some(function),
        }
    }
}

struct WorkList {
    head: *mut WorkItem,
    tail: *mut WorkItem,
    // Compared only by address. A callback may free its own storage.
    active: [*mut WorkItem; MAX_WORKERS],
}

impl WorkList {
    const fn new() -> Self {
        Self {
            head: ptr::null_mut(),
            tail: ptr::null_mut(),
            active: [ptr::null_mut(); MAX_WORKERS],
        }
    }

    /// A queued tail has no next link. A running item may be queued again.
    ///
    /// # Safety
    /// The caller holds WORK_QUEUE and keeps the item live through dispatch.
    unsafe fn push(&mut self, work: *mut WorkItem) -> bool {
        // SAFETY: The queue lock serializes all reads and writes of next.
        if self.tail == work || !unsafe { (*work).next }.is_null() {
            return false;
        }
        if self.tail.is_null() {
            self.head = work;
        } else {
            // SAFETY: The tail is linked and live under the queue lock.
            unsafe { (*self.tail).next = work };
        }
        self.tail = work;
        true
    }

    /// A requeued callback cannot overlap itself. Skip it without delaying
    /// independent work, preserving FIFO order among runnable items.
    fn runnable(&self) -> Option<(*mut WorkItem, *mut WorkItem)> {
        let mut previous = ptr::null_mut();
        let mut work = self.head;
        while !work.is_null() {
            if !self.active.contains(&work) {
                return Some((previous, work));
            }
            previous = work;
            // SAFETY: All linked items stay live while WORK_QUEUE is locked.
            work = unsafe { (*work).next };
        }
        None
    }

    fn take(&mut self, index: usize) -> Option<*mut WorkItem> {
        let (previous, work) = self.runnable()?;
        // SAFETY: Both links came from this queue under the same lock.
        let next = unsafe { ptr::replace(ptr::addr_of_mut!((*work).next), ptr::null_mut()) };
        if previous.is_null() {
            self.head = next;
        } else {
            // SAFETY: The predecessor is still linked and owned by this queue.
            unsafe { (*previous).next = next };
        }
        if self.tail == work {
            self.tail = previous;
        }
        assert!(self.active[index].is_null());
        self.active[index] = work;
        Some(work)
    }

    fn finish(&mut self, index: usize, work: *mut WorkItem) {
        assert_eq!(
            self.active[index], work,
            "work callback completed without ownership"
        );
        self.active[index] = ptr::null_mut();
    }

    /// # Safety
    /// The caller holds a live reference to the item.
    unsafe fn busy(&self, work: *mut WorkItem) -> bool {
        // SAFETY: The caller retains the item and this list protects its link.
        self.tail == work || !unsafe { (*work).next }.is_null() || self.active.contains(&work)
    }
}
// Queue pointers are accessed only while WORK_QUEUE is locked, and the caller
// owns each work item through its dispatch lifetime.
// SAFETY: `WorkList` contains intrusive pointers (`WorkItem`). It is `Send` because access
// is strictly synchronized by `IrqSpinLock<WorkList>` (`WORK_QUEUE`), and the list owns its head/tail pointers.
unsafe impl Send for WorkList {}

struct IrqSpinLock<T> {
    held: AtomicBool,
    data: core::cell::UnsafeCell<T>,
}

// SAFETY: `IrqSpinLock` synchronizes access to `data` via an atomic spinlock with interrupts and preemption
// disabled. If `T: Send`, transferring ownership across threads is safe.
unsafe impl<T: Send> Send for IrqSpinLock<T> {}
// SAFETY: `IrqSpinLock` ensures mutually exclusive mutable access to `T` via `IrqSpinGuard`. Multiple threads
// can share `IrqSpinLock<T>` safely.
unsafe impl<T: Send> Sync for IrqSpinLock<T> {}

impl<T> IrqSpinLock<T> {
    const fn new(data: T) -> Self {
        Self {
            held: AtomicBool::new(false),
            data: core::cell::UnsafeCell::new(data),
        }
    }

    fn lock(&self) -> IrqSpinGuard<'_, T> {
        let irq_guard = NoPreemptIrqSave::new();
        while self
            .held
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Test-and-test-and-set: the Acquire CAS is the synchronization point;
            // this poll only waits for the holder's Release store before retrying.
            // sync-lint: ignore suspicious_relaxed_wait_condition
            // sync-lint: ignore suspicious_relaxed_mixed_ordering
            while self.held.load(Ordering::Relaxed) {
                spin_loop();
            }
        }
        IrqSpinGuard {
            lock: self,
            _irq_guard: irq_guard,
        }
    }
}

struct IrqSpinGuard<'a, T> {
    lock: &'a IrqSpinLock<T>,
    _irq_guard: NoPreemptIrqSave,
}

impl<T> Deref for IrqSpinGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: The spinlock was acquired with Acquire ordering, guaranteeing exclusive access
        // to `data` while this guard exists.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for IrqSpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: The spinlock was acquired with Acquire ordering, and `&mut self` guarantees
        // exclusive mutable access to `data`.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for IrqSpinGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.held.store(false, Ordering::Release);
    }
}

static WORK_QUEUE: IrqSpinLock<WorkList> = IrqSpinLock::new(WorkList::new());
static WORKER_STATE: AtomicU8 = AtomicU8::new(WORKER_UNINITIALIZED);
static WORK_GENERATION: AtomicUsize = AtomicUsize::new(0);
/// Items on the FIFO (pending, not yet running). Changed under `WORK_QUEUE`.
static QUEUED: AtomicUsize = AtomicUsize::new(0);
/// Upper bound on pool workers. Each one is a kernel task with its own stack.
pub const MAX_WORKERS: usize = 32;
const INITIAL_WORKERS: usize = 2;
/// How long runnable work may wait with no idle worker before the manager
/// adds one: long enough that ordinary busy workers pick it up first.
const STARVATION_GRACE_NS: u64 = 10_000_000;

static NR_WORKERS: AtomicUsize = AtomicUsize::new(0);
static IDLE_WORKERS: AtomicUsize = AtomicUsize::new(0);

fn notify_workers() {
    WORK_GENERATION.fetch_add(1, Ordering::Release);
    crate::compat::drm::runtime::wait::wake_all();
}

/// Wake the manager when work is queued and every worker is occupied.
fn kick_manager_if_starved() {
    if QUEUED.load(Ordering::Acquire) != 0 && IDLE_WORKERS.load(Ordering::Acquire) == 0 {
        crate::compat::drm::runtime::wait::wake_all();
    }
}

fn make_task_name(prefix: &str, index: Option<usize>) -> Result<String, WorkqueueError> {
    let mut name = String::new();
    name.try_reserve_exact(24)
        .map_err(|_| WorkqueueError::WorkerUnavailable)?;
    name.push_str(prefix);
    if let Some(index) = index {
        let _ = write!(name, "/{index}");
    }
    Ok(name)
}

/// Claim the next worker slot and start its task. Called only by the
/// executor initializer and by the single manager task.
fn spawn_worker() -> Result<(), WorkqueueError> {
    let index = NR_WORKERS.load(Ordering::Acquire);
    if index >= MAX_WORKERS {
        return Err(WorkqueueError::WorkerUnavailable);
    }
    let name = make_task_name("kworker", Some(index))?;
    crate::compat::drm::runtime::worker::spawn(name, Box::new(move || workqueue_worker(index)))
        .map_err(|_| WorkqueueError::WorkerUnavailable)?;
    NR_WORKERS.store(index + 1, Ordering::Release);
    Ok(())
}

/// Start the persistent worker pool from blockable task context.
/// This is idempotent and must complete before queued work can run.
pub fn init_workqueue_executor() -> Result<(), WorkqueueError> {
    if !crate::compat::drm::runtime::worker::can_block_current() {
        return Err(WorkqueueError::ContextCannotBlock);
    }

    loop {
        match WORKER_STATE.load(Ordering::Acquire) {
            WORKER_READY => return Ok(()),
            WORKER_STARTING => {
                let ready = || WORKER_STATE.load(Ordering::Acquire) != WORKER_STARTING;
                if !crate::compat::drm::runtime::wait::wait_until_ready(None, &ready) {
                    return Err(WorkqueueError::WaitFailed);
                }
            }
            WORKER_UNINITIALIZED => {
                if WORKER_STATE
                    .compare_exchange(
                        WORKER_UNINITIALIZED,
                        WORKER_STARTING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    continue;
                }

                let started = (|| {
                    while NR_WORKERS.load(Ordering::Acquire) < INITIAL_WORKERS {
                        spawn_worker()?;
                    }
                    let name = make_task_name("kworker-manager", None)?;
                    crate::compat::drm::runtime::worker::spawn(name, Box::new(workqueue_manager))
                        .map_err(|_| WorkqueueError::WorkerUnavailable)?;
                    Ok(())
                })();
                if let Err(error) = started {
                    // Workers already spawned stay parked until a later
                    // initializer publishes READY.
                    WORKER_STATE.store(WORKER_UNINITIALIZED, Ordering::Release);
                    crate::compat::drm::runtime::wait::wake_all();
                    return Err(error);
                }
                WORKER_STATE.store(WORKER_READY, Ordering::Release);
                notify_workers();
                return Ok(());
            }
            _ => unreachable!("invalid workqueue worker state"),
        }
    }
}

/// Queue one invocation, coalescing duplicate requests while it is pending.
/// The runtime starts the pool before publishing any device. Producers can
/// hold driver locks and must never attempt to initialize the executor.
///
/// # Safety
/// The initialized item must stay at a fixed address until its callback takes
/// ownership. Requeueing or flushing requires the owner to retain the item
/// through those operations. Only the executor may mutate the queue link.
pub unsafe fn queue_work(work: *mut WorkItem) -> bool {
    {
        let mut queue = WORK_QUEUE.lock();
        // SAFETY: The caller retains the initialized item through dispatch.
        if !unsafe { queue.push(work) } {
            return false;
        }
        QUEUED.fetch_add(1, Ordering::AcqRel);
    }
    notify_workers();
    kick_manager_if_starved();
    true
}

fn has_runnable_work() -> bool {
    let queue = WORK_QUEUE.lock();
    queue.runnable().is_some()
}

fn take_work(index: usize) -> *mut WorkItem {
    let taken = {
        let mut queue = WORK_QUEUE.lock();
        let Some(work) = queue.take(index) else {
            return ptr::null_mut();
        };
        QUEUED.fetch_sub(1, Ordering::AcqRel);
        work
    };
    kick_manager_if_starved();
    taken
}

fn finish_work(index: usize, work: *mut WorkItem) {
    WORK_QUEUE.lock().finish(index, work);
    crate::compat::drm::runtime::wait::wake_all();
    if QUEUED.load(Ordering::Acquire) != 0 {
        notify_workers();
    }
}

/// # Safety
/// The caller keeps the item live across the check, even if its callback returns.
unsafe fn work_busy(work: *mut WorkItem) -> bool {
    // SAFETY: The caller retains the item across the locked lookup.
    unsafe { WORK_QUEUE.lock().busy(work) }
}

fn workqueue_worker(index: usize) {
    let ready = || WORKER_STATE.load(Ordering::Acquire) == WORKER_READY;
    assert!(
        crate::compat::drm::runtime::wait::wait_until_ready(None, &ready),
        "workqueue worker could not wait for executor publication"
    );

    loop {
        let generation = WORK_GENERATION.load(Ordering::Acquire);

        let work = take_work(index);
        if !work.is_null() {
            // SAFETY: `work` is a valid `WorkItem` popped from the queue.
            let callback =
                unsafe { (*work).function }.expect("queued work item has no initialized callback");
            // SAFETY: `callback` is a valid work function and `work` points to the active `WorkItem`.
            unsafe { callback(work) };
            finish_work(index, work);
            continue;
        }

        IDLE_WORKERS.fetch_add(1, Ordering::AcqRel);
        let changed = || WORK_GENERATION.load(Ordering::Acquire) != generation;
        assert!(
            crate::compat::drm::runtime::wait::wait_until_ready(None, &changed),
            "workqueue worker lost its waitable task context"
        );
        IDLE_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Grow the pool when runnable work has waited `STARVATION_GRACE_NS` with no
/// idle worker: every worker is busy or blocked, possibly on that very work.
fn workqueue_manager() {
    assert!(
        crate::compat::drm::runtime::worker::can_block_current(),
        "workqueue manager has no blockable task context"
    );
    let ready = || WORKER_STATE.load(Ordering::Acquire) == WORKER_READY;
    assert!(
        crate::compat::drm::runtime::wait::wait_until_ready(None, &ready),
        "workqueue manager could not wait for executor publication"
    );
    let starved = || {
        QUEUED.load(Ordering::Acquire) != 0
            && IDLE_WORKERS.load(Ordering::Acquire) == 0
            && NR_WORKERS.load(Ordering::Acquire) < MAX_WORKERS
    };
    loop {
        // Starvation is transient: a worker may take the queued item between
        // the wait provider's predicate check and this final recheck.
        if !crate::compat::drm::runtime::wait::wait_until_ready(None, &starved) {
            continue;
        }
        let never_ready = || false;
        let _ = crate::compat::drm::runtime::wait::wait_timeout_until(
            Some(STARVATION_GRACE_NS),
            &never_ready,
        );
        if !starved() || !has_runnable_work() {
            continue;
        }
        match spawn_worker() {
            Ok(()) => log::debug!(
                "workqueue: added worker {} for starved work",
                NR_WORKERS.load(Ordering::Acquire)
            ),
            Err(error) => {
                log::warn!("workqueue: cannot add worker: {error:?}");
                let never_ready = || false;
                let _ = crate::compat::drm::runtime::wait::wait_timeout_until(
                    Some(ax_hal::time::NANOS_PER_SEC),
                    &never_ready,
                );
            }
        }
    }
}

/// Wait for the queued and executing instances of `work` to finish.
///
/// # Safety
/// `work` must remain live and initialized through the wait. The caller must
/// be in task context and must not wait for itself from its own callback.
pub unsafe fn flush_work(work: *mut WorkItem) {
    // SAFETY: The caller retains the item throughout the wait.
    let finished = || !unsafe { work_busy(work) };
    let mut waited_s = 0u64;
    while !finished() {
        if crate::compat::drm::runtime::wait::wait_timeout_until(
            Some(10 * ax_hal::time::NANOS_PER_SEC),
            &finished,
        ) {
            waited_s += 10;
            log::warn!(
                "flush_work stalled {waited_s}s: work={work:p} queued={} idle={}/{}",
                QUEUED.load(Ordering::Acquire),
                IDLE_WORKERS.load(Ordering::Acquire),
                NR_WORKERS.load(Ordering::Acquire)
            );
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {

    use super::*;
    fn new_work() -> Box<WorkItem> {
        Box::new(WorkItem::new(test_callback))
    }

    fn test_callback(_work: *mut WorkItem) {}

    #[test]
    fn timeline_rearms_before_the_previous_worker_retires() {
        use crate::compat::drm::{
            runtime::{
                memory::kzalloc_obj,
                types::{DmaFence, DmaFenceOps},
            },
            sync::{
                dma_fence::{
                    dma_fence_context_alloc, dma_fence_enable_sw_signaling, dma_fence_init,
                    dma_fence_is_signaled, dma_fence_put, dma_fence_signal,
                },
                dma_fence_chain::{dma_fence_chain_alloc, dma_fence_chain_init},
            },
        };

        static OPS: DmaFenceOps = DmaFenceOps {
            get_driver_name: None,
            get_timeline_name: None,
            enable_signaling: None,
            signaled: None,
            wait: None,
            release: None,
            set_deadline: None,
        };

        use core::sync::atomic::AtomicPtr;
        use std::sync::OnceLock;

        static CALLBACK: OnceLock<unsafe fn(*mut WorkItem)> = OnceLock::new();
        static NEXT: AtomicPtr<DmaFence> = AtomicPtr::new(ptr::null_mut());
        static RUNS: AtomicUsize = AtomicUsize::new(0);

        unsafe fn drive_chain(item: *mut WorkItem) {
            // SAFETY: The installed callback is the chain's original worker.
            unsafe { CALLBACK.get().unwrap()(item) };
            RUNS.fetch_add(1, Ordering::Release);
            let next = NEXT.swap(ptr::null_mut(), Ordering::AcqRel);
            if !next.is_null() {
                // SAFETY: The test retains the chain through flush_work.
                unsafe { dma_fence_signal(next) };
            }
        }

        init_workqueue_executor().unwrap();
        // SAFETY: Both children transfer to the chain. The head remains
        // live until both deliveries have retired.
        unsafe {
            let child = || {
                let fence = kzalloc_obj::<DmaFence>();
                assert!(!fence.is_null());
                dma_fence_init(fence, &OPS, ptr::null_mut(), dma_fence_context_alloc(1), 1);
                fence
            };
            let first = child();
            let second = child();
            let chain = dma_fence_chain_alloc();
            assert!(!chain.is_null());
            dma_fence_chain_init(chain, first, second, 2);
            let head = &raw mut (*chain).base;
            let item = &raw mut (*chain).work;
            CALLBACK
                .set((*item).function.replace(drive_chain).unwrap())
                .unwrap();
            NEXT.store(first, Ordering::Release);
            dma_fence_enable_sw_signaling(head);
            dma_fence_signal(second);
            // The first dispatch signals the older point after rearming,
            // before its own slot can retire.
            flush_work(item);
            assert_eq!(RUNS.load(Ordering::Acquire), 2);
            assert!(dma_fence_is_signaled(head));
            dma_fence_put(head);
        }
    }

    #[test]
    fn pending_items_coalesce_without_serializing_distinct_work() {
        let mut queue = WorkList::new();
        let mut first = new_work();
        let mut second = new_work();
        let (first, second) = (&mut *first as *mut WorkItem, &mut *second as *mut WorkItem);
        // SAFETY: `first` and `second` are live valid `WorkItem`s.
        unsafe {
            assert!(queue.push(first));
            assert!(!queue.push(first));
            assert!(queue.push(second));
            assert!(!queue.push(first));
        }
        assert_eq!(queue.take(0).unwrap(), first);
        assert_eq!(queue.take(1).unwrap(), second);
        queue.finish(0, first);
        queue.finish(1, second);
    }

    #[test]
    fn requeued_running_item_waits_for_its_running_instance() {
        let mut queue = WorkList::new();
        let mut work = new_work();
        let work = &mut *work as *mut WorkItem;
        // SAFETY: `work` is a live valid `WorkItem`.
        unsafe { assert!(queue.push(work)) };
        assert_eq!(queue.take(0).unwrap(), work);

        // SAFETY: `work` is a live valid `WorkItem`.
        unsafe { assert!(queue.push(work)) };
        assert!(
            queue.take(1).is_none(),
            "work item ran on two workers at once"
        );
        let mut other = new_work();
        let other = &mut *other as *mut WorkItem;
        // SAFETY: The box stays alive while the second worker runs the item.
        unsafe { assert!(queue.push(other)) };
        assert_eq!(queue.take(1).unwrap(), other);
        queue.finish(1, other);
        queue.finish(0, work);
        assert_eq!(queue.take(1).unwrap(), work);
        queue.finish(1, work);
        // SAFETY: The owning box remains live until the end of the test.
        assert!(!unsafe { queue.busy(work) });
    }
}
