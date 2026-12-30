use alloc::{borrow::Cow, boxed::Box, collections::VecDeque, format, sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    task::Waker,
};

use ax_memory_addr::PAGE_SIZE_4K;
use ax_std::os::arceos::task::{
    executor::wake_waker_sync,
    sync::{
        WaitQueue, WaitQueueRegistration, WaitQueueWakeOutcome, WaitQueueWakeToken,
        wait_until_registered,
    },
};
use axpoll::{IoEvents, PollRegistration, PollSource, Pollable, RegistrationMode};
use linux_raw_sys::{
    general::{O_RDONLY, O_RDWR, O_WRONLY, PIPEFS_MAGIC, S_IFIFO},
    ioctl::FIONREAD,
};

use super::{File, FileLike, InodeKey, Kstat, StatfsIdentity};
use crate::{
    StarryError, StarryResult,
    file::{IoDst, IoSrc},
    mm::VmMutPtr,
    signal::{SignalInfo, Signo},
    sync::Mutex,
    task::{current_user_task, send_signal_to_process},
};

mod named;

const RING_BUFFER_INIT_SIZE: usize = 65536; // 64 KiB

const RING_BUFFER_MAX_SIZE: usize = 1024 * 1024; // 1 MiB

const PIPE_BUF: usize = PAGE_SIZE_4K;

static NEXT_PIPE_INODE: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "qperf-metrics")]
static PIPE_READ_CALLS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_READ_WAITS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_READ_BYTES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WRITE_CALLS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WRITE_WAITS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WRITE_BYTES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WRITE_READER_WAKES_BEFORE_WAIT: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WRITE_READER_WAKES_FINAL: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WRITE_WRITER_WAKES_FINAL: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WAIT_REGISTRATIONS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WAIT_REGISTRATION_RACES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WAKE_CALLS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WAKE_SHARED_MATCHES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WAKE_NO_EXCLUSIVE_MATCH: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WAKE_DIRECT_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WAKE_DIRECT_DELIVERED: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WAKE_DIRECT_RETRY: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WAKE_DIRECT_STALE: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_WAKE_POLL_DELIVERED: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_STATE_LOCK_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qperf-metrics")]
static PIPE_STATE_LOCK_CONTENDED: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "qperf-metrics")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PipeQperfMetricsSnapshot {
    pub(crate) read_calls: u64,
    pub(crate) read_waits: u64,
    pub(crate) read_bytes: u64,
    pub(crate) write_calls: u64,
    pub(crate) write_waits: u64,
    pub(crate) write_bytes: u64,
    pub(crate) write_reader_wakes_before_wait: u64,
    pub(crate) write_reader_wakes_final: u64,
    pub(crate) write_writer_wakes_final: u64,
    pub(crate) wait_registrations: u64,
    pub(crate) wait_registration_races: u64,
    pub(crate) wake_calls: u64,
    pub(crate) wake_shared_matches: u64,
    pub(crate) wake_no_exclusive_match: u64,
    pub(crate) wake_direct_attempts: u64,
    pub(crate) wake_direct_delivered: u64,
    pub(crate) wake_direct_retry: u64,
    pub(crate) wake_direct_stale: u64,
    pub(crate) wake_poll_delivered: u64,
    pub(crate) state_lock_attempts: u64,
    pub(crate) state_lock_contended: u64,
}

#[cfg(feature = "qperf-metrics")]
pub(crate) fn qperf_metrics_snapshot() -> PipeQperfMetricsSnapshot {
    PipeQperfMetricsSnapshot {
        read_calls: PIPE_READ_CALLS.load(Ordering::Relaxed),
        read_waits: PIPE_READ_WAITS.load(Ordering::Relaxed),
        read_bytes: PIPE_READ_BYTES.load(Ordering::Relaxed),
        write_calls: PIPE_WRITE_CALLS.load(Ordering::Relaxed),
        write_waits: PIPE_WRITE_WAITS.load(Ordering::Relaxed),
        write_bytes: PIPE_WRITE_BYTES.load(Ordering::Relaxed),
        write_reader_wakes_before_wait: PIPE_WRITE_READER_WAKES_BEFORE_WAIT.load(Ordering::Relaxed),
        write_reader_wakes_final: PIPE_WRITE_READER_WAKES_FINAL.load(Ordering::Relaxed),
        write_writer_wakes_final: PIPE_WRITE_WRITER_WAKES_FINAL.load(Ordering::Relaxed),
        wait_registrations: PIPE_WAIT_REGISTRATIONS.load(Ordering::Relaxed),
        wait_registration_races: PIPE_WAIT_REGISTRATION_RACES.load(Ordering::Relaxed),
        wake_calls: PIPE_WAKE_CALLS.load(Ordering::Relaxed),
        wake_shared_matches: PIPE_WAKE_SHARED_MATCHES.load(Ordering::Relaxed),
        wake_no_exclusive_match: PIPE_WAKE_NO_EXCLUSIVE_MATCH.load(Ordering::Relaxed),
        wake_direct_attempts: PIPE_WAKE_DIRECT_ATTEMPTS.load(Ordering::Relaxed),
        wake_direct_delivered: PIPE_WAKE_DIRECT_DELIVERED.load(Ordering::Relaxed),
        wake_direct_retry: PIPE_WAKE_DIRECT_RETRY.load(Ordering::Relaxed),
        wake_direct_stale: PIPE_WAKE_DIRECT_STALE.load(Ordering::Relaxed),
        wake_poll_delivered: PIPE_WAKE_POLL_DELIVERED.load(Ordering::Relaxed),
        state_lock_attempts: PIPE_STATE_LOCK_ATTEMPTS.load(Ordering::Relaxed),
        state_lock_contended: PIPE_STATE_LOCK_CONTENDED.load(Ordering::Relaxed),
    }
}

fn wake_pipe_waiter_sync(waiters: &PipeWaitSet, ready: IoEvents) {
    waiters.wake(ready, true);
}

fn wake_pipe_waiter(waiters: &PipeWaitSet, ready: IoEvents) {
    waiters.wake(ready, false);
}

fn wake_pipe_waiters_all(waiters: &PipeWaitSet, ready: IoEvents) {
    waiters.wake_all(ready);
}

struct PipeWaitSet {
    // Linux wait_queue_head::lock becomes an rtmutex-backed spinlock under
    // PREEMPT_RT. Pipe wait-set callers are task-only, and callbacks run after
    // this guard is released, so use the same schedulable PI lock semantics.
    state: Arc<Mutex<PipeWaitState>>,
}

struct PipeWaitState {
    waiters: VecDeque<PipeWaiter>,
    next_id: u64,
    notification_generation: u64,
    closed: bool,
}

struct PipeWaiter {
    id: u64,
    target: PipeWaitTarget,
}

enum PipeWaitTarget {
    Direct(WaitQueueWakeToken),
    Poll {
        waker: Waker,
        interests: IoEvents,
        mode: RegistrationMode,
        notified: Arc<AtomicBool>,
    },
}

struct PipeWaitRegistration {
    state: Arc<Mutex<PipeWaitState>>,
    id: u64,
    notified: Option<Arc<AtomicBool>>,
}

struct PipeWakeSelection {
    shared: VecDeque<PipeWaiter>,
    exclusive: Option<PipeWaiter>,
}

