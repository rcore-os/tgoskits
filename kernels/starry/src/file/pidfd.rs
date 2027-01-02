use alloc::{borrow::Cow, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};

use axpoll::{IoEvents, Query, Readiness};

use crate::{
    StarryError, StarryResult,
    file::{FileLike, StatfsIdentity},
    task::{PidIdentity, ProcessData, Thread, TidNumber},
};

pub struct PidFd {
    /// Stable generation addressed by this fd (TID for thread pidfds).
    identity: Arc<PidIdentity>,
    /// Stable thread-group generation used by process-scoped operations.
    process_identity: Arc<PidIdentity>,
    tid: Option<TidNumber>,

    non_blocking: AtomicBool,
    epoll_links: crate::file::EpollLinks,
}
impl PidFd {
    pub(crate) fn new_process(identity: Arc<PidIdentity>) -> Self {
        Self {
            process_identity: identity.clone(),
            identity,
            tid: None,

            non_blocking: AtomicBool::new(false),
            epoll_links: crate::file::EpollLinks::new(),
        }
    }

    pub(crate) fn new_thread(identity: Arc<PidIdentity>, thread: &Thread, tid: TidNumber) -> Self {
        Self {
            process_identity: thread.proc_data.identity(),
            identity,
            tid: Some(tid),

            non_blocking: AtomicBool::new(false),
            epoll_links: crate::file::EpollLinks::new(),
        }
    }

    /// Creates a thread pidfd after its runtime task link detached.
    pub(crate) fn new_detached_thread(
        identity: Arc<PidIdentity>,
        process_identity: Arc<PidIdentity>,
        tid: TidNumber,
    ) -> Self {
        Self {
            process_identity,
            identity,
            tid: Some(tid),
            non_blocking: AtomicBool::new(false),
            epoll_links: crate::file::EpollLinks::new(),
        }
    }

    pub fn is_thread(&self) -> bool {
        self.tid.is_some()
    }

    pub(crate) fn identity(&self) -> Arc<PidIdentity> {
        self.identity.clone()
    }

    pub(crate) fn process_identity(&self) -> Arc<PidIdentity> {
        self.process_identity.clone()
    }

    pub(crate) fn is_zombie(&self) -> bool {
        self.identity.is_zombie()
    }

    /// Resolves a live thread-scoped pidfd target (including a process pidfd's
    /// thread-group leader for `PIDFD_SIGNAL_THREAD`).
    pub fn signal_thread(&self) -> StarryResult<crate::task::UserTaskRef> {
        if self.identity.thread_pidfd_exited() {
            return Err(StarryError::NoSuchProcess);
        }
        self.identity.live_task().ok_or(StarryError::NoSuchProcess)
    }

    pub fn process_data(&self) -> StarryResult<Arc<ProcessData>> {
        // For threads, the pidfd is invalid once the thread exits, even if its
        // process is still alive.
        if self.is_thread() && self.identity.thread_pidfd_exited() {
            return Err(StarryError::NoSuchProcess);
        }
        self.process_identity
            .live_data()
            .ok_or(StarryError::NoSuchProcess)
    }
}
impl FileLike for PidFd {
    fn epoll_links(&self) -> Option<&crate::file::EpollLinks> {
        Some(&self.epoll_links)
    }

    fn open_flags(&self) -> u32 {
        linux_raw_sys::general::O_RDWR
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(linux_raw_sys::general::PID_FS_MAGIC))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[pidfd]".into()
    }

    fn set_nonblocking(&self, nonblocking: bool) -> StarryResult {
        self.non_blocking.store(nonblocking, Ordering::Release);
        Ok(())
    }

    fn nonblocking(&self) -> bool {
        self.non_blocking.load(Ordering::Acquire)
    }
}

impl Readiness for PidFd {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        if q.is_registering() {
            let source = if self.is_thread() {
                self.identity.thread_pidfd_exit_event()
            } else {
                self.identity.process_exit_event()
            };
            q.watch(&source, IoEvents::IN | IoEvents::RDNORM | IoEvents::HUP);
        }
        if self.is_thread() {
            self.identity.thread_pidfd_poll_events()
        } else {
            self.identity.process_poll_events()
        }
    }
}
