use alloc::{borrow::Cow, collections::VecDeque, format, sync::Arc};
use core::{
    cell::Cell,
    mem,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use ax_memory_addr::PAGE_SIZE_4K;
use ax_std::os::arceos::task::sync::{
    WaitQueue, WaitQueueRegistration, WaitQueueWakeOutcome, WaitQueueWakeToken,
    wait_until_registered,
};
use axpoll::{IoEvents, Notify, Query, Readiness, Receipt, Role, Source, Subscription};
use linux_raw_sys::{
    general::{O_RDONLY, O_RDWR, O_WRONLY, PIPEFS_MAGIC, S_IFIFO},
    ioctl::FIONREAD,
};
use ringbuf::{
    HeapRb,
    traits::{Observer, Raw},
};

use super::{File, FileLike, InodeKey, Kstat, StatfsIdentity};
use crate::{
    StarryError, StarryResult,
    file::{IoDst, IoSrc},
    mm::VmMutPtr,
    signal::{SignalInfo, Signo},
    sync::{Mutex, RawSpinLock},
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
    #[cfg(all(test, axtest))]
    reader_armed: AtomicBool,
    wait_rx: Source,
    wait_tx: Source,
    pseudo_edgetrigger: AtomicBool,
    open_wait: WaitQueue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PipeReadiness(u64);

struct PipeState {
    buffer: HeapRb<u8>,
    buffers: VecDeque<PipeBuffer>,
    readers: usize,
    writers: usize,
    reader_generation: u64,
    writer_generation: u64,
}

struct PipeBuffer {
    offset: usize,
    length: usize,
}

impl PipeBuffer {
    fn new(length: usize) -> Self {
        debug_assert!((1..=PIPE_BUF).contains(&length));
        Self { offset: 0, length }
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

impl Shared {
    fn new(state: PipeState, anonymous_inode: Option<AnonymousPipeInode>) -> Self {
        let readiness = state.readiness();
        Self {
            anonymous_inode,
            state: Mutex::new(state),
            readiness: AtomicU64::new(readiness.0),
            #[cfg(all(test, axtest))]
            reader_armed: AtomicBool::new(false),
            wait_rx: Source::new(),
            wait_tx: Source::new(),
            pseudo_edgetrigger: AtomicBool::new(false),
            open_wait: WaitQueue::new(),
        }
    }

    fn readiness(&self) -> PipeReadiness {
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
        // source, so poll and blocking predicates observe one coherent mask.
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
            buffer: HeapRb::new(capacity),
            buffers: VecDeque::new(),
            readers: 1,
            writers: 1,
            reader_generation: 1,
            writer_generation: 1,
        }
    }

    fn has_free_buffer(&self) -> bool {
        self.buffers.len() < self.buffer.capacity().get() / PIPE_BUF
    }

    fn can_merge(&self, bytes: usize) -> bool {
        self.buffers
            .back()
            .is_some_and(|buffer| buffer.can_merge(bytes))
    }

    fn readiness(&self) -> PipeReadiness {
        let mut readiness = 0;
        if !self.buffer.is_empty() {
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

    fn copy_from(&mut self, src: &mut IoSrc, limit: usize) -> StarryResult<usize> {
        // Publish this chunk only after both reads succeed. A source fault may
        // consume input bytes, but must not expose a partial chunk to readers.
        let (left, right) = self.buffer.vacant_slices_mut();
        let left_limit = left.len().min(limit);
        // `left` covers vacant ring storage and the following `read` initializes
        // exactly the returned prefix before the write index is advanced.
        let left = unsafe { left.assume_init_mut() };
        let mut copied = src.read(&mut left[..left_limit])?;
        if copied == left_limit && copied < limit {
            let right_limit = right.len().min(limit - copied);
            // The same vacant-storage contract applies to the wrapped slice.
            let right = unsafe { right.assume_init_mut() };
            copied += src.read(&mut right[..right_limit])?;
        }
        // Both reads initialized the first `copied` bytes across the two vacant
        // slices, and neither slice aliases occupied ring contents.
        unsafe { self.buffer.advance_write_index(copied) };
        Ok(copied)
    }

    fn merge_from(&mut self, src: &mut IoSrc, bytes: usize) -> StarryResult<usize> {
        debug_assert!(self.can_merge(bytes));
        let copied = self.copy_from(src, bytes)?;
        self.buffers
            .back_mut()
            .expect("merge requires an existing pipe buffer")
            .length += copied;
        Ok(copied)
    }

    fn append_from(&mut self, src: &mut IoSrc) -> StarryResult<usize> {
        debug_assert!(self.has_free_buffer());
        let limit = src.remaining().min(PIPE_BUF);
        let copied = self.copy_from(src, limit)?;
        if copied > 0 {
            self.buffers.push_back(PipeBuffer::new(copied));
        }
        Ok(copied)
    }

    fn consume(&mut self, mut bytes: usize) {
        while bytes > 0 {
            let front = self
                .buffers
                .front_mut()
                .expect("pipe bytes require a pipe buffer");
            let consumed = bytes.min(front.length);
            front.consume(consumed);
            bytes -= consumed;
            if front.length == 0 {
                self.buffers.pop_front();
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
    epoll_links: crate::file::EpollLinks,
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
        super::release_ofd_flock_on_drop(self);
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
            notify_pipe(
                &self.shared.wait_tx,
                IoEvents::ERR | WRITE_EVENTS,
                false,
                true,
            );
        }
        if wake_readers {
            notify_pipe(
                &self.shared.wait_rx,
                IoEvents::HUP | READ_EVENTS,
                false,
                true,
            );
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
            epoll_links: crate::file::EpollLinks::new(),
            access: PipeAccess::Read,
            shared: shared.clone(),
            non_blocking: AtomicBool::new(false),
            append: AtomicBool::new(false),
            named: None,
            initial_writer_generation: None,
        };
        let write_end = Pipe {
            epoll_links: crate::file::EpollLinks::new(),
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
        self.shared.state.lock().buffer.capacity().get()
    }

    pub fn resize(&self, new_size: usize) -> StarryResult<()> {
        let new_size = rounded_pipe_size(new_size)?;

        let expanded = self.shared.update_state(|state| -> StarryResult<bool> {
            let old_size = state.buffer.capacity().get();
            if new_size == old_size {
                return Ok(false);
            }
            if new_size / PIPE_BUF < state.buffers.len() {
                return Err(StarryError::ResourceBusy);
            }
            let mut old_buffer = mem::replace(
                &mut state.buffer,
                HeapRb::try_new(new_size).map_err(|_| StarryError::NoMemory)?,
            );
            let (left, right) = old_buffer.as_slices();
            let copied = state.buffer.push_slice(left) + state.buffer.push_slice(right);
            debug_assert_eq!(copied, left.len() + right.len());
            Ok(new_size > old_size)
        })?;

        if expanded {
            // Newly freed capacity is visible before waking writers.
            notify_pipe(&self.shared.wait_tx, WRITE_EVENTS, false, false);
        }
        Ok(())
    }

    fn wake_readers_before_write_wait(&self, was_empty: bool) {
        if was_empty {
            #[cfg(feature = "qperf-metrics")]
            PIPE_WRITE_READER_WAKES_BEFORE_WAIT.fetch_add(1, Ordering::Relaxed);
            notify_pipe(&self.shared.wait_rx, READ_EVENTS, true, false);
        }
    }

    fn finish_write_wakes(&self, was_empty: bool, wake_next_writer: bool) {
        let readiness = self.shared.readiness();
        if was_empty || self.shared.pseudo_edgetrigger.load(Ordering::Acquire) {
            #[cfg(feature = "qperf-metrics")]
            PIPE_WRITE_READER_WAKES_FINAL.fetch_add(1, Ordering::Relaxed);
            notify_pipe(&self.shared.wait_rx, READ_EVENTS, true, false);
        }
        if wake_next_writer && readiness.contains(PipeReadiness::SPACE_AVAILABLE) {
            #[cfg(feature = "qperf-metrics")]
            PIPE_WRITE_WRITER_WAKES_FINAL.fetch_add(1, Ordering::Relaxed);
            notify_pipe(&self.shared.wait_tx, WRITE_EVENTS, true, false);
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
                        was_empty = state.buffer.is_empty();
                        refresh_was_empty_after_wait = false;
                    }
                    if state.readers == 0 {
                        return Ok(WriteStep::Closed);
                    }
                    if sample_initial_was_empty {
                        was_empty = state.buffer.is_empty();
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
            if let Err(error) = wait_for_pipe(
                &self.shared.wait_tx,
                WRITE_EVENTS,
                #[cfg(all(test, axtest))]
                None,
                || self.shared.readiness().write_wait_ready() || task.interrupted(),
            ) {
                self.finish_write_wakes(was_empty, wake_next_writer);
                return if total_written > 0 {
                    Ok(total_written)
                } else {
                    Err(error)
                };
            }
            refresh_was_empty_after_wait = true;
            wake_next_writer = true;
        }
    }

    #[cfg(all(test, axtest))]
    fn duplicate_read_end_for_test(&self) -> Pipe {
        assert!(self.is_read());
        self.shared.update_state(|state| state.readers += 1);
        Pipe {
            epoll_links: crate::file::EpollLinks::new(),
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
            epoll_links: crate::file::EpollLinks::new(),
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

impl PipeState {
    fn try_empty() -> Result<Self, ringbuf::CreateError> {
        Ok(Self {
            buffer: HeapRb::try_new(RING_BUFFER_INIT_SIZE)?,
            buffers: VecDeque::new(),
            readers: 0,
            writers: 0,
            reader_generation: 0,
            writer_generation: 0,
        })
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

    read_end.readiness().contains(IoEvents::HUP)
        && second_reader.readiness().contains(IoEvents::HUP)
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
            && state.buffer.occupied_len() == initial.len()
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
        unsafe { state.buffer.advance_read_index(1000) };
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
        let data_is_ready = read_end.readiness().contains(IoEvents::IN);
        let full_pipe_is_not_writable = !write_end.readiness().contains(IoEvents::OUT);
        let expanded = write_end.resize(2 * PIPE_BUF).is_ok();
        let expanded_pipe_is_writable = write_end.readiness().contains(IoEvents::OUT);

        let mut output = [0; PIPE_BUF];
        let mut dst: &mut [u8] = &mut output;
        let read = read_end.read(&mut dst as &mut dyn super::WriteBuf);
        let drained_pipe_is_not_readable = !read_end.readiness().contains(IoEvents::IN);
        drop(read_end);
        let closed_reader_is_visible = write_end.readiness().contains(IoEvents::ERR);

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

impl FileLike for Pipe {
    fn epoll_links(&self) -> Option<&crate::file::EpollLinks> {
        Some(&self.epoll_links)
    }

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
        if !self.is_read() {
            return Err(StarryError::BadFileDescriptor);
        }
        if dst.is_full() {
            return Ok(0);
        }
        #[cfg(feature = "qperf-metrics")]
        PIPE_READ_CALLS.fetch_add(1, Ordering::Relaxed);

        let mut operation = |selected_for_handoff: bool| {
            let (read, writers, wake_writers, wake_next_reader) =
                self.shared
                    .update_state(|state| -> StarryResult<(usize, usize, bool, bool)> {
                        let was_full = !state.has_free_buffer();
                        let (left, right) = state.buffer.as_slices();
                        let mut count = dst.write(left)?;
                        if count >= left.len() {
                            count += dst.write(right)?;
                        }
                        unsafe { state.buffer.advance_read_index(count) };
                        state.consume(count);
                        Ok((
                            count,
                            state.writers,
                            count > 0 && was_full && state.has_free_buffer(),
                            count > 0 && selected_for_handoff && !state.buffer.is_empty(),
                        ))
                    })?;
            if read > 0 {
                #[cfg(feature = "qperf-metrics")]
                PIPE_READ_BYTES.fetch_add(read as u64, Ordering::Relaxed);
                if wake_writers {
                    // Pipe capacity was freed before waking writers.
                    notify_pipe(&self.shared.wait_tx, WRITE_EVENTS, true, false);
                }
                if wake_next_reader {
                    // A selected reader transfers remaining data to the next
                    // exclusive waiter.
                    notify_pipe(&self.shared.wait_rx, READ_EVENTS, true, false);
                }
                Ok(read)
            } else if writers == 0 {
                Ok(0)
            } else {
                Err(StarryError::WouldBlock)
            }
        };

        let mut selected_for_handoff = false;
        let mut wait_recorded = false;
        let mut task = None;
        loop {
            match operation(selected_for_handoff) {
                Ok(result) => return Ok(result),
                Err(error) if error.is_would_block() && self.nonblocking() => return Err(error),
                Err(error) if error.is_would_block() => {}
                Err(error) => {
                    if selected_for_handoff
                        && self
                            .shared
                            .readiness()
                            .contains(PipeReadiness::DATA_AVAILABLE)
                    {
                        notify_pipe(&self.shared.wait_rx, READ_EVENTS, true, false);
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
            wait_for_pipe(
                &self.shared.wait_rx,
                READ_EVENTS,
                #[cfg(all(test, axtest))]
                Some(&self.shared.reader_armed),
                || self.shared.readiness().read_wait_ready() || task.interrupted(),
            )?;
            selected_for_handoff = true;
        }
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        let result = self.write_with_broken_pipe_handler(src, raise_pipe);
        if let Ok(bytes) = result
            && bytes > 0
            && let Some(file) = self.named_file()
        {
            super::inotify::notify_modify_location(file.inner().location());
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
                (arg as *mut u32).vm_write(
                    current,
                    self.shared.state.lock().buffer.occupied_len() as u32,
                )?;
                Ok(0)
            }
            _ => Err(StarryError::NotATty),
        }
    }
}

impl Readiness for Pipe {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        if self.is_read() {
            // Linux pipe_poll sets this sticky hint only for the read end,
            // including a MOD that first requests ET without registering.
            if q.edge_triggered() && !self.shared.pseudo_edgetrigger.load(Ordering::Relaxed) {
                self.shared
                    .pseudo_edgetrigger
                    .store(true, Ordering::Release);
            }
            q.watch(&self.shared.wait_rx, READ_EVENTS | IoEvents::HUP);
        }
        if self.is_write() {
            q.watch(&self.shared.wait_tx, WRITE_EVENTS | IoEvents::ERR);
        }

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
}

const READ_EVENTS: IoEvents = IoEvents::IN.union(IoEvents::RDNORM);
const WRITE_EVENTS: IoEvents = IoEvents::OUT.union(IoEvents::WRNORM);

fn notify_pipe(source: &Source, events: IoEvents, sync: bool, all: bool) {
    let stats = source.notify_stats(events, sync, all);
    #[cfg(not(feature = "qperf-metrics"))]
    let _ = stats;
    #[cfg(feature = "qperf-metrics")]
    {
        PIPE_WAKE_CALLS.fetch_add(1, Ordering::Relaxed);
        PIPE_WAKE_SHARED_MATCHES.fetch_add(stats.shared as u64, Ordering::Relaxed);
        PIPE_WAKE_POLL_DELIVERED.fetch_add(stats.exclusive_observers as u64, Ordering::Relaxed);
        PIPE_WAKE_DIRECT_DELIVERED.fetch_add(stats.consumers as u64, Ordering::Relaxed);
        // The old exclusive queue covered both competing roles. Neither
        // shared fan-out nor a failed token delivery counts as a match.
        if stats.exclusive_observers == 0 && stats.consumers == 0 {
            PIPE_WAKE_NO_EXCLUSIVE_MATCH.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Each park attempt owns a fresh endpoint. Late callbacks can only reach
/// that generation's token, never a subsequent attempt by the same task.
fn wait_for_pipe(
    source: &Source,
    events: IoEvents,
    #[cfg(all(test, axtest))] registration: Option<&AtomicBool>,
    ready: impl Fn() -> bool,
) -> StarryResult<()> {
    if ready() {
        return Ok(());
    }
    let failed = Cell::new(false);
    wait_until_registered(
        || failed.get() || ready(),
        || {
            // Subscribe while still Running. After Parking, only bind the
            // exact token under a short lock and move the lease to ax-task.
            let attempt = PipeConsumer::subscribe(source, events);
            failed.set(attempt.is_none());
            attempt
        },
        |attempt, token| {
            let (consumer, lease) = attempt.take().expect("successful pipe subscription");
            let armed = {
                let mut slot = consumer.slot.lock_irqsave();
                if matches!(*slot, ConsumerSlot::Pending) {
                    *slot = ConsumerSlot::Armed(token);
                    true
                } else {
                    false
                }
            };
            if armed {
                #[cfg(all(test, axtest))]
                if let Some(registration) = registration {
                    registration.store(true, Ordering::Release);
                }
                WaitQueueRegistration::Armed((consumer, lease))
            } else {
                #[cfg(feature = "qperf-metrics")]
                PIPE_WAIT_REGISTRATION_RACES.fetch_add(1, Ordering::Relaxed);
                WaitQueueRegistration::Retry((consumer, lease))
            }
        },
    );
    if failed.get() && !ready() {
        return Err(StarryError::NoMemory);
    }
    Ok(())
}

struct PipeConsumer {
    slot: RawSpinLock<ConsumerSlot>,
}

enum ConsumerSlot {
    Pending,
    Crossed,
    Armed(WaitQueueWakeToken),
}

impl PipeConsumer {
    fn subscribe(source: &Source, events: IoEvents) -> Option<(Arc<Self>, Subscription)> {
        let consumer = Arc::try_new(Self {
            slot: RawSpinLock::new(ConsumerSlot::Pending),
        })
        .ok()?;
        let lease = source
            .subscribe(events, Role::Consumer, consumer.clone())
            .ok()?;
        #[cfg(feature = "qperf-metrics")]
        PIPE_WAIT_REGISTRATIONS.fetch_add(1, Ordering::Relaxed);
        Some((consumer, lease))
    }
}

impl Notify for PipeConsumer {
    fn notify(&self, _: IoEvents, sync: bool) -> Receipt {
        let token = {
            let mut slot = self.slot.lock_irqsave();
            let ConsumerSlot::Armed(token) = &*slot else {
                // The predicate will be rechecked. Do not spend the quota
                // before the scheduler has published an exact park token.
                *slot = ConsumerSlot::Crossed;
                return Receipt::Stale;
            };
            token.clone()
        };
        // Neither the source nor the endpoint lock spans scheduler calls.
        // Retry a transient owner change once before yielding. Keep the same
        // generation so cancellation can return this quota to the source.
        let mut retried = false;
        loop {
            #[cfg(feature = "qperf-metrics")]
            PIPE_WAKE_DIRECT_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            let result = if sync {
                token.notify_sync()
            } else {
                token.notify()
            };
            match result {
                WaitQueueWakeOutcome::Delivered => return Receipt::Delivered,
                WaitQueueWakeOutcome::Retry => {
                    #[cfg(feature = "qperf-metrics")]
                    PIPE_WAKE_DIRECT_RETRY.fetch_add(1, Ordering::Relaxed);
                    if retried {
                        ax_std::os::arceos::task::thread::current::yield_current_cpu()
                            .expect("pipe notifications require schedulable task context");
                    }
                    retried = true;
                }
                WaitQueueWakeOutcome::Stale => {
                    #[cfg(feature = "qperf-metrics")]
                    PIPE_WAKE_DIRECT_STALE.fetch_add(1, Ordering::Relaxed);
                    return Receipt::Stale;
                }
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
pub(super) mod tests {
    use alloc::sync::Arc;
    use core::{
        future::poll_fn,
        pin::pin,
        sync::atomic::{AtomicBool, Ordering},
    };

    use ax_std::os::arceos::task::thread::ThreadState;
    use axpoll::Readiness;
    use linux_raw_sys::general::{
        O_ACCMODE, O_APPEND, O_DIRECT, O_NONBLOCK, O_RDONLY, O_RDWR, O_WRONLY,
    };
    use ringbuf::traits::Raw;

    use super::{FileLike, IoEvents, PIPE_BUF, Pipe, PipeState, StarryError};
    use crate::{
        file::epoll::{Epoll, EpollEvent, EpollFlags},
        task::{
            PidReservation, UserTaskRef, UserThreadOptions, current_user_task,
            future::block_on_user, new_test_user_thread, prepare_user_thread, yield_now,
        },
    };

    #[axtest::axtest]
    fn only_read_end_et_enables_per_write_wakes_including_mod() {
        let (read, write) = Pipe::new();
        let read = Arc::new(read);
        let input: Arc<dyn FileLike> = read.clone();
        let output: Arc<dyn FileLike> = Arc::new(write);
        let epoll = Epoll::new();
        let event = |events| EpollEvent {
            events,
            user_data: 1,
        };
        epoll
            .add_file(1, &output, event(IoEvents::OUT), EpollFlags::EDGE_TRIGGER)
            .unwrap();
        epoll
            .add_file(2, &input, event(IoEvents::IN), EpollFlags::empty())
            .unwrap();
        assert!(!read.shared.pseudo_edgetrigger.load(Ordering::Acquire));
        epoll
            .modify_file(2, &input, event(IoEvents::IN), EpollFlags::EDGE_TRIGGER)
            .unwrap();
        assert!(read.shared.pseudo_edgetrigger.load(Ordering::Acquire));
        epoll.delete_file(2, &input).unwrap();
        assert!(read.shared.pseudo_edgetrigger.load(Ordering::Acquire));
    }

    #[axtest::axtest]
    fn exclusive_epoll_and_direct_reader_both_wake_in_either_order() {
        for observer_first in [true, false] {
            let (read, write) = Pipe::new();
            let read = Arc::new(read);
            let (first, second) = if observer_first {
                (park_observer(&read), park_reader(&read))
            } else {
                (park_reader(&read), park_observer(&read))
            };
            IoWorker::exercise_pair(first, second, || matches!(write_bytes(&write, b"x"), Ok(1)));
        }
    }

    fn park_observer(read: &Arc<Pipe>) -> IoWorker {
        let epoll = Epoll::new();
        let file: Arc<dyn FileLike> = read.clone();
        let event = EpollEvent {
            events: IoEvents::IN,
            user_data: 1,
        };
        epoll
            .add_file(1, &file, event, EpollFlags::EXCLUSIVE)
            .unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let published = armed.clone();
        let worker = IoWorker::spawn(move || {
            // A later scan can legitimately find the byte already consumed.
            // Observe the actual epoll wake, not a second readiness snapshot.
            let mut waiter = epoll.waiter();
            let result = {
                let mut wait = pin!(waiter.wait());
                block_on_user(
                    &current_user_task(),
                    poll_fn(|cx| {
                        let result = wait.as_mut().poll(cx);
                        if result.is_pending() {
                            published.store(true, Ordering::Release);
                        }
                        result
                    }),
                )
            };
            matches!(result.into_result(), Ok(Ok(()))) && waiter.withdraw()
        });
        worker.await_park(&armed)
    }

    fn park_reader(read: &Arc<Pipe>) -> IoWorker {
        let pipe = read.clone();
        let worker = IoWorker::spawn(move || {
            let mut byte = [0];
            matches!(read_bytes(&pipe, &mut byte), Ok(1)) && byte == *b"x"
        });
        worker.await_park(&read.shared.reader_armed)
    }

    /// Each worker owns its PID until join; no shared scheduler probes.
    pub(in crate::file) struct IoWorker {
        task: UserTaskRef,
        _reservation: PidReservation,
        success: Arc<AtomicBool>,
        parked: bool,
    }

    impl IoWorker {
        pub(in crate::file) fn exercise_pair(
            first: Self,
            second: Self,
            write: impl FnOnce() -> bool,
        ) {
            let parked = first.parked && second.parked;
            let wrote = parked && write();
            if !wrote {
                first.task.interrupt();
                second.task.interrupt();
            }
            let first_ok = first.finish();
            let second_ok = second.finish();
            assert!(
                wrote && first_ok && second_ok,
                "parked={parked}, write={wrote}, first={first_ok}, second={second_ok}"
            );
        }

        pub(in crate::file) fn spawn(operation: impl FnOnce() -> bool + Send + 'static) -> Self {
            let (reservation, thread) = new_test_user_thread(scope_local::Scope::new());
            let success = Arc::new(AtomicBool::new(false));
            let result = success.clone();
            let task = prepare_user_thread(
                move || result.store(operation(), Ordering::Release),
                thread,
                UserThreadOptions::new("readiness-io").unwrap(),
            )
            .unwrap()
            .stage()
            .unwrap()
            .activate();
            Self {
                task,
                _reservation: reservation,
                success,
                parked: false,
            }
        }

        pub(in crate::file) fn await_park(mut self, registered: &AtomicBool) -> Self {
            self.parked = Self::wait_until(|| {
                registered.load(Ordering::Acquire) && self.task.state() == ThreadState::Blocked
            });
            self
        }

        pub(in crate::file) fn finish(self) -> bool {
            let exited = Self::wait_until(|| self.task.state() == ThreadState::Exited);
            if !exited {
                self.task.interrupt();
                assert!(
                    Self::wait_until(|| self.task.state() == ThreadState::Exited),
                    "AXTEST_SUITE_FAIL: interrupted I/O worker did not exit"
                );
            }
            let code = self.task.join();
            exited && code == 0 && self.success.load(Ordering::Acquire)
        }

        fn wait_until(ready: impl Fn() -> bool) -> bool {
            let deadline = ax_time::monotonic_time_nanos() + 2_000_000_000;
            while !ready() {
                if ax_time::monotonic_time_nanos() >= deadline {
                    return false;
                }
                yield_now();
            }
            true
        }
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
        unsafe { state.buffer.advance_read_index(CONSUMED) };
        state.consume(CONSUMED);

        assert!(
            !state.can_merge(2000),
            "Linux pipe_buffer offset must remain part of the merge boundary after a partial read"
        );
    }

    #[axtest::axtest]
    fn pipe_resize_rounding_and_state_rules_hold() {
        assert!(super::pipe_resize_rounding_and_state_rules_hold_for_test());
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
                .readiness()
                .contains(IoEvents::IN | IoEvents::HUP)
        );
        assert!(
            nonblocking_reader
                .readiness()
                .contains(IoEvents::IN | IoEvents::HUP),
            "anonymous pipe O_RDONLY|O_NONBLOCK reopen must not suppress POLLHUP"
        );

        let mut output = [0u8; 8];
        assert!(matches!(read_bytes(&blocking_reader, &mut output), Ok(5)));
        assert_eq!(&output[..5], payload);

        let blocking_events = blocking_reader.readiness();
        let nonblocking_events = nonblocking_reader.readiness();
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
                .readiness()
                .contains(IoEvents::ERR | IoEvents::OUT)
        );
        assert!(
            nonblocking_writer
                .readiness()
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
        assert!(reader.readiness().contains(IoEvents::HUP));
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
        assert!(writer.readiness().contains(IoEvents::ERR | IoEvents::OUT));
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
        let rw_initial = rw.readiness();
        assert!(rw_initial.contains(IoEvents::OUT));
        assert!(!rw_initial.contains(IoEvents::HUP) && !rw_initial.contains(IoEvents::ERR));
        assert!(matches!(write_bytes(&rw, b"ok"), Ok(2)));
        assert!(rw.readiness().contains(IoEvents::IN | IoEvents::OUT));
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
        assert!(read_end.readiness().contains(IoEvents::HUP));
        let mut buf = [0u8; 4];
        assert!(matches!(read_bytes(&read_end, &mut buf), Ok(0)));

        let revived_writer = path
            .reopen(O_WRONLY | O_NONBLOCK)
            .expect("reviving writer via reopen must succeed");
        let after_revive = read_end.readiness();
        assert!(!after_revive.contains(IoEvents::HUP));
        assert!(matches!(
            read_bytes(&read_end, &mut buf),
            Err(StarryError::WouldBlock)
        ));
        assert!(matches!(write_bytes(&revived_writer, b"hi"), Ok(2)));
        assert!(read_end.readiness().contains(IoEvents::IN));
        assert!(matches!(read_bytes(&read_end, &mut buf), Ok(2)));
        assert_eq!(&buf[..2], b"hi");

        drop(revived_writer);
        assert!(read_end.readiness().contains(IoEvents::HUP));
        assert!(matches!(read_bytes(&read_end, &mut buf), Ok(0)));
        drop(read_end);

        let (read_end, write_end) = Pipe::new();
        assert!(write_end.set_nonblocking(true).is_ok());
        let path = write_end.anonymous_path();

        drop(read_end);
        assert!(write_end.readiness().contains(IoEvents::ERR));
        assert!(matches!(
            write_bytes(&write_end, b"x"),
            Err(StarryError::BrokenPipe)
        ));

        let revived_reader = path
            .reopen(O_RDONLY | O_NONBLOCK)
            .expect("reviving reader via reopen must succeed");
        let writer_events = write_end.readiness();
        assert!(writer_events.contains(IoEvents::OUT) && !writer_events.contains(IoEvents::ERR));
        assert!(matches!(write_bytes(&write_end, b"ok"), Ok(2)));
        assert!(matches!(read_bytes(&revived_reader, &mut buf), Ok(2)));
        assert_eq!(&buf[..2], b"ok");

        drop(revived_reader);
        assert!(write_end.readiness().contains(IoEvents::ERR));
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
        let events = rw.readiness();
        assert!(events.contains(IoEvents::OUT | IoEvents::WRNORM));
        assert!(!events.intersects(IoEvents::IN | IoEvents::HUP | IoEvents::ERR));

        assert!(matches!(write_bytes(&rw, b"rw"), Ok(2)));
        assert!(matches!(read_bytes(&rw, &mut buf), Ok(2)));
        assert_eq!(&buf[..2], b"rw");

        let reader = path
            .reopen(O_RDONLY | O_NONBLOCK)
            .expect("O_RDONLY|O_NONBLOCK reopen must succeed");
        drop(rw);
        assert!(reader.readiness().contains(IoEvents::HUP));
        assert!(matches!(read_bytes(&reader, &mut buf), Ok(0)));
    }
}

#[cfg(all(test, not(axtest)))]
#[test]
fn anonymous_pipe_reports_enfile_on_ring_allocation_failure() {
    let layout = core::alloc::Layout::array::<u8>(RING_BUFFER_INIT_SIZE).unwrap();
    let (result, rejected, balance) =
        crate::host_alloc::with_allocation_failure(layout, || Pipe::new_owned((0, 0)));
    assert!(rejected, "the initial ring allocation must actually fail");
    assert!(matches!(result, Err(error) if error.linux_errno() == crate::Errno::ENFILE));
    assert_eq!(balance, 0, "failed pipe creation leaked an allocation");
}
