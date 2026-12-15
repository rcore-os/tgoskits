// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Shared executor for display commits, connector teardown and GPU completions.
//! Ordinary work and IRQ callbacks use separate allocation-free FIFOs. A worker
//! can release the storage containing its item, so after dispatch the pool only
//! compares its address until the worker retires the execution slot.

use alloc::{boxed::Box, string::String};
use core::{
    fmt::Write as _,
    hint::spin_loop,
    ops::{Deref, DerefMut},
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering},
};

use crate::{
    locks::NoPreemptIrqSave,
    types::{IrqWork, IrqWorkNode},
};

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
    irq_head: *mut IrqWorkNode,
    irq_tail: *mut IrqWorkNode,
}

impl WorkList {
    const fn new() -> Self {
        Self {
            head: ptr::null_mut(),
            tail: ptr::null_mut(),
            irq_head: ptr::null_mut(),
            irq_tail: ptr::null_mut(),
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
            if !running_anywhere(work) {
                return Some((previous, work));
            }
            previous = work;
            // SAFETY: All linked items stay live while WORK_QUEUE is locked.
            work = unsafe { (*work).next };
        }
        None
    }

    fn pop(&mut self) -> Option<*mut WorkItem> {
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
        Some(work)
    }

    /// Append an IRQ work node to the deferred FIFO. The caller holds
    /// `WORK_QUEUE`; the node must not be linked in another queue.
    ///
    /// # Safety
    /// `work` must point to a live `IrqWork` whose `node` is unlinked (`next` is null).
    /// The caller must hold `WORK_QUEUE`.
    unsafe fn push_irq(&mut self, work: *mut IrqWork) {
        // SAFETY: Caller guarantees `work` points to a live `IrqWork`.
        let node = unsafe { ptr::addr_of_mut!((*work).node) };
        // SAFETY: `node` points to the `node` field within `work`.
        assert!(unsafe { (*node).next.is_null() });
        if self.irq_tail.is_null() {
            self.irq_head = node;
        } else {
            // SAFETY: `self.irq_tail` points to a valid queued node under `WORK_QUEUE`.
            unsafe { (*self.irq_tail).next = node };
        }
        self.irq_tail = node;
    }

    /// Remove the oldest IRQ work node. The caller holds `WORK_QUEUE`.
    ///
    /// # Safety
    /// The caller must hold `WORK_QUEUE`.
    unsafe fn pop_irq(&mut self) -> *mut IrqWork {
        let node = self.irq_head;
        if node.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: `node` is non-null and points to a queued `IrqWorkNode` under `WORK_QUEUE`.
        self.irq_head = unsafe { (*node).next };
        if self.irq_head.is_null() {
            self.irq_tail = ptr::null_mut();
        }
        // SAFETY: `node` points to the dequeued `IrqWorkNode`.
        unsafe { (*node).next = ptr::null_mut() };
        // SAFETY: `node` was embedded in a live `IrqWork` struct at `offset_of!(IrqWork, node)`.
        unsafe {
            node.cast::<u8>()
                .sub(core::mem::offset_of!(IrqWork, node))
                .cast()
        }
    }
}
// Queue pointers are accessed only while WORK_QUEUE is locked, and the caller
// owns each work item through its dispatch lifetime.
// SAFETY: `WorkList` contains intrusive pointers (`WorkItem`, `IrqWorkNode`). It is `Send` because access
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
/// IRQ work on the shared deferred FIFO (pending, not yet running).
static IRQ_QUEUED: AtomicUsize = AtomicUsize::new(0);
/// Bound uninterrupted IRQ-work execution so ordinary work cannot starve.
const MAX_IRQ_WORK_BURST: usize = 8;

/// Upper bound on pool workers. Each one is a kernel task with its own stack.
pub const MAX_WORKERS: usize = 32;
const INITIAL_WORKERS: usize = 2;
/// How long runnable work may wait with no idle worker before the manager
/// adds one: long enough that ordinary busy workers pick it up first.
const STARVATION_GRACE_NS: u64 = 10_000_000;

struct WorkerSlot {
    current: AtomicPtr<WorkItem>,
}

impl WorkerSlot {
    const fn new() -> Self {
        Self {
            current: AtomicPtr::new(ptr::null_mut()),
        }
    }
}

static WORKERS: [WorkerSlot; MAX_WORKERS] = [const { WorkerSlot::new() }; MAX_WORKERS];
/// Claimed prefix of `WORKERS`.
static NR_WORKERS: AtomicUsize = AtomicUsize::new(0);
static IDLE_WORKERS: AtomicUsize = AtomicUsize::new(0);

