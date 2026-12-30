use alloc::{borrow::Cow, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use axpoll::{IoEvents, Query, Readiness, Source};

use crate::{
    StarryError, StarryResult,
    file::{FileLike, IoDst, IoSrc, StatfsIdentity},
    task::{
        current_user_task,
        future::{block_on_user, poll_io},
    },
};

pub struct EventFd {
    epoll_links: crate::file::EpollLinks,
    count: AtomicU64,
    semaphore: bool,
    non_blocking: AtomicBool,
    source: Source,
    #[cfg(all(test, axtest))]
    reader_armed: AtomicBool,
}

impl EventFd {
    pub fn new(initval: u64, semaphore: bool) -> Arc<Self> {
        Arc::new(Self {
            epoll_links: crate::file::EpollLinks::new(),
            count: AtomicU64::new(initval),
            semaphore,
            non_blocking: AtomicBool::new(false),
            source: Source::new(),
            #[cfg(all(test, axtest))]
            reader_armed: AtomicBool::new(false),
        })
    }

    /// Publishes a completion using Linux eventfd_signal semantics.
    ///
    /// Unlike checked additions, a kernel completion may reach `u64::MAX`.
    /// That saturated state reports POLLERR until userspace consumes it; the
    /// completion must not be discarded merely because userspace filled the
    /// counter. Call only from task/deferred context for poll fan-out.
    #[cfg(feature = "graphics")]
    pub(crate) fn signal_kernel_saturating(&self, value: u64) {
        if value == 0 {
            return;
        }
        let previous = self
            .count
            .try_update(Ordering::Release, Ordering::Relaxed, |count| {
                Some(count.saturating_add(value))
            })
            .expect("saturating eventfd update always has a new value");
        let mut events = IoEvents::IN;
        events.set(IoEvents::ERR, previous.saturating_add(value) == u64::MAX);
        self.source.notify(events);
    }

    /// Adds to the counter from a kernel producer without user-task signal semantics.
    ///
    /// This path never waits for counter space. It is intended for completion
    /// producers such as Linux AIO workers, which must not impersonate the
    /// submitting user thread or inherit its interruption state.
    pub(crate) fn signal_kernel(&self, value: u64) -> StarryResult<()> {
        if value == u64::MAX {
            return Err(crate::StarryError::InvalidInput);
        }
        if value != 0 {
            self.count
                .try_update(Ordering::Release, Ordering::Acquire, |count| {
                    count.checked_add(value).filter(|&next| next != u64::MAX)
                })
                .map_err(|_| crate::StarryError::WouldBlock)?;
            self.source.notify(IoEvents::IN);
        }
        Ok(())
    }
}

impl FileLike for EventFd {
    fn epoll_links(&self) -> Option<&crate::file::EpollLinks> {
        Some(&self.epoll_links)
    }

    fn open_flags(&self) -> u32 {
        linux_raw_sys::general::O_RDWR
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        Ok(())
    }

    fn validate_write_len(&self, len: usize) -> StarryResult {
        if len != size_of::<u64>() {
            return Err(StarryError::InvalidInput);
        }
        Ok(())
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        if dst.remaining_mut() < size_of::<u64>() {
            return Err(StarryError::InvalidInput);
        }

        let task = current_user_task();
        block_on_user(
            &task,
            poll_io(self, IoEvents::IN, self.nonblocking(), || {
                let result = self
                    .count
                    .try_update(Ordering::Release, Ordering::Acquire, |count| {
                        if count > 0 {
                            let dec = if self.semaphore { 1 } else { count };
                            Some(count - dec)
                        } else {
                            None
                        }
                    });
                match result {
                    Ok(count) => {
                        let value = if self.semaphore { 1 } else { count };
                        // Space is committed even if the userspace copy faults.
                        self.source.notify(IoEvents::OUT);
                        dst.write(&value.to_ne_bytes())?;
                        Ok(size_of::<u64>())
                    }
                    Err(_) => Err(crate::StarryError::WouldBlock),
                }
            }),
        )
        .into_result()?
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        if src.remaining() < size_of::<u64>() {
            return Err(StarryError::InvalidInput);
        }

        let mut value = [0; size_of::<u64>()];
        src.read(&mut value)?;
        let value = u64::from_ne_bytes(value);
        if value == u64::MAX {
            return Err(StarryError::InvalidInput);
        }

        let task = current_user_task();
        block_on_user(
            &task,
            poll_io(self, IoEvents::OUT, self.nonblocking(), || {
                self.signal_kernel(value).map(|()| size_of::<u64>())
            }),
        )
        .into_result()?
    }

    fn nonblocking(&self) -> bool {
        self.non_blocking.load(Ordering::Acquire)
    }

    fn set_nonblocking(&self, non_blocking: bool) -> StarryResult {
        self.non_blocking.store(non_blocking, Ordering::Release);
        Ok(())
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[eventfd]".into()
    }
}

impl Readiness for EventFd {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        q.watch(&self.source, IoEvents::IN | IoEvents::OUT | IoEvents::ERR);
        #[cfg(all(test, axtest))]
        if q.is_registering() && q.interests().contains(IoEvents::IN) {
            self.reader_armed.store(true, Ordering::Release);
        }
        let mut events = IoEvents::empty();
        let count = self.count.load(Ordering::Acquire);
        events.set(IoEvents::IN, count > 0);
        events.set(IoEvents::ERR, count == u64::MAX);
        events.set(IoEvents::OUT, u64::MAX - 1 > count);
        events
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use super::{Arc, EventFd, FileLike, Ordering};
    use crate::file::pipe::tests::IoWorker;

    #[axtest::axtest]
    fn one_semaphore_write_releases_two_parked_readers() {
        let event = EventFd::new(0, true);
        let first = park_reader(&event);
        let second = park_reader(&event);
        IoWorker::exercise_pair(first, second, || {
            IoWorker::spawn(move || {
                let bytes = 2u64.to_ne_bytes();
                matches!(event.write(&mut bytes.as_slice()), Ok(8))
            })
            .finish()
        });
    }

    fn park_reader(event: &Arc<EventFd>) -> IoWorker {
        event.reader_armed.store(false, Ordering::Release);
        let input = event.clone();
        let worker = IoWorker::spawn(move || {
            let mut bytes = [0; 8];
            matches!(input.read(&mut bytes.as_mut_slice()), Ok(8)) && u64::from_ne_bytes(bytes) == 1
        });
        worker.await_park(&event.reader_armed)
    }
}