impl PipeWaitSet {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(PipeWaitState {
                waiters: VecDeque::new(),
                next_id: 0,
                notification_generation: 0,
                closed: false,
            })),
        }
    }

    fn wait_until(&self, condition: impl Fn() -> bool) -> bool {
        let _selected = wait_until_registered(
            condition,
            || self.state.lock(),
            |state, token| {
                #[cfg(feature = "qperf-metrics")]
                PIPE_WAIT_REGISTRATIONS.fetch_add(1, Ordering::Relaxed);
                if state.closed {
                    #[cfg(feature = "qperf-metrics")]
                    PIPE_WAIT_REGISTRATION_RACES.fetch_add(1, Ordering::Relaxed);
                    WaitQueueRegistration::Retry(None)
                } else {
                    let registration =
                        self.register_target_locked(state, PipeWaitTarget::Direct(token));
                    WaitQueueRegistration::Armed(Some(registration))
                }
            },
        );
        // Linux sets wake_next_reader/writer after every return from
        // wait_event_interruptible_exclusive(). This includes a condition that
        // becomes true after the caller observed WouldBlock but before the
        // waiter consumes a wake quota.
        true
    }

    fn register_target(&self, target: PipeWaitTarget) -> Option<PipeWaitRegistration> {
        let mut state = self.state.lock();
        if state.closed {
            return None;
        }
        Some(self.register_target_locked(&mut state, target))
    }

    fn register_target_locked(
        &self,
        state: &mut PipeWaitState,
        target: PipeWaitTarget,
    ) -> PipeWaitRegistration {
        let id = state.next_id;
        state.next_id = state
            .next_id
            .checked_add(1)
            .expect("pipe waiter registration ID space exhausted");
        let notified = target.notified();
        let waiter = PipeWaiter { id, target };
        if waiter.target.mode() == RegistrationMode::Shared {
            // Linux add_wait_queue() inserts non-exclusive poll entries at the
            // head. Direct and EPOLLEXCLUSIVE waiters stay FIFO at the tail.
            state.waiters.push_front(waiter);
        } else {
            state.waiters.push_back(waiter);
        }
        PipeWaitRegistration {
            state: Arc::clone(&self.state),
            id,
            notified,
        }
    }

    fn wake(&self, ready: IoEvents, sync: bool) {
        #[cfg(feature = "qperf-metrics")]
        PIPE_WAKE_CALLS.fetch_add(1, Ordering::Relaxed);
        let (boundary, selected) = {
            let mut state = self.state.lock();
            state.notification_generation = state
                .notification_generation
                .checked_add(1)
                .expect("pipe notification generation exhausted");
            let boundary = state.next_id;
            let mut selected = PipeWakeSelection {
                shared: VecDeque::new(),
                exclusive: None,
            };
            let mut index = 0;
            while index < state.waiters.len() {
                let waiter = &state.waiters[index];
                if waiter.id >= boundary || !waiter.target.matches(ready) {
                    index += 1;
                    continue;
                }
                let mode = waiter.target.mode();
                if mode == RegistrationMode::Exclusive && selected.exclusive.is_some() {
                    index += 1;
                    continue;
                }
                let waiter = state
                    .waiters
                    .remove(index)
                    .expect("located pipe waiter must remain present under its lock");
                waiter.target.mark_selected();
                match mode {
                    RegistrationMode::Shared => selected.shared.push_back(waiter),
                    RegistrationMode::Exclusive => selected.exclusive = Some(waiter),
                }
            }
            (boundary, selected)
        };
        #[cfg(feature = "qperf-metrics")]
        PIPE_WAKE_SHARED_MATCHES.fetch_add(selected.shared.len() as u64, Ordering::Relaxed);

        // Readiness was published before selection. Invoke callbacks after
        // dropping the waitqueue lock so re-entrant poll paths cannot deadlock.
        for waiter in selected.shared {
            waiter.target.wake_poll(sync);
        }

        let mut selected_exclusive = selected.exclusive;
        let mut after_id = None;
        loop {
            let waiter = selected_exclusive
                .take()
                .or_else(|| self.take_next_exclusive(ready, boundary, after_id));
            let Some(waiter) = waiter else {
                #[cfg(feature = "qperf-metrics")]
                PIPE_WAKE_NO_EXCLUSIVE_MATCH.fetch_add(1, Ordering::Relaxed);
                return;
            };
            after_id = Some(waiter.id);
            match &waiter.target {
                PipeWaitTarget::Direct(token) => {
                    #[cfg(feature = "qperf-metrics")]
                    PIPE_WAKE_DIRECT_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
                    let outcome = if sync {
                        token.notify_sync()
                    } else {
                        token.notify()
                    };
                    match outcome {
                        WaitQueueWakeOutcome::Delivered => {
                            #[cfg(feature = "qperf-metrics")]
                            PIPE_WAKE_DIRECT_DELIVERED.fetch_add(1, Ordering::Relaxed);
                            return;
                        }
                        WaitQueueWakeOutcome::Retry => {
                            #[cfg(feature = "qperf-metrics")]
                            PIPE_WAKE_DIRECT_RETRY.fetch_add(1, Ordering::Relaxed);
                            self.reinsert_if_active(waiter);
                        }
                        WaitQueueWakeOutcome::Stale => {
                            #[cfg(feature = "qperf-metrics")]
                            PIPE_WAKE_DIRECT_STALE.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                PipeWaitTarget::Poll { waker, .. } => {
                    #[cfg(feature = "qperf-metrics")]
                    PIPE_WAKE_POLL_DELIVERED.fetch_add(1, Ordering::Relaxed);
                    if sync {
                        wake_waker_sync(waker.clone());
                    } else {
                        waker.wake_by_ref();
                    }
                    return;
                }
            }
        }
    }

    fn take_next_exclusive(
        &self,
        ready: IoEvents,
        boundary: u64,
        after_id: Option<u64>,
    ) -> Option<PipeWaiter> {
        let mut state = self.state.lock();
        let index = state.waiters.iter().position(|waiter| {
            waiter.id < boundary
                && after_id.is_none_or(|after_id| waiter.id > after_id)
                && waiter.target.mode() == RegistrationMode::Exclusive
                && waiter.target.matches(ready)
        })?;
        let waiter = state
            .waiters
            .remove(index)
            .expect("located pipe waiter must remain present under its lock");
        waiter.target.mark_selected();
        Some(waiter)
    }

    fn reinsert_if_active(&self, waiter: PipeWaiter) {
        let mut state = self.state.lock();
        if state.closed || !waiter.target.is_active() {
            return;
        }
        let index = state
            .waiters
            .iter()
            .position(|queued| {
                queued.target.mode() == RegistrationMode::Exclusive && queued.id > waiter.id
            })
            .unwrap_or(state.waiters.len());
        state.waiters.insert(index, waiter);
    }

    fn wake_all(&self, ready: IoEvents) {
        let waiters = {
            let mut state = self.state.lock();
            state.notification_generation = state
                .notification_generation
                .checked_add(1)
                .expect("pipe notification generation exhausted");
            let boundary = state.next_id;
            let mut selected = VecDeque::new();
            let mut retained = VecDeque::new();
            while let Some(waiter) = state.waiters.pop_front() {
                if waiter.id < boundary && waiter.target.matches(ready) {
                    waiter.target.mark_selected();
                    selected.push_back(waiter);
                } else {
                    retained.push_back(waiter);
                }
            }
            state.waiters = retained;
            selected
        };
        for waiter in waiters {
            match waiter.target {
                PipeWaitTarget::Direct(token) => {
                    let _ = token.notify();
                }
                PipeWaitTarget::Poll { waker, .. } => waker.wake(),
            }
        }
    }
}

impl PipeWaitTarget {
    fn mode(&self) -> RegistrationMode {
        match self {
            Self::Direct(_) => RegistrationMode::Exclusive,
            Self::Poll { mode, .. } => *mode,
        }
    }

    fn matches(&self, ready: IoEvents) -> bool {
        match self {
            Self::Direct(_) => true,
            Self::Poll { interests, .. } => interests.intersects(ready),
        }
    }

    fn notified(&self) -> Option<Arc<AtomicBool>> {
        match self {
            Self::Direct(_) => None,
            Self::Poll { notified, .. } => Some(Arc::clone(notified)),
        }
    }

    fn wake_poll(self, sync: bool) {
        let Self::Poll { waker, .. } = self else {
            unreachable!("shared pipe waiters are always poll registrations");
        };
        if sync {
            wake_waker_sync(waker);
        } else {
            waker.wake();
        }
    }

    fn mark_selected(&self) {
        if let Self::Poll { notified, .. } = self {
            notified.store(true, Ordering::Release);
        }
    }

    fn is_active(&self) -> bool {
        match self {
            Self::Direct(token) => token.is_active(),
            Self::Poll { .. } => false,
        }
    }
}

impl PollRegistration for PipeWaitRegistration {
    fn was_notified(&self) -> bool {
        self.notified
            .as_ref()
            .is_some_and(|notified| notified.load(Ordering::Acquire))
    }
}

impl Drop for PipeWaitRegistration {
    fn drop(&mut self) {
        let mut state = self.state.lock();
        if let Some(index) = state.waiters.iter().position(|waiter| waiter.id == self.id) {
            state.waiters.remove(index);
        }
    }
}

impl PollSource for PipeWaitSet {
    unsafe fn register(
        &self,
        waker: &Waker,
        interests: IoEvents,
        mode: RegistrationMode,
    ) -> Option<Box<dyn PollRegistration>> {
        let notified = Arc::new(AtomicBool::new(false));
        self.register_target(PipeWaitTarget::Poll {
            waker: waker.clone(),
            interests,
            mode,
            notified,
        })
        .map(|registration| Box::new(registration) as Box<dyn PollRegistration>)
    }
}

impl Drop for PipeWaitSet {
    fn drop(&mut self) {
        let waiters = {
            let mut state = self.state.lock();
            state.closed = true;
            state.notification_generation = state
                .notification_generation
                .checked_add(1)
                .expect("pipe notification generation exhausted");
            let waiters = core::mem::take(&mut state.waiters);
            for waiter in &waiters {
                waiter.target.mark_selected();
            }
            waiters
        };
        for waiter in waiters {
            match waiter.target {
                PipeWaitTarget::Direct(token) => {
                    let _ = token.notify();
                }
                PipeWaitTarget::Poll { waker, .. } => {
                    waker.wake();
                }
            }
        }
    }
}

struct AnonymousPipeInode {
    ino: u64,
    uid: u32,
    gid: u32,
    mode: u32,
}

struct Shared {
    anonymous_inode: Option<AnonymousPipeInode>,
    state: Mutex<PipeState>,
    // One coherent Linux-style READ_ONCE view of data, capacity, and peers.
    readiness: AtomicU64,
    wait_rx: PipeWaitSet,
    wait_tx: PipeWaitSet,
    poll_usage: AtomicBool,
    open_wait: WaitQueue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PipeReadiness(u64);

struct PipeState {
    capacity: usize,
    bytes: usize,
    // Reuse unshared pages without allocating on the steady-state path.
    free: Vec<Arc<[u8]>>,
    buffers: VecDeque<PipeBuffer>,
    readers: usize,
    writers: usize,
    reader_generation: u64,
    writer_generation: u64,
}

struct PipeBuffer {
    page: Arc<[u8]>,
    offset: usize,
    length: usize,
}

impl PipeBuffer {
    fn allocate() -> StarryResult<Arc<[u8]>> {
        let page = Arc::<[u8; PIPE_BUF]>::try_new_zeroed().map_err(|_| StarryError::NoMemory)?;
        // SAFETY: the entire allocation is zeroed, a valid byte array.
        Ok(unsafe { page.assume_init() })
    }

    fn data(&self) -> &[u8] {
        &self.page[self.offset..self.offset + self.length]
    }

    fn can_merge(&self, bytes: usize) -> bool {
        self.offset
            .checked_add(self.length)
            .and_then(|end| end.checked_add(bytes))
            .is_some_and(|end| end <= PIPE_BUF)
    }

    fn consume(&mut self, bytes: usize) {
        debug_assert!(bytes <= self.length);
        self.offset = self
            .offset
            .checked_add(bytes)
            .expect("pipe buffer offset overflowed its page slot");
        self.length -= bytes;
    }
}

enum PipeWriteWakePhase {
    BeforeWait,
    Final,
}

fn pipe_write_reader_wake_due(
    was_empty: bool,
    poll_usage: bool,
    phase: PipeWriteWakePhase,
) -> bool {
    match phase {
        PipeWriteWakePhase::BeforeWait => was_empty,
        PipeWriteWakePhase::Final => was_empty || poll_usage,
    }
}

impl Shared {
    fn new(state: PipeState, anonymous_inode: Option<AnonymousPipeInode>) -> Self {
        let readiness = state.readiness();
        Self {
            anonymous_inode,
            state: Mutex::new(state),
            readiness: AtomicU64::new(readiness.0),
            wait_rx: PipeWaitSet::new(),
            wait_tx: PipeWaitSet::new(),
            poll_usage: AtomicBool::new(false),
            open_wait: WaitQueue::new(),
        }
    }

    fn readiness(&self) -> PipeReadiness {
        // State transitions publish before advancing the wait-set generation.
        // The generation recheck closes the predicate-to-registration window;
        // this Acquire makes the winning publication visible to the predicate.
        PipeReadiness(self.readiness.load(Ordering::Acquire))
    }

    fn update_state<R>(&self, update: impl FnOnce(&mut PipeState) -> R) -> R {
        #[cfg(feature = "qperf-metrics")]
        PIPE_STATE_LOCK_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "qperf-metrics")]
        let mut state = self.state.try_lock().unwrap_or_else(|| {
            PIPE_STATE_LOCK_CONTENDED.fetch_add(1, Ordering::Relaxed);
            self.state.lock()
        });
        #[cfg(not(feature = "qperf-metrics"))]
        let mut state = self.state.lock();
        let result = update(&mut state);
        // Every PipeState mutation goes through this boundary. Publish while
        // still holding the state lock, before the caller can notify either
        // wait set, so poll and blocking predicates observe one coherent mask.
        self.readiness.store(state.readiness().0, Ordering::Release);
        result
    }
}

impl PipeReadiness {
    const DATA_AVAILABLE: u64 = 1 << 0;
    const SPACE_AVAILABLE: u64 = 1 << 1;
    const HAS_READERS: u64 = 1 << 2;
    const HAS_WRITERS: u64 = 1 << 3;

    fn read_wait_ready(self) -> bool {
        self.contains(Self::DATA_AVAILABLE) || !self.contains(Self::HAS_WRITERS)
    }

    fn write_wait_ready(self) -> bool {
        self.contains(Self::SPACE_AVAILABLE) || !self.contains(Self::HAS_READERS)
    }

    fn poll_events(self, read_side: bool) -> IoEvents {
        let mut events = IoEvents::empty();
        if read_side {
            events.set(
                IoEvents::IN | IoEvents::RDNORM,
                self.contains(Self::DATA_AVAILABLE),
            );
            events.set(IoEvents::HUP, !self.contains(Self::HAS_WRITERS));
        } else {
            events.set(IoEvents::ERR, !self.contains(Self::HAS_READERS));
            events.set(
                IoEvents::OUT | IoEvents::WRNORM,
                self.contains(Self::SPACE_AVAILABLE),
            );
        }
        events
    }

    fn contains(self, state: u64) -> bool {
        self.0 & state != 0
    }
}

impl PipeState {
    fn try_empty() -> Result<Self, alloc::collections::TryReserveError> {
        let slots = RING_BUFFER_INIT_SIZE / PIPE_BUF;
        let mut buffers = VecDeque::new();
        buffers.try_reserve_exact(slots)?;
        let mut free = Vec::new();
        free.try_reserve_exact(slots)?;
        Ok(Self {
            capacity: RING_BUFFER_INIT_SIZE,
            bytes: 0,
            free,
            buffers,
            readers: 0,
            writers: 0,
            reader_generation: 0,
            writer_generation: 0,
        })
    }

    fn add_endpoint(&mut self, access: PipeAccess) {
        if access.reads() {
            self.readers += 1;
            self.reader_generation = self.reader_generation.wrapping_add(1);
        }
        if access.writes() {
            self.writers += 1;
            self.writer_generation = self.writer_generation.wrapping_add(1);
        }
    }

    #[cfg(all(test, axtest))]
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            bytes: 0,
            free: Vec::with_capacity(capacity / PIPE_BUF),
            buffers: VecDeque::new(),
            readers: 1,
            writers: 1,
            reader_generation: 1,
            writer_generation: 1,
        }
    }

    fn has_free_buffer(&self) -> bool {
        self.buffers.len() < self.capacity / PIPE_BUF
    }

    fn can_merge(&self, bytes: usize) -> bool {
        self.buffers
            .back()
            .is_some_and(|buffer| buffer.can_merge(bytes))
    }

    fn readiness(&self) -> PipeReadiness {
        let mut readiness = 0;
        if !self.buffers.is_empty() {
            readiness |= PipeReadiness::DATA_AVAILABLE;
        }
        if self.has_free_buffer() {
            readiness |= PipeReadiness::SPACE_AVAILABLE;
        }
        if self.readers != 0 {
            readiness |= PipeReadiness::HAS_READERS;
        }
        if self.writers != 0 {
            readiness |= PipeReadiness::HAS_WRITERS;
        }
        PipeReadiness(readiness)
    }

    fn merge_from(&mut self, src: &mut IoSrc, bytes: usize) -> StarryResult<usize> {
        debug_assert!(self.can_merge(bytes));
        let tail = self.buffers.back_mut().expect("merge requires a tail");
        let end = tail.offset + tail.length;
        // A partially spliced page can still be in a TCP retransmit queue
        // or UDP cork. Preserve the original immutable range in that case.
        if Arc::get_mut(&mut tail.page).is_none() {
            let mut page = PipeBuffer::allocate()?;
            Arc::get_mut(&mut page).unwrap()[tail.offset..end].copy_from_slice(tail.data());
            tail.page = page;
        }
        let page = Arc::get_mut(&mut tail.page).unwrap();
        let copied = src.read(&mut page[end..end + bytes])?;
        tail.length += copied;
        self.bytes += copied;
        Ok(copied)
    }

    fn append_from(&mut self, src: &mut IoSrc) -> StarryResult<usize> {
        debug_assert!(self.has_free_buffer());
        let limit = src.remaining().min(PIPE_BUF);
        let mut page = match self.free.pop() {
            Some(page) => page,
            None => PipeBuffer::allocate()?,
        };
        let copied = src.read(&mut Arc::get_mut(&mut page).unwrap()[..limit])?;
        if copied > 0 {
            self.buffers.push_back(PipeBuffer {
                page,
                offset: 0,
                length: copied,
            });
            self.bytes += copied;
        }
        Ok(copied)
    }

    fn consume(&mut self, mut bytes: usize) {
        self.bytes -= bytes;
        while bytes > 0 {
            let front = self
                .buffers
                .front_mut()
                .expect("pipe bytes require a pipe buffer");
            let consumed = bytes.min(front.length);
            front.consume(consumed);
            bytes -= consumed;
            if front.length == 0 {
                let mut page = self.buffers.pop_front().unwrap().page;
                if Arc::get_mut(&mut page).is_some() {
                    self.free.push(page);
                }
            }
        }
    }

    #[cfg(all(test, axtest))]
    fn poll_events(&self, read_side: bool) -> IoEvents {
        self.readiness().poll_events(read_side)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PipeAccess {
    Read,
    Write,
    ReadWrite,
}

impl PipeAccess {
    const fn reads(self) -> bool {
        !matches!(self, Self::Write)
    }

    const fn writes(self) -> bool {
        !matches!(self, Self::Read)
    }
}

pub struct Pipe {
    access: PipeAccess,
    shared: Arc<Shared>,
    non_blocking: AtomicBool,
    append: AtomicBool,
    named: Option<Arc<File>>,
    // A nonblocking reader opened without a writer reports HUP only after
    // a writer has opened at least once.
    initial_writer_generation: Option<u64>,
}

/// An anonymous pipe reference which does not keep a reader or writer open.
pub(crate) struct AnonymousPipePath(Arc<Shared>);

impl AnonymousPipePath {
    pub(crate) fn reopen(&self, flags: u32) -> StarryResult<Pipe> {
        Pipe::open_channel(None, self.0.clone(), None, flags)
    }

    pub(crate) fn stat(&self) -> Kstat {
        anonymous_pipe_stat(&self.0)
    }

    pub(crate) fn path(&self) -> Cow<'static, str> {
        anonymous_pipe_path(&self.0)
    }
}