fn workers() -> &'static [WorkerSlot] {
    &WORKERS[..NR_WORKERS.load(Ordering::Acquire).min(MAX_WORKERS)]
}

fn notify_workers() {
    WORK_GENERATION.fetch_add(1, Ordering::Release);
    crate::wait::wake_all();
}

/// Wake the manager when work is queued and every worker is occupied.
fn kick_manager_if_starved() {
    if (QUEUED.load(Ordering::Acquire) != 0 || IRQ_QUEUED.load(Ordering::Acquire) != 0)
        && IDLE_WORKERS.load(Ordering::Acquire) == 0
    {
        crate::wait::wake_all();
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
    crate::task_runtime::spawn(name, Box::new(move || workqueue_worker(index)))
        .map_err(|_| WorkqueueError::WorkerUnavailable)?;
    NR_WORKERS.store(index + 1, Ordering::Release);
    Ok(())
}

/// Start the persistent worker pool from blockable task context.
/// This is idempotent and must complete before queued work can run.
pub fn init_workqueue_executor() -> Result<(), WorkqueueError> {
    if !crate::task_runtime::can_block_current() {
        return Err(WorkqueueError::ContextCannotBlock);
    }

    loop {
        match WORKER_STATE.load(Ordering::Acquire) {
            WORKER_READY => return Ok(()),
            WORKER_STARTING => {
                let ready = || WORKER_STATE.load(Ordering::Acquire) != WORKER_STARTING;
                if !crate::wait::wait_until_ready(None, &ready) {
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
                    crate::task_runtime::spawn(name, Box::new(workqueue_manager))
                        .map_err(|_| WorkqueueError::WorkerUnavailable)?;
                    Ok(())
                })();
                if let Err(error) = started {
                    // Workers already spawned stay parked until a later
                    // initializer publishes READY.
                    WORKER_STATE.store(WORKER_UNINITIALIZED, Ordering::Release);
                    crate::wait::wake_all();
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

/// Queue an already-claimed `irq_work` item for task-context execution by the
/// persistent shared worker pool. This path is allocation-free and never
/// starts or grows the pool, so it is safe for hard-IRQ producers.
///
/// The caller must have atomically claimed the item's PENDING and BUSY flags,
/// initialized its callback, and retain its storage until the callback clears
/// BUSY. A false return means the item was not enqueued; the caller is
/// responsible for clearing its claimed flags.
///
/// # Safety
/// `work` must point to a live `IrqWork` whose node is not queued or running,
/// and whose callback and storage remain valid until dispatch completes.
pub unsafe fn queue_irq_work(work: *mut IrqWork) -> bool {
    // SAFETY: `work` is non-null and points to a live `IrqWork`.
    if work.is_null() || unsafe { (*work).func }.is_none() {
        return false;
    }
    // SAFETY: `work` points to a live `IrqWork`. `node.flags.counter` is an aligned `u32` compatible with `AtomicU32`.
    let flags = unsafe {
        &*ptr::addr_of_mut!((*work).node.flags.counter).cast::<core::sync::atomic::AtomicU32>()
    };
    let claimed = crate::irq_work::IRQ_WORK_PENDING | crate::irq_work::IRQ_WORK_BUSY;
    if flags.load(Ordering::Acquire) & claimed != claimed {
        return false;
    }

    {
        let mut queue = WORK_QUEUE.lock();
        // SAFETY: `work` is live, claimed, and `queue` lock is held.
        unsafe { queue.push_irq(work) };
        IRQ_QUEUED.fetch_add(1, Ordering::AcqRel);
    }
    notify_workers();
    kick_manager_if_starved();
    true
}

fn running_anywhere(work: *mut WorkItem) -> bool {
    workers()
        .iter()
        .any(|slot| slot.current.load(Ordering::Acquire) == work)
}

fn has_runnable_work() -> bool {
    let queue = WORK_QUEUE.lock();
    !queue.irq_head.is_null() || queue.runnable().is_some()
}

fn take_work(index: usize) -> *mut WorkItem {
    let taken = {
        let mut queue = WORK_QUEUE.lock();
        let Some(work) = queue.pop() else {
            return ptr::null_mut();
        };
        QUEUED.fetch_sub(1, Ordering::AcqRel);
        WORKERS[index].current.store(work, Ordering::Release);
        work
    };
    kick_manager_if_starved();
    taken
}

fn take_irq_work() -> *mut IrqWork {
    let work = {
        let mut queue = WORK_QUEUE.lock();
        // SAFETY: `queue` lock is held, satisfying `pop_irq` preconditions.
        let work = unsafe { queue.pop_irq() };
        if !work.is_null() {
            IRQ_QUEUED.fetch_sub(1, Ordering::AcqRel);
        }
        work
    };
    if !work.is_null() {
        kick_manager_if_starved();
    }
    work
}

fn finish_work(index: usize, work: *mut WorkItem) {
    {
        let _queue = WORK_QUEUE.lock();
        let slot = &WORKERS[index];
        let active = slot.current.swap(ptr::null_mut(), Ordering::AcqRel);
        assert_eq!(active, work, "work callback completed without ownership");
    }
    crate::wait::wake_all();
    if QUEUED.load(Ordering::Acquire) != 0 {
        notify_workers();
    }
}

/// # Safety
/// The caller keeps the item live across the check, even if its callback returns.
unsafe fn work_busy(work: *mut WorkItem) -> bool {
    let queue = WORK_QUEUE.lock();
    // SAFETY: The caller retains the item and the queue lock protects its link.
    queue.tail == work || !unsafe { (*work).next }.is_null() || running_anywhere(work)
}

fn workqueue_worker(index: usize) {
    let ready = || WORKER_STATE.load(Ordering::Acquire) == WORKER_READY;
    assert!(
        crate::wait::wait_until_ready(None, &ready),
        "workqueue worker could not wait for executor publication"
    );

    let mut irq_burst = 0;
    loop {
        let generation = WORK_GENERATION.load(Ordering::Acquire);

        if irq_burst < MAX_IRQ_WORK_BURST {
            let irq_work = take_irq_work();
            if !irq_work.is_null() {
                irq_burst += 1;
                // SAFETY: `irq_work` is a valid claimed IRQ work item popped from the queue.
                unsafe { crate::irq_work::run_irq_work(irq_work) };
                continue;
            }
        }

        let work = take_work(index);
        if !work.is_null() {
            irq_burst = 0;
            // SAFETY: `work` is a valid `WorkItem` popped from the queue.
            let callback =
                unsafe { (*work).function }.expect("queued work item has no initialized callback");
            // SAFETY: `callback` is a valid work function and `work` points to the active `WorkItem`.
            unsafe { callback(work) };
            finish_work(index, work);
            continue;
        }

        // If no ordinary work could run, continue draining IRQ work even
        // after the fairness burst limit.
        let irq_work = take_irq_work();
        if !irq_work.is_null() {
            irq_burst = 1;
            // SAFETY: `irq_work` is a valid claimed IRQ work item popped from the queue.
            unsafe { crate::irq_work::run_irq_work(irq_work) };
            continue;
        }

        IDLE_WORKERS.fetch_add(1, Ordering::AcqRel);
        let changed = || WORK_GENERATION.load(Ordering::Acquire) != generation;
        assert!(
            crate::wait::wait_until_ready(None, &changed),
            "workqueue worker lost its waitable task context"
        );
        IDLE_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Grow the pool when runnable work has waited `STARVATION_GRACE_NS` with no
/// idle worker: every worker is busy or blocked, possibly on that very work.
fn workqueue_manager() {
    assert!(
        crate::task_runtime::can_block_current(),
        "workqueue manager has no blockable task context"
    );
    let ready = || WORKER_STATE.load(Ordering::Acquire) == WORKER_READY;
    assert!(
        crate::wait::wait_until_ready(None, &ready),
        "workqueue manager could not wait for executor publication"
    );
    let starved = || {
        (QUEUED.load(Ordering::Acquire) != 0 || IRQ_QUEUED.load(Ordering::Acquire) != 0)
            && IDLE_WORKERS.load(Ordering::Acquire) == 0
            && NR_WORKERS.load(Ordering::Acquire) < MAX_WORKERS
    };
    loop {
        // Starvation is transient: a worker may take the queued item between
        // the wait provider's predicate check and this final recheck.
        if !crate::wait::wait_until_ready(None, &starved) {
            continue;
        }
        let never_ready = || false;
        let _ = crate::wait::wait_timeout_until(Some(STARVATION_GRACE_NS), &never_ready);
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
                let _ = crate::wait::wait_timeout_until(
                    Some(crate::clock::NANOS_PER_SECOND),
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
        if crate::wait::wait_timeout_until(Some(10 * crate::clock::NANOS_PER_SECOND), &finished) {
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

#[cfg(test)]
mod tests {
    use core::sync::atomic::AtomicU32;

    use super::*;
    use crate::task_runtime::test_serial_runtime;

    static IRQ_CALLBACK_CALLED: AtomicU32 = AtomicU32::new(0);
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        test_serial_runtime()
    }

    /// The host fixture rejects task creation; the tests drive worker slots by hand.
    fn claim_test_slots() {
        NR_WORKERS.fetch_max(2, Ordering::AcqRel);
    }

    fn new_work() -> Box<WorkItem> {
        Box::new(WorkItem::new(test_callback))
    }

    fn test_callback(_work: *mut WorkItem) {}

    /// # Safety
    /// Valid C-ABI callback for unit tests.
    unsafe extern "C" fn test_irq_callback(work: *mut IrqWork) {
        if IRQ_CALLBACK_CALLED.fetch_add(1, Ordering::SeqCst) == 0 {
            // A timeline member can finish as soon as the chain rearms it.
            // Model its callback taking back the embedded slot for the next edge.
            crate::irq_work::init_irq_work(work, test_irq_callback);
            crate::irq_work::irq_work_queue(work);
        }
    }

    #[test]
    fn irq_work_is_queued_without_inline_execution_and_retired_by_worker() {
        let _serial = serial();
        IRQ_CALLBACK_CALLED.store(0, Ordering::SeqCst);
        // SAFETY: Zeroing `IrqWork` produces a valid initial bit pattern before `init_irq_work`.
        let mut work = alloc::boxed::Box::new(unsafe { core::mem::zeroed::<IrqWork>() });
        crate::irq_work::init_irq_work(&mut *work, test_irq_callback);

        assert!(crate::irq_work::irq_work_queue(&mut *work));
        assert_eq!(IRQ_CALLBACK_CALLED.load(Ordering::SeqCst), 0);
        assert_eq!(IRQ_QUEUED.load(Ordering::Acquire), 1);
        assert!(!crate::irq_work::irq_work_queue(&mut *work));
        assert_eq!(IRQ_QUEUED.load(Ordering::Acquire), 1);

        let queued = take_irq_work();
        assert_eq!(queued, &mut *work as *mut IrqWork);
        assert_eq!(IRQ_QUEUED.load(Ordering::Acquire), 0);
        assert_eq!(IRQ_CALLBACK_CALLED.load(Ordering::SeqCst), 0);
        // SAFETY: `queued` is a valid `IrqWork` pointer from `take_irq_work`.
        unsafe { crate::irq_work::run_irq_work(queued) };
        assert_eq!(IRQ_CALLBACK_CALLED.load(Ordering::SeqCst), 1);
        assert_eq!(IRQ_QUEUED.load(Ordering::Acquire), 1);
        let pending = work.node.flags.counter.load(Ordering::Acquire);
        let next = take_irq_work();
        assert_eq!(next, queued);
        // SAFETY: The fixture retains both invocations until they finish.
        unsafe { crate::irq_work::run_irq_work(next) };
        assert_eq!(IRQ_CALLBACK_CALLED.load(Ordering::Acquire), 2);
        assert_ne!(
            pending & crate::irq_work::IRQ_WORK_PENDING as i32,
            0,
            "finishing the first callback cleared the next pending invocation"
        );
    }

    #[test]
    fn pending_items_coalesce_without_serializing_distinct_work() {
        let _serial = serial();
        claim_test_slots();
        let mut first = new_work();
        let mut second = new_work();
        let (first, second) = (&mut *first as *mut WorkItem, &mut *second as *mut WorkItem);
        // SAFETY: `first` and `second` are live valid `WorkItem`s.
        unsafe {
            assert!(queue_work(first));
            assert!(!queue_work(first));
            assert!(queue_work(second));
            assert!(!queue_work(first));
        }
        assert_eq!(take_work(0), first);
        assert_eq!(take_work(1), second);
        finish_work(0, first);
        finish_work(1, second);
    }

    #[test]
    fn requeued_running_item_waits_for_its_running_instance() {
        let _serial = serial();
        claim_test_slots();
        let mut work = new_work();
        let work = &mut *work as *mut WorkItem;
        // SAFETY: `work` is a live valid `WorkItem`.
        unsafe { assert!(queue_work(work)) };
        assert_eq!(take_work(0), work);

        // SAFETY: `work` is a live valid `WorkItem`.
        unsafe { assert!(queue_work(work)) };
        assert!(
            take_work(1).is_null(),
            "work item ran on two workers at once"
        );
        let mut other = new_work();
        let other = &mut *other as *mut WorkItem;
        // SAFETY: The box stays alive while the second worker runs the item.
        unsafe { assert!(queue_work(other)) };
        assert_eq!(take_work(1), other);
        finish_work(1, other);
        finish_work(0, work);
        assert_eq!(take_work(1), work);
        finish_work(1, work);
        // SAFETY: The owning box remains live until the end of the test.
        assert!(!unsafe { work_busy(work) });
    }
}
