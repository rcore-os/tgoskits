//! `eventfd` implementation.
//!
//! An `eventfd` exposes a 64-bit counter as a file descriptor: reads return the
//! current counter and reset it to zero, writes add an 8-byte value to it.
//! Async I/O runtimes use it to wake a blocked `epoll_wait` (e.g. mio's
//! `Waker` creates one with `EFD_CLOEXEC | EFD_NONBLOCK` and writes `1` to
//! wake).

use alloc::sync::Arc;
use core::ffi::{c_int, c_uint};

use axpoll::{IoEvents, Query, Readiness, Source};

use super::fd_ops::{FileLike, add_file_like};
use crate::{PosixError, PosixResult, ctypes, sync::Mutex};

const EFD_SUPPORTED_FLAGS: u32 = ctypes::EFD_SEMAPHORE | ctypes::EFD_CLOEXEC | ctypes::EFD_NONBLOCK;

pub struct EventFd {
    source: Source,
    inner: Mutex<EventFdInner>,
}

struct EventFdInner {
    counter: u64,
    semaphore: bool,
    nonblocking: bool,
}

impl EventFd {
    pub fn new(initval: u32, semaphore: bool, nonblocking: bool) -> Self {
        Self {
            source: Source::new(),
            inner: Mutex::new(EventFdInner {
                counter: initval as u64,
                semaphore,
                nonblocking,
            }),
        }
    }
}

impl FileLike for EventFd {
    fn read(&self, buf: &mut [u8]) -> PosixResult<usize> {
        if buf.len() < 8 {
            return Err(PosixError::EINVAL);
        }
        self.transfer(IoEvents::IN, |inner| {
            if inner.counter == 0 {
                return false;
            }
            let value = if inner.semaphore {
                inner.counter -= 1;
                1
            } else {
                core::mem::take(&mut inner.counter)
            };
            buf[..8].copy_from_slice(&value.to_ne_bytes());
            true
        })
    }

    fn write(&self, buf: &[u8]) -> PosixResult<usize> {
        // Linux requires the write buffer to be exactly 8 bytes (fs/eventfd.c:
        // `if (count != sizeof(ucnt)) return -EINVAL;`). Unlike read, which
        // accepts any buffer of at least 8 bytes, a longer write fails too.
        if buf.len() != 8 {
            return Err(PosixError::EINVAL);
        }
        let value = u64::from_ne_bytes(buf[..8].try_into().unwrap());
        // A write of UINT64_MAX always fails with EINVAL (fs/eventfd.c).
        if value == u64::MAX {
            return Err(PosixError::EINVAL);
        }
        self.transfer(IoEvents::OUT, |inner| {
            if inner.counter >= u64::MAX - value {
                return false;
            }
            inner.counter += value;
            true
        })
    }

    fn stat(&self) -> PosixResult<ctypes::stat> {
        let st_mode = 0o100000 | 0o600u32; // S_IFREG | rw-------
        Ok(ctypes::stat {
            st_ino: 1,
            st_nlink: 1,
            st_mode,
            ..Default::default()
        })
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn core::any::Any + Send + Sync> {
        self
    }

    fn set_nonblocking(&self, nonblocking: bool) -> PosixResult {
        self.inner.lock().nonblocking = nonblocking;
        Ok(())
    }
}

impl EventFd {
    fn transfer(
        &self,
        interest: IoEvents,
        mut transfer: impl FnMut(&mut EventFdInner) -> bool,
    ) -> PosixResult<usize> {
        super::wait::until(
            None,
            interest,
            |q| q.watch(&self.source, interest),
            || {
                let mut inner = self.inner.lock();
                if !transfer(&mut inner) {
                    return if inner.nonblocking {
                        Err(PosixError::EAGAIN)
                    } else {
                        Ok(None)
                    };
                }
                drop(inner);
                // Even a write to a nonempty counter is a new read wake.
                self.source.notify(if interest == IoEvents::IN {
                    IoEvents::OUT | IoEvents::WRNORM
                } else {
                    IoEvents::IN | IoEvents::RDNORM
                });
                Ok(Some(8))
            },
        )
    }
}

impl Readiness for EventFd {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        let read = IoEvents::IN | IoEvents::RDNORM;
        let write = IoEvents::OUT | IoEvents::WRNORM;
        q.watch(&self.source, read | write);
        let count = self.inner.lock().counter;
        let mut ready = IoEvents::empty();
        ready.set(read, count > 0);
        ready.set(write, count < u64::MAX - 1);
        ready
    }
}

/// Create a file descriptor for event notification.
pub fn sys_eventfd(initval: c_uint, flags: c_int) -> c_int {
    debug!("sys_eventfd <= initval: {initval} flags: {flags:#x}");
    syscall_body!(sys_eventfd, {
        let flags = flags as u32;
        if flags & !EFD_SUPPORTED_FLAGS != 0 {
            return Err(PosixError::EINVAL);
        }
        // `EFD_CLOEXEC` is validated above but deliberately not stored: ArceOS
        // has no `exec`, so there is no child fd table to close it from.
        let eventfd = EventFd::new(
            initval,
            flags & ctypes::EFD_SEMAPHORE != 0,
            flags & ctypes::EFD_NONBLOCK != 0,
        );
        add_file_like(Arc::new(eventfd))
    })
}