fn anonymous_pipe_stat(shared: &Shared) -> Kstat {
    let inode = shared
        .anonymous_inode
        .as_ref()
        .expect("anonymous pipe inode");
    Kstat {
        ino: inode.ino,
        mode: inode.mode,
        uid: inode.uid,
        gid: inode.gid,
        ..Default::default()
    }
}

fn anonymous_pipe_path(shared: &Shared) -> Cow<'static, str> {
    let inode = shared
        .anonymous_inode
        .as_ref()
        .expect("anonymous pipe inode");
    format!("pipe:[{}]", inode.ino).into()
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let (wake_writers, wake_readers) = self.shared.update_state(|state| {
            if self.is_read() {
                debug_assert!(state.readers > 0);
                state.readers -= 1;
            }
            if self.is_write() {
                debug_assert!(state.writers > 0);
                state.writers -= 1;
            }
            (
                self.is_read() && state.readers == 0,
                self.is_write() && state.writers == 0,
            )
        });
        // Both endpoint counts are published together before any notification.
        if wake_writers {
            wake_pipe_waiters_all(&self.shared.wait_tx, IoEvents::ERR | IoEvents::OUT);
        }
        if wake_readers {
            wake_pipe_waiters_all(&self.shared.wait_rx, IoEvents::HUP | IoEvents::IN);
        }
    }
}

impl Pipe {
    #[cfg(all(test, axtest))]
    pub fn new() -> (Pipe, Pipe) {
        Self::new_owned((0, 0)).expect("test pipe allocation failed")
    }

    pub(crate) fn new_owned((uid, gid): (u32, u32)) -> StarryResult<(Pipe, Pipe)> {
        // Linux create_pipe_files() reports ENFILE if get_pipe_inode()
        // cannot allocate the pipe. No descriptor has been installed yet.
        let mut state = PipeState::try_empty().map_err(|_| crate::Errno::ENFILE)?;
        state.add_endpoint(PipeAccess::ReadWrite);
        let inode = AnonymousPipeInode {
            ino: NEXT_PIPE_INODE.fetch_add(1, Ordering::Relaxed),
            uid,
            gid,
            mode: S_IFIFO | 0o600,
        };
        let shared = Arc::new(Shared::new(state, Some(inode)));
        let read_end = Pipe {
            access: PipeAccess::Read,
            shared: shared.clone(),
            non_blocking: AtomicBool::new(false),
            append: AtomicBool::new(false),
            named: None,
            initial_writer_generation: None,
        };
        let write_end = Pipe {
            access: PipeAccess::Write,
            shared,
            non_blocking: AtomicBool::new(false),
            append: AtomicBool::new(false),
            named: None,
            initial_writer_generation: None,
        };
        Ok((read_end, write_end))
    }

    pub(crate) fn anonymous_path(&self) -> AnonymousPipePath {
        debug_assert!(self.named.is_none());
        AnonymousPipePath(self.shared.clone())
    }

    pub const fn is_read(&self) -> bool {
        self.access.reads()
    }

    pub const fn is_write(&self) -> bool {
        self.access.writes()
    }

    pub fn capacity(&self) -> usize {
        self.shared.state.lock().capacity
    }

    pub fn resize(&self, new_size: usize) -> StarryResult<()> {
        let new_size = rounded_pipe_size(new_size)?;

        let expanded = self.shared.update_state(|state| -> StarryResult<bool> {
            let old_size = state.capacity;
            if new_size == old_size {
                return Ok(false);
            }
            if new_size / PIPE_BUF < state.buffers.len() {
                return Err(StarryError::ResourceBusy);
            }
            let slots = new_size / PIPE_BUF;
            state
                .buffers
                .try_reserve_exact(slots - state.buffers.len())
                .map_err(|_| StarryError::NoMemory)?;
            state.free.truncate(slots - state.buffers.len());
            state
                .free
                .try_reserve_exact(slots - state.free.len())
                .map_err(|_| StarryError::NoMemory)?;
            state.capacity = new_size;
            Ok(new_size > old_size)
        })?;

        if expanded {
            // Newly freed capacity is visible before waking writers.
            wake_pipe_waiter(&self.shared.wait_tx, IoEvents::OUT);
        }
        Ok(())
    }

