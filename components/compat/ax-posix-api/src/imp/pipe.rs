use alloc::sync::Arc;
use core::ffi::c_int;

use axpoll::{IoEvents, Query, Readiness, Source};

use super::fd_ops::{FileLike, add_file_like_pair};
use crate::{PosixError, PosixResult, ctypes, sync::Mutex};

const RING_BUFFER_SIZE: usize = 256;

struct Buffer {
    bytes: [u8; RING_BUFFER_SIZE],
    head: usize,
    len: usize,
    peer_closed: bool,
}

struct Shared {
    buffer: Mutex<Buffer>,
    readers: Source,
    writers: Source,
}

pub struct Pipe {
    readable: bool,
    shared: Arc<Shared>,
}

/// Create a pipe
///
/// Return 0 if succeed
pub fn sys_pipe(fds: &mut [c_int]) -> c_int {
    sys_pipe2(fds, 0)
}

/// Creates a blocking byte-stream pipe, optionally marking both fds close-on-exec.
///
/// Packet, notification and nonblocking pipe modes are not supported.
/// Outputs and the descriptor table remain unchanged on failure.
pub fn sys_pipe2(fds: &mut [c_int], flags: c_int) -> c_int {
    debug!(
        "sys_pipe2 <= {:#x}, flags: {flags:#x}",
        fds.as_ptr() as usize
    );
    syscall_body!(sys_pipe2, {
        if flags as u32 & !ctypes::O_CLOEXEC != 0 {
            return Err(PosixError::EINVAL);
        }
        if fds.len() != 2 {
            return Err(PosixError::EFAULT);
        }

        let (read_end, write_end) = Pipe::new();
        let endpoints = add_file_like_pair(
            Arc::new(read_end),
            Arc::new(write_end),
            flags as u32 & ctypes::O_CLOEXEC != 0,
        )?;
        fds.copy_from_slice(&endpoints);

        Ok(0)
    })
}

impl Pipe {
    fn new() -> (Pipe, Pipe) {
        let shared = Arc::new(Shared {
            buffer: Mutex::new(Buffer {
                bytes: [0; RING_BUFFER_SIZE],
                head: 0,
                len: 0,
                peer_closed: false,
            }),
            readers: Source::new(),
            writers: Source::new(),
        });
        (
            Pipe {
                readable: true,
                shared: shared.clone(),
            },
            Pipe {
                readable: false,
                shared,
            },
        )
    }
}

impl FileLike for Pipe {
    fn read(&self, buf: &mut [u8]) -> PosixResult<usize> {
        if !self.readable {
            return Err(PosixError::EPERM);
        }
        super::wait::until(
            None,
            IoEvents::IN | IoEvents::HUP,
            |q| q.watch(&self.shared.readers, IoEvents::IN | IoEvents::HUP),
            || {
                let mut ring = self.shared.buffer.lock();
                let n = ring.len.min(buf.len());
                if n == 0 {
                    return Ok((buf.is_empty() || ring.peer_closed).then_some(0));
                }
                for byte in &mut buf[..n] {
                    *byte = ring.bytes[ring.head];
                    ring.head = (ring.head + 1) % RING_BUFFER_SIZE;
                }
                ring.len -= n;
                drop(ring);
                self.shared.writers.notify(IoEvents::OUT | IoEvents::WRNORM);
                Ok(Some(n))
            },
        )
    }

    fn write(&self, buf: &[u8]) -> PosixResult<usize> {
        if self.readable {
            return Err(PosixError::EPERM);
        }
        let mut written = 0;
        while written < buf.len() {
            let chunk = super::wait::until(
                None,
                IoEvents::OUT | IoEvents::ERR,
                |q| q.watch(&self.shared.writers, IoEvents::OUT | IoEvents::ERR),
                || {
                    let mut ring = self.shared.buffer.lock();
                    if ring.peer_closed {
                        return Err(syscalls::Errno::EPIPE.into());
                    }
                    let n = (RING_BUFFER_SIZE - ring.len).min(buf.len() - written);
                    if n == 0 {
                        return Ok(None);
                    }
                    for &byte in &buf[written..written + n] {
                        let tail = (ring.head + ring.len) % RING_BUFFER_SIZE;
                        ring.bytes[tail] = byte;
                        ring.len += 1;
                    }
                    drop(ring);
                    self.shared.readers.notify(IoEvents::IN | IoEvents::RDNORM);
                    Ok(Some(n))
                },
            );
            match chunk {
                Ok(n) => written += n,
                Err(_) if written > 0 => break,
                Err(error) => return Err(error),
            }
        }
        Ok(written)
    }

    fn stat(&self) -> PosixResult<ctypes::stat> {
        let st_mode = 0o10000 | 0o600u32; // S_IFIFO | rw-------
        Ok(ctypes::stat {
            st_ino: 1,
            st_nlink: 1,
            st_mode,
            st_uid: 1000,
            st_gid: 1000,
            st_blksize: 4096,
            ..Default::default()
        })
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn core::any::Any + Send + Sync> {
        self
    }

    fn set_nonblocking(&self, _nonblocking: bool) -> PosixResult {
        Ok(())
    }
}

impl Readiness for Pipe {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        let mut ready = IoEvents::empty();
        if self.readable {
            let data = IoEvents::IN | IoEvents::RDNORM;
            q.watch(&self.shared.readers, data | IoEvents::HUP);
            let ring = self.shared.buffer.lock();
            ready.set(data, ring.len != 0);
            ready.set(IoEvents::HUP, ring.peer_closed);
        } else {
            let space = IoEvents::OUT | IoEvents::WRNORM;
            q.watch(&self.shared.writers, space | IoEvents::ERR);
            let ring = self.shared.buffer.lock();
            ready.set(space, ring.len < RING_BUFFER_SIZE);
            ready.set(IoEvents::ERR, ring.peer_closed);
        }
        ready
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.shared.buffer.lock().peer_closed = true;
        if self.readable {
            self.shared.writers.notify_all(IoEvents::ERR);
        } else {
            self.shared.readers.notify_all(IoEvents::HUP);
        }
    }
}