    fn wake_readers_before_write_wait(&self, was_empty: bool) {
        let wake_readers = pipe_write_reader_wake_due(
            was_empty,
            self.shared.poll_usage.load(Ordering::Acquire),
            PipeWriteWakePhase::BeforeWait,
        );
        if wake_readers {
            #[cfg(feature = "qperf-metrics")]
            PIPE_WRITE_READER_WAKES_BEFORE_WAIT.fetch_add(1, Ordering::Relaxed);
            wake_pipe_waiter_sync(&self.shared.wait_rx, IoEvents::IN);
        }
    }

    fn finish_write_wakes(&self, was_empty: bool, wake_next_writer: bool) {
        let readiness = self.shared.readiness();
        let wake_readers = pipe_write_reader_wake_due(
            was_empty,
            self.shared.poll_usage.load(Ordering::Acquire),
            PipeWriteWakePhase::Final,
        );
        if wake_readers {
            #[cfg(feature = "qperf-metrics")]
            PIPE_WRITE_READER_WAKES_FINAL.fetch_add(1, Ordering::Relaxed);
            wake_pipe_waiter_sync(&self.shared.wait_rx, IoEvents::IN);
        }
        if wake_next_writer && readiness.contains(PipeReadiness::SPACE_AVAILABLE) {
            #[cfg(feature = "qperf-metrics")]
            PIPE_WRITE_WRITER_WAKES_FINAL.fetch_add(1, Ordering::Relaxed);
            wake_pipe_waiter_sync(&self.shared.wait_tx, IoEvents::OUT);
        }
    }

    fn write_with_broken_pipe_handler(
        &self,
        src: &mut IoSrc,
        on_broken_pipe: impl Fn(),
    ) -> StarryResult<usize> {
        if !self.is_write() {
            return Err(StarryError::BadFileDescriptor);
        }
        let size = src.remaining();
        if size == 0 {
            return Ok(0);
        }
        #[cfg(feature = "qperf-metrics")]
        PIPE_WRITE_CALLS.fetch_add(1, Ordering::Relaxed);

        enum WriteStep {
            Closed,
            WouldBlock,
            Wrote,
        }

        let mut total_written = 0;
        let mut merge_pending = true;
        let merge_bytes = size % PIPE_BUF;
        let mut sample_initial_was_empty = true;
        let mut refresh_was_empty_after_wait = false;
        let mut was_empty = false;
        let mut wake_next_writer = false;
        let mut wait_recorded = false;
        let mut task = None;
        loop {
            // Keep committed progress outside the fallible step: a later
            // source fault must not discard bytes already published to readers.
            let mut written = 0;
            let step = self
                .shared
                .update_state(|state| -> StarryResult<WriteStep> {
                    if refresh_was_empty_after_wait {
                        was_empty = state.buffers.is_empty();
                        refresh_was_empty_after_wait = false;
                    }
                    if state.readers == 0 {
                        return Ok(WriteStep::Closed);
                    }
                    if sample_initial_was_empty {
                        was_empty = state.buffers.is_empty();
                        sample_initial_was_empty = false;
                    }

                    if merge_pending {
                        merge_pending = false;
                        if merge_bytes > 0 && state.can_merge(merge_bytes) {
                            written += state.merge_from(src, merge_bytes)?;
                        }
                    }
                    while src.remaining() > 0 && state.has_free_buffer() {
                        let appended = state.append_from(src)?;
                        written += appended;
                        if appended == 0 {
                            break;
                        }
                    }
                    if written == 0 {
                        Ok(WriteStep::WouldBlock)
                    } else {
                        Ok(WriteStep::Wrote)
                    }
                });

            total_written += written;
            #[cfg(feature = "qperf-metrics")]
            if written > 0 {
                PIPE_WRITE_BYTES.fetch_add(written as u64, Ordering::Relaxed);
            }
            let step = match step {
                Ok(step) => step,
                Err(error) => {
                    self.finish_write_wakes(was_empty, wake_next_writer);
                    return if total_written > 0 {
                        Ok(total_written)
                    } else {
                        Err(error)
                    };
                }
            };
            match step {
                WriteStep::Closed => {
                    on_broken_pipe();
                    self.finish_write_wakes(was_empty, wake_next_writer);
                    if total_written > 0 {
                        return Ok(total_written);
                    }
                    return Err(StarryError::BrokenPipe);
                }
                WriteStep::WouldBlock => {}
                WriteStep::Wrote => {
                    if total_written == size || self.nonblocking() {
                        self.finish_write_wakes(was_empty, wake_next_writer);
                        return Ok(total_written);
                    }
                }
            }

            if self.nonblocking() {
                self.finish_write_wakes(was_empty, wake_next_writer);
                return Err(StarryError::WouldBlock);
            }
            if !wait_recorded {
                #[cfg(feature = "qperf-metrics")]
                PIPE_WRITE_WAITS.fetch_add(1, Ordering::Relaxed);
                wait_recorded = true;
            }

            let task = task.get_or_insert_with(current_user_task);
            if task.take_interrupt() {
                // Linux returns committed bytes instead of EINTR once a pipe
                // write has made progress, so SA_RESTART cannot replay them.
                self.finish_write_wakes(was_empty, wake_next_writer);
                return if total_written > 0 {
                    Ok(total_written)
                } else {
                    Err(StarryError::Interrupted)
                };
            }
            self.wake_readers_before_write_wait(was_empty);
            self.shared
                .wait_tx
                .wait_until(|| self.shared.readiness().write_wait_ready() || task.interrupted());
            refresh_was_empty_after_wait = true;
            wake_next_writer = true;
        }
    }

    #[cfg(all(test, axtest))]
    fn duplicate_read_end_for_test(&self) -> Pipe {
        assert!(self.is_read());
        self.shared.update_state(|state| state.readers += 1);
        Pipe {
            access: PipeAccess::Read,
            shared: self.shared.clone(),
            non_blocking: AtomicBool::new(self.nonblocking()),
            append: AtomicBool::new(self.append()),
            named: None,
            initial_writer_generation: None,
        }
    }

    #[cfg(all(test, axtest))]
    fn duplicate_write_end_for_test(&self) -> Pipe {
        assert!(self.is_write());
        self.shared.update_state(|state| state.writers += 1);
        Pipe {
            access: PipeAccess::Write,
            shared: self.shared.clone(),
            non_blocking: AtomicBool::new(self.nonblocking()),
            append: AtomicBool::new(self.append()),
            named: None,
            initial_writer_generation: None,
        }
    }

    #[cfg(all(test, axtest))]
    fn write_without_sigpipe_for_test(&self, src: &mut IoSrc) -> StarryResult<usize> {
        self.write_with_broken_pipe_handler(src, || {})
    }
}

fn rounded_pipe_size(size: usize) -> StarryResult<usize> {
    let page_count = size.div_ceil(PAGE_SIZE_4K).max(1);
    let page_count = page_count
        .checked_next_power_of_two()
        .ok_or(StarryError::InvalidInput)?;
    let size = page_count
        .checked_mul(PAGE_SIZE_4K)
        .ok_or(StarryError::InvalidInput)?;
    if size > RING_BUFFER_MAX_SIZE {
        return Err(StarryError::OperationNotPermitted);
    }
    Ok(size)
}

#[cfg(all(test, axtest))]
fn peer_close_with_multiple_readers_is_visible_for_test() -> bool {
    let (read_end, write_end) = Pipe::new();
    let second_reader = read_end.duplicate_read_end_for_test();

    drop(write_end);

    read_end.poll().contains(IoEvents::HUP) && second_reader.poll().contains(IoEvents::HUP)
}

#[cfg(all(test, axtest))]
fn resize_rejects_oversized_pipe_for_test() -> bool {
    let (read_end, _write_end) = Pipe::new();
    read_end.resize(1024 * 1024 + 1).is_err()
}

#[cfg(all(test, axtest))]
fn pipe_linux_io_semantics_hold_for_test() -> bool {
    let null_io_matches = {
        let (read_end, write_end) = Pipe::new();
        read_end.set_nonblocking(true).ok();
        write_end.set_nonblocking(true).ok();

        let mut empty_dst: &mut [u8] = &mut [];
        let null_read = read_end.read(&mut empty_dst as &mut dyn super::WriteBuf);
        drop(read_end);
        let mut empty_src: &[u8] = &[];
        let null_write =
            write_end.write_without_sigpipe_for_test(&mut empty_src as &mut dyn super::ReadBuf);

        matches!(null_read, Ok(0)) && matches!(null_write, Ok(0))
    };

    let atomic_write_and_poll_match = {
        let mut state = PipeState::new(PIPE_BUF);
        let initial = [b'a'; 4000];
        let mut initial_src: &[u8] = &initial;
        let initial_write = state.append_from(&mut initial_src as &mut dyn super::ReadBuf);
        let atomic_can_commit = state.can_merge(200) || state.has_free_buffer();

        matches!(initial_write, Ok(written) if written == initial.len())
            && !atomic_can_commit
            && state.bytes == initial.len()
            && !state.poll_events(false).contains(IoEvents::OUT)
    };

    let closed_reader_poll_matches = {
        let mut state = PipeState::new(PIPE_BUF);
        state.readers = 0;
        state
            .poll_events(false)
            .contains(IoEvents::OUT | IoEvents::ERR)
    };

    let duplicates_preserve_nonblocking = {
        let (read_end, write_end) = Pipe::new();
        read_end.set_nonblocking(true).ok();
        write_end.set_nonblocking(true).ok();
        read_end.duplicate_read_end_for_test().nonblocking()
            && write_end.duplicate_write_end_for_test().nonblocking()
    };

    let page_slot_fragmentation_matches = {
        let mut state = PipeState::new(2 * PIPE_BUF);
        let initial = [b'a'; 5000];
        let mut initial_src: &[u8] = &initial;
        let first_write = state.append_from(&mut initial_src as &mut dyn super::ReadBuf);
        let second_write = state.append_from(&mut initial_src as &mut dyn super::ReadBuf);
        state.consume(1000);
        let shrink_is_busy = 1 < state.buffers.len();
        let atomic_can_commit = state.can_merge(4000) || state.has_free_buffer();

        matches!(first_write, Ok(PIPE_BUF))
            && matches!(second_write, Ok(written) if written == initial.len() - PIPE_BUF)
            && !state.poll_events(false).contains(IoEvents::OUT)
            && shrink_is_busy
            && !atomic_can_commit
    };

    let published_readiness_matches = {
        let (read_end, write_end) = Pipe::new();
        let resized_to_one_slot = write_end.resize(PIPE_BUF).is_ok();
        let input = [b'p'; PIPE_BUF];
        let mut src: &[u8] = &input;
        let write = write_end.write_without_sigpipe_for_test(&mut src as &mut dyn super::ReadBuf);
        let data_is_ready = read_end.poll().contains(IoEvents::IN);
        let full_pipe_is_not_writable = !write_end.poll().contains(IoEvents::OUT);
        let expanded = write_end.resize(2 * PIPE_BUF).is_ok();
        let expanded_pipe_is_writable = write_end.poll().contains(IoEvents::OUT);

        let mut output = [0; PIPE_BUF];
        let mut dst: &mut [u8] = &mut output;
        let read = read_end.read(&mut dst as &mut dyn super::WriteBuf);
        let drained_pipe_is_not_readable = !read_end.poll().contains(IoEvents::IN);
        drop(read_end);
        let closed_reader_is_visible = write_end.poll().contains(IoEvents::ERR);

        resized_to_one_slot
            && matches!(write, Ok(PIPE_BUF))
            && data_is_ready
            && full_pipe_is_not_writable
            && expanded
            && expanded_pipe_is_writable
            && matches!(read, Ok(PIPE_BUF))
            && drained_pipe_is_not_readable
            && closed_reader_is_visible
    };

    null_io_matches
        && atomic_write_and_poll_match
        && closed_reader_poll_matches
        && duplicates_preserve_nonblocking
        && page_slot_fragmentation_matches
        && published_readiness_matches
}

fn raise_pipe() {
    let curr = current_user_task();
    send_signal_to_process(
        curr.as_thread().proc_data.proc.pid_number(),
        Some(SignalInfo::new_kernel(Signo::SIGPIPE)),
    )
    .expect("Failed to send SIGPIPE");
}

impl Pipe {
    /// Offer the readable prefix under the sleepable pipe mutex. The sink
    /// must not re-enter the pipe. Advance only by bytes actually accepted,
    /// and propagate sink errors without waiting for more pipe input.
    pub(crate) fn splice_with(
        &self,
        len: usize,
        nonblock: bool,
        mut accept: impl FnMut(&ax_net_runtime::SendPacket, bool) -> StarryResult<usize>,
    ) -> StarryResult<usize> {
        self.read_with(nonblock, |buffers| {
            let mut total = 0;
            let mut slots = buffers.iter().peekable();
            while total < len && slots.peek().is_some() {
                let mut packet = ax_net_runtime::SendPacket::default();
                for slot in slots.by_ref().take(16) {
                    let count = slot.length.min(len - total - packet.len());
                    if packet
                        .append(slot.page.clone(), slot.offset..slot.offset + count)
                        .is_none()
                    {
                        return if total > 0 {
                            Ok(total)
                        } else {
                            Err(StarryError::NoMemory)
                        };
                    }
                    if total + packet.len() == len {
                        break;
                    }
                }
                let more = total + packet.len() < len && slots.peek().is_some();
                match accept(&packet, more) {
                    Ok(n) if n <= packet.len() => {
                        total += n;
                        if n < packet.len() {
                            break;
                        }
                    }
                    _ if total > 0 => break,
                    Ok(_) => return Err(StarryError::InvalidInput),
                    Err(error) => return Err(error),
                }
            }
            Ok(total)
        })
    }

    fn read_with(
        &self,
        nonblock: bool,
        mut accept: impl FnMut(&VecDeque<PipeBuffer>) -> StarryResult<usize>,
    ) -> StarryResult<usize> {
        if !self.is_read() {
            return Err(StarryError::BadFileDescriptor);
        }
        #[cfg(feature = "qperf-metrics")]
        PIPE_READ_CALLS.fetch_add(1, Ordering::Relaxed);

        let mut operation = |selected_for_handoff: bool| {
            let (read, waiting, wake_writers, wake_next_reader) =
                self.shared
                    .update_state(|state| -> StarryResult<(usize, bool, bool, bool)> {
                        let was_full = !state.has_free_buffer();
                        if state.buffers.is_empty() {
                            return Ok((0, state.writers != 0, false, false));
                        }
                        let count = accept(&state.buffers)?;
                        if count > state.bytes {
                            return Err(StarryError::InvalidInput);
                        }
                        state.consume(count);
                        Ok((
                            count,
                            false,
                            count > 0 && was_full && state.has_free_buffer(),
                            count > 0 && selected_for_handoff && !state.buffers.is_empty(),
                        ))
                    })?;
            if read > 0 {
                #[cfg(feature = "qperf-metrics")]
                PIPE_READ_BYTES.fetch_add(read as u64, Ordering::Relaxed);
                if wake_writers {
                    // Pipe capacity was freed before waking writers.
                    wake_pipe_waiter_sync(&self.shared.wait_tx, IoEvents::OUT);
                }
                if wake_next_reader {
                    // A selected reader transfers remaining data to the next
                    // exclusive waiter.
                    wake_pipe_waiter_sync(&self.shared.wait_rx, IoEvents::IN);
                }
                Ok(Some(read))
            } else if !waiting {
                Ok(Some(0))
            } else {
                Ok(None)
            }
        };

        let mut selected_for_handoff = false;
        let mut wait_recorded = false;
        let mut task = None;
        loop {
            match operation(selected_for_handoff) {
                Ok(Some(result)) => return Ok(result),
                Ok(None) if nonblock || self.nonblocking() => return Err(StarryError::WouldBlock),
                Ok(None) => {}
                Err(error) => {
                    if selected_for_handoff {
                        wake_pipe_waiter_sync(&self.shared.wait_rx, IoEvents::IN);
                    }
                    return Err(error);
                }
            }
            if !wait_recorded {
                #[cfg(feature = "qperf-metrics")]
                PIPE_READ_WAITS.fetch_add(1, Ordering::Relaxed);
                wait_recorded = true;
            }

            let task = task.get_or_insert_with(current_user_task);
            if task.take_interrupt() {
                return Err(StarryError::Interrupted);
            }
            selected_for_handoff = self
                .shared
                .wait_rx
                .wait_until(|| self.shared.readiness().read_wait_ready() || task.interrupted());
        }
    }
}

impl FileLike for Pipe {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        match self.named_file() {
            Some(file) => file.statfs_identity(),
            None => Some(StatfsIdentity::Pseudo(PIPEFS_MAGIC)),
        }
    }

    fn validate_write_access(&self) -> StarryResult {
        if self.is_write() {
            Ok(())
        } else {
            Err(StarryError::BadFileDescriptor)
        }
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        if dst.is_full() {
            return if self.is_read() {
                Ok(0)
            } else {
                Err(StarryError::BadFileDescriptor)
            };
        }
        self.read_with(false, |buffers| {
            let mut count = 0;
            for slot in buffers {
                let written = match dst.write(slot.data()) {
                    Ok(n) => n,
                    Err(_) if count > 0 => break,
                    Err(err) => return Err(err.into()),
                };
                count += written;
                if written < slot.length || dst.is_full() {
                    break;
                }
            }
            Ok(count)
        })
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        let result = self.write_with_broken_pipe_handler(src, raise_pipe);
        if let Ok(bytes) = result
            && bytes > 0
            && let Some(file) = self.named_file()
        {
            super::inotify::notify_modify_path(file.path().as_ref());
        }
        result
    }

    fn stat(&self) -> StarryResult<Kstat> {
        if let Some(file) = self.named_file() {
            return file.stat();
        }
        Ok(anonymous_pipe_stat(&self.shared))
    }

    fn inode_key(&self) -> Option<InodeKey> {
        self.named_file().and_then(|file| file.inode_key())
    }

    fn path(&self) -> Cow<'_, str> {
        if let Some(file) = self.named_file() {
            return file.path();
        }
        anonymous_pipe_path(&self.shared)
    }

    fn open_flags(&self) -> u32 {
        if let Some(file) = self.named_file() {
            return file.open_flags()
                & !(linux_raw_sys::general::O_NONBLOCK | linux_raw_sys::general::O_APPEND);
        }
        match self.access {
            PipeAccess::Read => O_RDONLY,
            PipeAccess::Write => O_WRONLY,
            PipeAccess::ReadWrite => O_RDWR,
        }
    }

    fn append(&self) -> bool {
        if let Some(file) = self.named_file() {
            file.append()
        } else {
            self.append.load(Ordering::Acquire)
        }
    }

    fn set_append(&self, append: bool) -> StarryResult {
        if let Some(file) = self.named_file() {
            file.set_append(append)?;
        }
        self.append.store(append, Ordering::Release);
        Ok(())
    }

    fn set_nonblocking(&self, nonblocking: bool) -> StarryResult {
        self.non_blocking.store(nonblocking, Ordering::Release);
        Ok(())
    }

    fn nonblocking(&self) -> bool {
        self.non_blocking.load(Ordering::Acquire)
    }

    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        match cmd {
            FIONREAD => {
                (arg as *mut u32).vm_write(current, self.shared.state.lock().bytes as u32)?;
                Ok(0)
            }
            _ => Err(StarryError::NotATty),
        }
    }
}

impl Pollable for Pipe {
    fn poll(&self) -> IoEvents {
        // Linux reports POLLOUT when the pipe has a free PIPE_BUF-sized slot,
        // independently of whether the reader has already closed.
        let (readiness, suppress_hup) = if let Some(generation) = self.initial_writer_generation {
            // Peer presence and its generation must describe the same instant:
            // mixing snapshots could report HUP as the first writer arrives.
            let state = self.shared.state.lock();
            (state.readiness(), state.writer_generation == generation)
        } else {
            (self.shared.readiness(), false)
        };
        let mut events = IoEvents::empty();
        if self.is_read() {
            events |= readiness.poll_events(true);
        }
        if self.is_write() {
            events |= readiness.poll_events(false);
        }
        if suppress_hup {
            events.remove(IoEvents::HUP);
        }
        events
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        self.register_poll_source(events, |poll, interests| unsafe {
            sink.register_shared(poll, interests)
        });
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        self.register_poll_source(events, |poll, interests| unsafe {
            sink.register_exclusive(poll, interests)
        });
    }
}

impl Pipe {
    fn register_poll_source(
        &self,
        events: IoEvents,
        mut register: impl FnMut(&dyn PollSource, IoEvents),
    ) {
        self.shared.poll_usage.store(true, Ordering::Release);
        if self.is_read() {
            let mut interests = events & IoEvents::HUP;
            if events.intersects(IoEvents::IN | IoEvents::RDNORM) {
                interests |= IoEvents::IN | IoEvents::HUP;
            }
            if !interests.is_empty() {
                register(&self.shared.wait_rx, interests);
            }
        }
        if self.is_write() {
            let mut interests = events & IoEvents::ERR;
            if events.intersects(IoEvents::OUT | IoEvents::WRNORM) {
                interests |= IoEvents::OUT | IoEvents::ERR;
            }
            if !interests.is_empty() {
                register(&self.shared.wait_tx, interests);
            }
        }
    }
}

#[cfg(all(test, axtest))]
fn pipe_resize_rounding_and_state_rules_hold_for_test() -> bool {
    let (read_end, _write_end) = Pipe::new();

    // Initial capacity is the default 64 KiB ring buffer.
    let initial_capacity = read_end.capacity();

    // Newly allocated pipe has one reader and one writer.
    read_end.is_read()
        && !read_end.is_write()
        // Resizing to the current capacity is a no-op success.
        && read_end.resize(initial_capacity).is_ok()
        && read_end.capacity() == initial_capacity
        // Round up to the next power-of-two page multiple: 4097 -> 8192.
        && read_end.resize(4097).is_ok()
        && read_end.capacity() == 8192
        // Sub-page sizes are rounded up to a single page (4096).
        && read_end.resize(1).is_ok()
        && read_end.capacity() == 4096
        // Sizes above RING_BUFFER_MAX_SIZE (1 MiB) are rejected.
        && read_end.resize(1024 * 1024 + 1).is_err()
        // Zero-sized resize rounds up to one page (no InvalidInput).
        && read_end.resize(0).is_ok()
        && read_end.capacity() == 4096
}

#[cfg(all(test, axtest))]
mod tests {
    use alloc::{string::ToString, sync::Arc, task::Wake};
    use core::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        task::Waker,
    };

    use ax_std::os::arceos::{
        task as scheduler,
        task::{
            sched::SchedulePolicy,
            thread::{SwitchReason, ThreadExtension, ThreadExtensionOps, ThreadHandle, ThreadId},
        },
    };
    use axpoll::{ExclusiveConsumer, PollRegistrar, PollSource, Pollable, RegistrationMode};
    use linux_raw_sys::general::{
        O_ACCMODE, O_APPEND, O_DIRECT, O_NONBLOCK, O_RDONLY, O_RDWR, O_WRONLY,
    };

    use super::{
        FileLike, IoEvents, PIPE_BUF, Pipe, PipeState, PipeWaitSet, PipeWaitTarget, StarryError,
        wake_pipe_waiter_sync,
    };

    static DIRECT_READY: AtomicBool = AtomicBool::new(false);
    static DIRECT_WAIT_ARMED: AtomicBool = AtomicBool::new(false);
    static DIRECT_BLOCKED: AtomicBool = AtomicBool::new(false);
    static DIRECT_WOKEN: AtomicBool = AtomicBool::new(false);

    unsafe extern "Rust" fn ignore_switch_in(
        _data: usize,
        _thread: ThreadId,
        _policy: SchedulePolicy,
        _charged_runtime_ns: u64,
    ) {
    }

    unsafe extern "Rust" fn observe_block(_data: usize, _thread: ThreadId, reason: SwitchReason) {
        if reason == SwitchReason::Blocked && DIRECT_WAIT_ARMED.swap(false, Ordering::AcqRel) {
            DIRECT_BLOCKED.store(true, Ordering::Release);
        }
    }

    unsafe extern "Rust" fn ignore_thread_event(_data: usize, _thread: ThreadId) {}

    unsafe extern "Rust" fn ignore_extension_drop(_data: usize) {}

    static BLOCK_OBSERVER_OPS: ThreadExtensionOps = ThreadExtensionOps {
        on_switch_in: ignore_switch_in,
        on_switch_out: observe_block,
        on_exit: ignore_thread_event,
        on_deadline_overrun: ignore_thread_event,
        drop: ignore_extension_drop,
    };

    struct CountWake(AtomicUsize);

    impl Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    struct WakeOrder {
        next: AtomicUsize,
        slots: [AtomicUsize; 3],
    }

    struct OrderedWake {
        id: usize,
        order: Arc<WakeOrder>,
    }

    impl Wake for OrderedWake {
        fn wake(self: Arc<Self>) {
            let index = self.order.next.fetch_add(1, Ordering::AcqRel);
            self.order
                .slots
                .get(index)
                .expect("pipe wake callback count exceeded the expected budget")
                .store(self.id, Ordering::Release);
        }
    }

    fn wait_for(flag: &AtomicBool, message: &str) {
        for _ in 0..1_000_000 {
            if flag.load(Ordering::Acquire) {
                return;
            }
            ax_std::thread::yield_now();
        }
        panic!("{message}");
    }

    fn spawn_direct_waiter(waiters: Arc<PipeWaitSet>) -> ThreadHandle {
        DIRECT_WAIT_ARMED.store(false, Ordering::Release);
        DIRECT_BLOCKED.store(false, Ordering::Release);
        DIRECT_WOKEN.store(false, Ordering::Release);
        DIRECT_READY.store(false, Ordering::Release);

        // SAFETY: the extension owns no data and only publishes bounded atomic
        // observations from scheduler switch callbacks.
        let extension = unsafe { ThreadExtension::new(0, &BLOCK_OBSERVER_OPS) };
        let direct =
            ax_std::os::arceos::thread::builder("pipe-direct-exclusive-waiter".to_string())
                .stack_size(256 * 1024)
                .extension(extension)
                .spawn(move || {
                    DIRECT_WAIT_ARMED.store(true, Ordering::Release);
                    waiters.wait_until(|| DIRECT_READY.load(Ordering::Acquire));
                    DIRECT_WOKEN.store(true, Ordering::Release);
                })
                .expect("failed to spawn direct pipe waiter");
        wait_for(&DIRECT_BLOCKED, "direct pipe waiter did not block");
        direct
    }

    #[axtest::axtest]
    fn peer_close_with_multiple_readers_is_visible() {
        assert!(super::peer_close_with_multiple_readers_is_visible_for_test());
    }

    #[axtest::axtest]
    fn resize_rejects_oversized_pipe() {
        assert!(super::resize_rejects_oversized_pipe_for_test());
    }

    #[axtest::axtest]
    fn pipe_linux_io_semantics_hold() {
        assert!(super::pipe_linux_io_semantics_hold_for_test());
    }

    #[axtest::axtest]
    fn partial_pipe_buffer_cannot_merge_past_its_linux_page_boundary() {
        let mut state = PipeState::new(2 * PIPE_BUF);
        let initial = [b'a'; PIPE_BUF];
        let mut src: &[u8] = &initial;
        assert!(
            matches!(
                state.append_from(&mut src as &mut dyn super::super::ReadBuf),
                Ok(written) if written == PIPE_BUF
            ),
            "initial Linux pipe buffer must fill one complete page slot"
        );

        const CONSUMED: usize = 2096;
        state.consume(CONSUMED);

        assert!(
            !state.can_merge(2000),
            "Linux pipe_buffer offset must remain part of the merge boundary after a partial read"
        );
    }

    #[axtest::axtest]
    fn exclusive_pipe_poll_registration_marks_linux_poll_usage() {
        let (read_end, _write_end) = Pipe::new();
        let wakes = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(wakes);
        let mut registrar = PollRegistrar::<ExclusiveConsumer>::new(&waker);

        unsafe { read_end.register_exclusive(&mut registrar, IoEvents::IN) };

        assert!(
            read_end.shared.poll_usage.load(Ordering::Acquire),
            "every Linux pipe_poll registration must publish poll_usage"
        );
    }

    #[axtest::axtest]
    fn nonempty_pipe_batches_poll_wake_until_write_completion() {
        let wake_readers =
            super::pipe_write_reader_wake_due(false, true, super::PipeWriteWakePhase::BeforeWait);
        assert!(
            !wake_readers,
            "Linux defers poll_usage wake for a nonempty pipe until write completion"
        );
    }

    #[axtest::axtest]
    fn pipe_resize_rounding_and_state_rules_hold() {
        assert!(super::pipe_resize_rounding_and_state_rules_hold_for_test());
    }

    #[axtest::axtest]
    fn direct_and_epollexclusive_waiters_share_one_wake_budget() {
        let waiters = Arc::new(PipeWaitSet::new());
        let direct = spawn_direct_waiter(Arc::clone(&waiters));

        let poll_wakes = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&poll_wakes));
        // SAFETY: the registration and source outlive this wake transaction.
        let registration = unsafe {
            PollSource::register(
                waiters.as_ref(),
                &waker,
                IoEvents::IN,
                RegistrationMode::Exclusive,
            )
        }
        .expect("exclusive poll registration must succeed");

        DIRECT_READY.store(true, Ordering::Release);
        wake_pipe_waiter_sync(waiters.as_ref(), IoEvents::IN);
        wait_for(&DIRECT_WOKEN, "direct pipe waiter was not selected");
        direct.join().expect("direct pipe waiter must exit cleanly");
        drop(registration);

        assert_eq!(
            poll_wakes.0.load(Ordering::Acquire),
            0,
            "one pipe event must not consume a second EPOLLEXCLUSIVE quota"
        );
    }

    #[axtest::axtest]
    fn shared_poll_callbacks_precede_exclusive_in_linux_queue_order() {
        let waiters = PipeWaitSet::new();
        let order = Arc::new(WakeOrder {
            next: AtomicUsize::new(0),
            slots: core::array::from_fn(|_| AtomicUsize::new(0)),
        });
        let waker = |id| {
            Waker::from(Arc::new(OrderedWake {
                id,
                order: Arc::clone(&order),
            }))
        };

        // Linux inserts non-exclusive poll waiters at the queue head, so the
        // later shared registration runs first. Exclusive waiters stay at the
        // tail and consume the single wake quota only after all shared entries.
        // SAFETY: every registration and waker outlives this wake transaction.
        let shared_one = unsafe {
            PollSource::register(&waiters, &waker(1), IoEvents::IN, RegistrationMode::Shared)
        }
        .expect("first shared registration must succeed");
        // SAFETY: every registration and waker outlives this wake transaction.
        let shared_two = unsafe {
            PollSource::register(&waiters, &waker(2), IoEvents::IN, RegistrationMode::Shared)
        }
        .expect("second shared registration must succeed");
        // SAFETY: every registration and waker outlives this wake transaction.
        let exclusive = unsafe {
            PollSource::register(
                &waiters,
                &waker(3),
                IoEvents::IN,
                RegistrationMode::Exclusive,
            )
        }
        .expect("exclusive registration must succeed");

        wake_pipe_waiter_sync(&waiters, IoEvents::IN);

        assert_eq!(order.next.load(Ordering::Acquire), 3);
        assert_eq!(
            order
                .slots
                .each_ref()
                .map(|slot| slot.load(Ordering::Acquire)),
            [2, 1, 3],
            "pipe wake order must match Linux waitqueue insertion and quota rules"
        );
        assert!(shared_one.was_notified());
        assert!(shared_two.was_notified());
        assert!(exclusive.was_notified());
    }

    #[axtest::axtest]
    fn earlier_epollexclusive_waiter_precedes_a_later_direct_waiter() {
        let waiters = Arc::new(PipeWaitSet::new());
        let poll_wakes = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&poll_wakes));
        // SAFETY: the registration and source outlive both wake transactions.
        let registration = unsafe {
            PollSource::register(
                waiters.as_ref(),
                &waker,
                IoEvents::IN,
                RegistrationMode::Exclusive,
            )
        }
        .expect("exclusive poll registration must succeed");
        let direct = spawn_direct_waiter(Arc::clone(&waiters));

        DIRECT_READY.store(true, Ordering::Release);
        wake_pipe_waiter_sync(waiters.as_ref(), IoEvents::IN);
        assert_eq!(poll_wakes.0.load(Ordering::Acquire), 1);
        assert!(
            !DIRECT_WOKEN.load(Ordering::Acquire),
            "later direct waiter must not bypass the older exclusive registration"
        );

        wake_pipe_waiter_sync(waiters.as_ref(), IoEvents::IN);
        wait_for(&DIRECT_WOKEN, "second wake did not select direct waiter");
        direct.join().expect("direct pipe waiter must exit cleanly");
        drop(registration);
    }

    #[axtest::axtest]
    fn selected_epollexclusive_notification_precedes_registration_drop() {
        let waiters = PipeWaitSet::new();
        let poll_wakes = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&poll_wakes));
        // SAFETY: the source remains alive until the selected callback runs.
        let registration = unsafe {
            PollSource::register(&waiters, &waker, IoEvents::IN, RegistrationMode::Exclusive)
        }
        .expect("exclusive poll registration must succeed");
        let boundary = waiters.state.lock().next_id;

        let selected = waiters
            .take_next_exclusive(IoEvents::IN, boundary, None)
            .expect("registered exclusive waiter must be selected");
        assert!(
            registration.was_notified(),
            "selection must publish notification under the registration lock"
        );
        drop(registration);

        let PipeWaitTarget::Poll { waker, .. } = selected.target else {
            panic!("selected registration must retain its poll callback");
        };
        waker.wake();
        assert_eq!(poll_wakes.0.load(Ordering::Acquire), 1);
    }

    #[axtest::axtest]
    fn condition_race_preserves_linux_exclusive_handoff() {
        let waiters = PipeWaitSet::new();

        assert!(
            waiters.wait_until(|| true),
            "returning from an exclusive wait must hand remaining readiness to the next waiter"
        );
    }

    #[axtest::axtest]
    fn pipe_wait_set_lock_remains_schedulable_like_linux_rt() {
        let current = scheduler::thread::current::current_thread_id()
            .expect("axtest must run in task context");
        let original_affinity = scheduler::thread::ThreadHandle::lookup(current)
            .and_then(|thread| thread.affinity())
            .expect("current affinity must be available");
        let cpu = scheduler::sched::CpuId::new(
            u32::try_from(ax_percpu::this_cpu_id())
                .expect("logical CPU ID must fit the scheduler ABI"),
        );
        let mut affinity = scheduler::sched::CpuSet::empty(ax_percpu::cpu_num());
        assert!(affinity.insert(cpu));
        scheduler::thread::current::set_current_thread_affinity(affinity.clone())
            .expect("test task must remain on its current CPU");

        let waiters = Arc::new(PipeWaitSet::new());
        let attempted = Arc::new(AtomicBool::new(false));
        let acquired = Arc::new(AtomicBool::new(false));
        // Establish the tested ownership before publishing the contender. A
        // timer interrupt between spawn and lock would otherwise let the
        // contender acquire and release an initially unlocked mutex, making
        // the later assertion report a mutual-exclusion failure that never
        // happened while this guard was held.
        let state = waiters.state.lock();
        let contender_state = Arc::clone(&waiters.state);
        let contender_attempted = Arc::clone(&attempted);
        let contender_acquired = Arc::clone(&acquired);
        let contender =
            ax_std::os::arceos::thread::builder("pipe-wait-set-lock-contender".to_string())
                .stack_size(256 * 1024)
                .affinity(affinity)
                .spawn(move || {
                    contender_attempted.store(true, Ordering::Release);
                    let _state = contender_state.lock();
                    contender_acquired.store(true, Ordering::Release);
                })
                .expect("failed to spawn pipe wait-set lock contender");

        for _ in 0..32 {
            scheduler::thread::current::yield_current_cpu()
                .expect("Linux RT waitqueue lock must remain schedulable while held");
            if attempted.load(Ordering::Acquire) {
                break;
            }
        }
        assert!(
            attempted.load(Ordering::Acquire),
            "same-CPU contender did not attempt the held wait-set lock"
        );
        assert!(
            !acquired.load(Ordering::Acquire),
            "contender acquired the wait-set lock before its owner released it"
        );
        drop(state);

        contender
            .join()
            .expect("pipe wait-set lock contender must exit");
        scheduler::thread::current::set_current_thread_affinity(original_affinity)
            .expect("test task affinity must be restored");
        assert!(acquired.load(Ordering::Acquire));
    }

    #[axtest::axtest]
    fn pipe_wait_registration_locks_before_publishing_parking() {
        let current = scheduler::thread::current::current_thread_id()
            .expect("axtest must run in task context");
        let original_affinity = scheduler::thread::ThreadHandle::lookup(current)
            .and_then(|thread| thread.affinity())
            .expect("current affinity must be available");
        let cpu = scheduler::sched::CpuId::new(
            u32::try_from(ax_percpu::this_cpu_id())
                .expect("logical CPU ID must fit the scheduler ABI"),
        );
        let mut affinity = scheduler::sched::CpuSet::empty(ax_percpu::cpu_num());
        assert!(affinity.insert(cpu));
        scheduler::thread::current::set_current_thread_affinity(affinity.clone())
            .expect("test task must remain on its current CPU");

        let waiters = Arc::new(PipeWaitSet::new());
        let waiter_started = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let waiter_completed = Arc::new(AtomicBool::new(false));
        let state = waiters.state.lock();
        let waiter_set = Arc::clone(&waiters);
        let waiter_started_flag = Arc::clone(&waiter_started);
        let waiter_ready = Arc::clone(&ready);
        let waiter_completed_flag = Arc::clone(&waiter_completed);
        let waiter =
            ax_std::os::arceos::thread::builder("pipe-wait-registration-order".to_string())
                .stack_size(256 * 1024)
                .affinity(affinity)
                .spawn(move || {
                    waiter_started_flag.store(true, Ordering::Release);
                    waiter_set.wait_until(|| waiter_ready.load(Ordering::Acquire));
                    waiter_completed_flag.store(true, Ordering::Release);
                })
                .expect("failed to spawn pipe wait registration task");

        for _ in 0..32 {
            scheduler::thread::current::yield_current_cpu()
                .expect("wait-set lock owner must remain schedulable");
            if waiter_started.load(Ordering::Acquire) {
                break;
            }
        }
        assert!(
            waiter_started.load(Ordering::Acquire),
            "pipe waiter did not attempt registration"
        );
        drop(state);
        ready.store(true, Ordering::Release);
        waiters.wake_all(IoEvents::IN);

        waiter
            .join()
            .expect("pipe wait registration task must exit");
        scheduler::thread::current::set_current_thread_affinity(original_affinity)
            .expect("test task affinity must be restored");
        assert!(waiter_completed.load(Ordering::Acquire));
    }

    fn read_bytes(pipe: &Pipe, buf: &mut [u8]) -> super::StarryResult<usize> {
        let mut dst: &mut [u8] = buf;
        pipe.read(&mut dst as &mut dyn super::super::WriteBuf)
    }

    fn write_bytes(pipe: &Pipe, data: &[u8]) -> super::StarryResult<usize> {
        let mut src: &[u8] = data;
        pipe.write_without_sigpipe_for_test(&mut src as &mut dyn super::super::ReadBuf)
    }

    #[axtest::axtest]
    fn splice_shares_only_the_accepted_prefix_and_keeps_it_immutable() {
        let (reader, writer) = Pipe::new();
        assert_eq!(write_bytes(&writer, b"abcdef").unwrap(), 6);
        let ptr = reader.shared.state.lock().buffers[0].data().as_ptr();
        let mut retained = None;
        let n = reader
            .splice_with(6, true, |packet, more| {
                assert!(!more);
                assert_eq!(packet.chunks().next().unwrap().as_ptr(), ptr);
                retained = packet.slice(0..3);
                Ok(3)
            })
            .unwrap();
        assert_eq!(n, 3);
        assert_eq!(write_bytes(&writer, b"XYZ").unwrap(), 3);
        let mut tail = [0u8; 6];
        assert_eq!(read_bytes(&reader, &mut tail).unwrap(), 6);
        assert_eq!(&tail, b"defXYZ");
        assert_eq!(write_bytes(&writer, b"123").unwrap(), 3);
        assert_eq!(retained.unwrap().chunks().next().unwrap(), b"abc");
    }

    #[axtest::axtest]
    fn anonymous_pipe_reopen_read_without_writers_drains_and_reports_hup() {
        let (read_end, write_end) = Pipe::new();
        let path = read_end.anonymous_path();

        let payload = b"hello";
        assert!(matches!(write_bytes(&write_end, payload), Ok(5)));
        drop(write_end);

        let blocking_reader = path
            .reopen(O_RDONLY)
            .expect("blocking O_RDONLY reopen of an anonymous pipe must not wait for a writer");
        let nonblocking_reader = path
            .reopen(O_RDONLY | O_NONBLOCK)
            .expect("nonblocking O_RDONLY reopen of an anonymous pipe must succeed");
        assert!(!blocking_reader.nonblocking());
        assert!(nonblocking_reader.nonblocking());
        assert!(
            blocking_reader
                .poll()
                .contains(IoEvents::IN | IoEvents::HUP)
        );
        assert!(
            nonblocking_reader
                .poll()
                .contains(IoEvents::IN | IoEvents::HUP),
            "anonymous pipe O_RDONLY|O_NONBLOCK reopen must not suppress POLLHUP"
        );

        let mut output = [0u8; 8];
        assert!(matches!(read_bytes(&blocking_reader, &mut output), Ok(5)));
        assert_eq!(&output[..5], payload);

        let blocking_events = blocking_reader.poll();
        let nonblocking_events = nonblocking_reader.poll();
        assert!(blocking_events.contains(IoEvents::HUP) && !blocking_events.contains(IoEvents::IN));
        assert!(
            nonblocking_events.contains(IoEvents::HUP)
                && !nonblocking_events.contains(IoEvents::IN)
        );

        let mut eof_buf = [0u8; 4];
        assert!(matches!(read_bytes(&blocking_reader, &mut eof_buf), Ok(0)));
        assert!(matches!(
            read_bytes(&nonblocking_reader, &mut eof_buf),
            Ok(0)
        ));

        drop(nonblocking_reader);
        drop(blocking_reader);
        drop(read_end);
    }

    #[axtest::axtest]
    fn anonymous_pipe_reopen_write_without_readers_succeeds_and_reports_epipe() {
        let (read_end, write_end) = Pipe::new();
        let path = write_end.anonymous_path();
        drop(read_end);

        let blocking_writer = path
            .reopen(O_WRONLY)
            .expect("blocking O_WRONLY reopen of an anonymous pipe must not wait for a reader");
        let nonblocking_writer = path
            .reopen(O_WRONLY | O_NONBLOCK)
            .expect("nonblocking O_WRONLY reopen of an anonymous pipe must not return ENXIO");
        assert!(!blocking_writer.nonblocking());
        assert!(nonblocking_writer.nonblocking());
        assert!(
            blocking_writer
                .poll()
                .contains(IoEvents::ERR | IoEvents::OUT)
        );
        assert!(
            nonblocking_writer
                .poll()
                .contains(IoEvents::ERR | IoEvents::OUT)
        );

        assert!(matches!(
            write_bytes(&blocking_writer, b"a"),
            Err(StarryError::BrokenPipe)
        ));
        assert!(matches!(
            write_bytes(&nonblocking_writer, b"b"),
            Err(StarryError::BrokenPipe)
        ));

        drop(nonblocking_writer);
        drop(blocking_writer);
        drop(write_end);
    }

    #[axtest::axtest]
    fn anonymous_pipe_reopen_succeeds_after_both_original_ends_dropped() {
        let (read_end, write_end) = Pipe::new();
        let expected_ino = read_end.stat().expect("anonymous pipe stat").ino;
        let path = read_end.anonymous_path();
        drop(read_end);
        drop(write_end);

        let reader = path
            .reopen(O_RDONLY)
            .expect("O_RDONLY reopen after both original ends drop must succeed");
        assert_eq!(
            reader.stat().expect("reopened reader stat").ino,
            expected_ino
        );
        assert!(reader.poll().contains(IoEvents::HUP));
        let mut buf = [0u8; 4];
        assert!(matches!(read_bytes(&reader, &mut buf), Ok(0)));
        drop(reader);

        let writer = path
            .reopen(O_WRONLY | O_NONBLOCK)
            .expect("O_WRONLY|O_NONBLOCK reopen after both original ends drop must succeed");
        assert_eq!(
            writer.stat().expect("reopened writer stat").ino,
            expected_ino
        );
        assert!(writer.poll().contains(IoEvents::ERR | IoEvents::OUT));
        assert!(matches!(
            write_bytes(&writer, b"x"),
            Err(StarryError::BrokenPipe)
        ));
        drop(writer);

        let rw = path
            .reopen(O_RDWR)
            .expect("O_RDWR reopen after both original ends drop must succeed");
        assert_eq!(rw.stat().expect("reopened rw stat").ino, expected_ino);
        assert!(rw.is_read() && rw.is_write());
        let rw_initial = rw.poll();
        assert!(rw_initial.contains(IoEvents::OUT));
        assert!(!rw_initial.contains(IoEvents::HUP) && !rw_initial.contains(IoEvents::ERR));
        assert!(matches!(write_bytes(&rw, b"ok"), Ok(2)));
        assert!(rw.poll().contains(IoEvents::IN | IoEvents::OUT));
        let mut rw_buf = [0u8; 4];
        assert!(matches!(read_bytes(&rw, &mut rw_buf), Ok(2)));
        assert_eq!(&rw_buf[..2], b"ok");
    }

    #[axtest::axtest]
    fn anonymous_pipe_reopen_preserves_append_and_rejects_direct_without_leak() {
        let (read_end, write_end) = Pipe::new();
        let path = read_end.anonymous_path();

        assert!(!read_end.append() && !write_end.append());
        let appended = path
            .reopen(O_WRONLY | O_APPEND)
            .expect("O_WRONLY|O_APPEND reopen must succeed");
        assert!(appended.append());
        assert!(appended.set_append(false).is_ok());
        assert!(!appended.append());
        assert!(appended.set_append(true).is_ok());
        assert!(appended.append());
        drop(appended);

        let plain = path.reopen(O_WRONLY).expect("plain O_WRONLY reopen");
        assert!(!plain.append());
        drop(plain);

        let counts = || {
            let state = path.0.state.lock();
            (state.readers, state.writers)
        };
        assert_eq!(counts(), (1, 1));
        for flags in [
            O_RDONLY | O_DIRECT,
            O_WRONLY | O_DIRECT,
            O_RDWR | O_DIRECT,
            O_ACCMODE,
        ] {
            assert!(matches!(path.reopen(flags), Err(StarryError::InvalidInput)));
            assert_eq!(counts(), (1, 1));
        }

        drop(read_end);
        drop(write_end);
        assert_eq!(counts(), (0, 0));
        assert!(matches!(
            path.reopen(O_RDWR | O_DIRECT),
            Err(StarryError::InvalidInput)
        ));
        assert_eq!(counts(), (0, 0));
    }

    #[axtest::axtest]
    fn anonymous_pipe_reopen_revives_and_recloses_partner_state() {
        let (read_end, write_end) = Pipe::new();
        assert!(read_end.set_nonblocking(true).is_ok());
        let path = read_end.anonymous_path();

        drop(write_end);
        assert!(read_end.poll().contains(IoEvents::HUP));
        let mut buf = [0u8; 4];
        assert!(matches!(read_bytes(&read_end, &mut buf), Ok(0)));

        let revived_writer = path
            .reopen(O_WRONLY | O_NONBLOCK)
            .expect("reviving writer via reopen must succeed");
        let after_revive = read_end.poll();
        assert!(!after_revive.contains(IoEvents::HUP));
        assert!(matches!(
            read_bytes(&read_end, &mut buf),
            Err(StarryError::WouldBlock)
        ));
        assert!(matches!(write_bytes(&revived_writer, b"hi"), Ok(2)));
        assert!(read_end.poll().contains(IoEvents::IN));
        assert!(matches!(read_bytes(&read_end, &mut buf), Ok(2)));
        assert_eq!(&buf[..2], b"hi");

        drop(revived_writer);
        assert!(read_end.poll().contains(IoEvents::HUP));
        assert!(matches!(read_bytes(&read_end, &mut buf), Ok(0)));
        drop(read_end);

        let (read_end, write_end) = Pipe::new();
        assert!(write_end.set_nonblocking(true).is_ok());
        let path = write_end.anonymous_path();

        drop(read_end);
        assert!(write_end.poll().contains(IoEvents::ERR));
        assert!(matches!(
            write_bytes(&write_end, b"x"),
            Err(StarryError::BrokenPipe)
        ));

        let revived_reader = path
            .reopen(O_RDONLY | O_NONBLOCK)
            .expect("reviving reader via reopen must succeed");
        let writer_events = write_end.poll();
        assert!(writer_events.contains(IoEvents::OUT) && !writer_events.contains(IoEvents::ERR));
        assert!(matches!(write_bytes(&write_end, b"ok"), Ok(2)));
        assert!(matches!(read_bytes(&revived_reader, &mut buf), Ok(2)));
        assert_eq!(&buf[..2], b"ok");

        drop(revived_reader);
        assert!(write_end.poll().contains(IoEvents::ERR));
        assert!(matches!(
            write_bytes(&write_end, b"x"),
            Err(StarryError::BrokenPipe)
        ));
    }

    #[axtest::axtest]
    fn anonymous_pipe_rdwr_nonblock_sole_survivor_semantics() {
        let (read_end, write_end) = Pipe::new();
        let path = read_end.anonymous_path();
        drop(read_end);
        drop(write_end);

        let rw = path
            .reopen(O_RDWR | O_NONBLOCK)
            .expect("O_RDWR|O_NONBLOCK reopen must succeed");
        assert!(rw.nonblocking());
        let mut buf = [0u8; 4];
        assert!(matches!(
            read_bytes(&rw, &mut buf),
            Err(StarryError::WouldBlock)
        ));
        let events = rw.poll();
        assert!(events.contains(IoEvents::OUT | IoEvents::WRNORM));
        assert!(!events.intersects(IoEvents::IN | IoEvents::HUP | IoEvents::ERR));

        assert!(matches!(write_bytes(&rw, b"rw"), Ok(2)));
        assert!(matches!(read_bytes(&rw, &mut buf), Ok(2)));
        assert_eq!(&buf[..2], b"rw");

        let reader = path
            .reopen(O_RDONLY | O_NONBLOCK)
            .expect("O_RDONLY|O_NONBLOCK reopen must succeed");
        drop(rw);
        assert!(reader.poll().contains(IoEvents::HUP));
        assert!(matches!(read_bytes(&reader, &mut buf), Ok(0)));
    }
}

#[cfg(all(test, not(axtest)))]
#[test]
fn anonymous_pipe_reports_enfile_on_ring_allocation_failure() {
    let layout =
        core::alloc::Layout::array::<PipeBuffer>(RING_BUFFER_INIT_SIZE / PIPE_BUF).unwrap();
    let (result, rejected, balance) =
        crate::host_alloc::with_allocation_failure(layout, || Pipe::new_owned((0, 0)));
    assert!(rejected, "the initial ring allocation must actually fail");
    assert!(matches!(result, Err(error) if error.linux_errno() == crate::Errno::ENFILE));
    assert_eq!(balance, 0, "failed pipe creation leaked an allocation");
}
