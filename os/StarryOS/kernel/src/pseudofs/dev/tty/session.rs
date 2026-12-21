//! Per-open TTY session — terminal read state lives here, not on `DeviceDriver`.
//!
//! Review ZR233 on #3284 (6434491303 points 1–2): the generic device trait
//! must not carry `is_tty` / `tty_read_policy` / `read_tty_policy_at` /
//! `read_tty_raw_at` / `commit_tty_bytes`. Those express the terminal read
//! state machine and are reachable only through this session, installed via
//! [`crate::device::DeviceOpenAction::Session`].
//!
//! Synchronous reads and AIO/io_uring share [`TtyFile::read_with_wait`]; only
//! the wait adapter and the destination buffer context differ.

use alloc::borrow::Cow;
use alloc::sync::Arc;
use core::time::Duration;

use ax_io::{IoBuf, IoBufMut, SeekFrom};
use axpoll::{IoEvents, Pollable};

use crate::file::{FileLike, IoDst, IoSrc, Kstat};
use crate::mm::SharedMapping;
use crate::task::UserTaskRef;
use crate::{StarryError, StarryResult};

/// Terminal read snapshot. Never leaves the tty module.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TtyReadSnapshot {
    pub canonical: bool,
    pub vmin: usize,
    pub vtime: u64,
}

/// One TTY read attempt's result before the user copy.
pub struct TtyChunk {
    pub taken: usize,
    pub copied: usize,
    pub take_id: u64,
    pub canonical: bool,
}

/// Outcome of one wait-for-input attempt.
pub enum TtyWait<T> {
    Ready(T),
    TimedOut,
    Interrupted,
}

/// Per-open TTY operations. Implemented by `Tty<R, W>`.
///
/// Expresses I/O progress and waiting only — no termios leaks to the file
/// layer. This is the "generic per-open read capability" from the review.
pub trait TtyOps: Send + Sync {
    /// Samples the policy and copies one chunk; `snapshot` pins VMIN/VTIME.
    /// `Ok((taken, take_id))` owns the bytes until [`Self::commit_take`].
    fn read_chunk(
        &self,
        buf: &mut [u8],
        snapshot: Option<TtyReadSnapshot>,
    ) -> (TtyReadSnapshot, StarryResult<(usize, u64)>);

    /// Raw stream chunk (pty master). `None` on a slave.
    fn read_raw_chunk(&self, buf: &mut [u8]) -> Option<StarryResult<(usize, u64)>>;

    /// Commits a take after the user copy; `delivered` is what landed.
    fn commit_take(&self, take_id: u64, delivered: usize);

    fn write_at(&self, buf: &[u8]) -> StarryResult<usize>;
    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize>;
    fn poll_events(&self) -> IoEvents;
    /// `true` on the pty master: raw byte stream, no termios.
    fn is_raw_stream(&self) -> bool;
}

/// Per-open TTY session installed by `DeviceOpenAction::Session`.
pub struct TtyFile {
    ops: Arc<dyn TtyOps>,
    flags: u32,
    nonblocking: bool,
}

impl TtyFile {
    pub fn new(ops: Arc<dyn TtyOps>, flags: u32) -> Arc<Self> {
        let nonblocking = flags & linux_raw_sys::general::O_NONBLOCK != 0;
        Arc::new(Self {
            ops,
            flags,
            nonblocking,
        })
    }

    /// The TTY read operation. `wait` adapts the sleep: the sync path blocks
    /// on the user task; AIO polls its context and aborts on destroy.
    ///
    /// VMIN is a completion condition of this loop only. A non-blocking
    /// caller's `wait` returns `Ready` on the first attempt, so a partial
    /// buffer is delivered as soon as any byte is queued — Linux
    /// `input_available_p(tty, 0)`.
    pub fn read_with_wait<W>(&self, dst: &mut IoDst, mut wait: W) -> StarryResult<usize>
    where
        W: FnMut(
            Option<Duration>,
            &mut dyn FnMut() -> StarryResult<TtyChunk>,
        ) -> TtyWait<StarryResult<TtyChunk>>,
    {
        let count = dst.remaining_mut();
        if count == 0 {
            return Ok(0);
        }
        if self.ops.is_raw_stream() {
            return self.read_raw_loop(dst, &mut wait);
        }
        self.read_policy_loop(dst, count, &mut wait)
    }

    fn read_policy_loop<W>(
        &self,
        dst: &mut IoDst,
        count: usize,
        wait: &mut W,
    ) -> StarryResult<usize>
    where
        W: FnMut(
            Option<Duration>,
            &mut dyn FnMut() -> StarryResult<TtyChunk>,
        ) -> TtyWait<StarryResult<TtyChunk>>,
    {
        let (policy, first) = self.read_chunk_user(dst, None)?;
        let mut total = match first {
            Ok(chunk) if chunk.taken == 0 => return Ok(0),
            Ok(chunk) if chunk.copied < chunk.taken => return Ok(chunk.copied),
            Ok(chunk) => chunk.copied,
            Err(err) if err.is_would_block() => 0,
            Err(err) => return Err(err),
        };

        let timeout = (!policy.canonical && policy.vtime > 0)
            .then(|| Duration::from_millis(policy.vtime.saturating_mul(100)));

        if policy.canonical || policy.vmin == 0 {
            if total > 0 {
                return Ok(total);
            }
            let mut operation = || {
                self.read_chunk_user(dst, Some(policy))
                    .and_then(|(_, chunk)| chunk)
            };
            return match wait(timeout, &mut operation) {
                TtyWait::Ready(Ok(chunk)) => Ok(chunk.copied),
                TtyWait::Ready(Err(err)) => Err(err),
                TtyWait::TimedOut => Ok(0),
                TtyWait::Interrupted => Err(StarryError::Interrupted),
            };
        }

        let target = policy.vmin.min(count);
        if total >= target {
            return Ok(total);
        }
        loop {
            let deadline = match timeout {
                Some(timeout) if total > 0 => Some(timeout),
                _ => None,
            };
            let mut operation = || {
                self.read_chunk_user(dst, Some(policy))
                    .and_then(|(_, chunk)| chunk)
            };
            match wait(deadline, &mut operation) {
                TtyWait::Ready(Ok(chunk)) => {
                    if chunk.taken == 0 {
                        return Ok(total);
                    }
                    total += chunk.copied;
                    if chunk.copied < chunk.taken {
                        return Ok(total);
                    }
                    if chunk.canonical || total >= target {
                        return Ok(total);
                    }
                }
                TtyWait::Ready(Err(err)) => {
                    return if total > 0 { Ok(total) } else { Err(err) };
                }
                TtyWait::TimedOut => return Ok(total),
                TtyWait::Interrupted => {
                    return if total > 0 {
                        Ok(total)
                    } else {
                        Err(StarryError::Interrupted)
                    };
                }
            }
        }
    }

    fn read_raw_loop<W>(
        &self,
        dst: &mut IoDst,
        wait: &mut W,
    ) -> StarryResult<usize>
    where
        W: FnMut(
            Option<Duration>,
            &mut dyn FnMut() -> StarryResult<TtyChunk>,
        ) -> TtyWait<StarryResult<TtyChunk>>,
    {
        let mut total = 0usize;
        let mut operation = || self.read_raw_chunk_user(dst);
        loop {
            match wait(None, &mut operation) {
                TtyWait::Ready(Ok(chunk)) => {
                    if chunk.taken == 0 {
                        return Ok(total);
                    }
                    total += chunk.copied;
                    if chunk.copied < chunk.taken {
                        return Ok(total);
                    }
                    // Raw stream: one readable run ends the read.
                    return Ok(total);
                }
                TtyWait::Ready(Err(err)) => {
                    return if total > 0 { Ok(total) } else { Err(err) };
                }
                TtyWait::TimedOut | TtyWait::Interrupted => return Ok(total),
            }
        }
    }

    fn read_chunk_user(
        &self,
        dst: &mut IoDst,
        snapshot: Option<TtyReadSnapshot>,
    ) -> StarryResult<(TtyReadSnapshot, StarryResult<TtyChunk>)> {
        let len = dst.remaining_mut().min(4096);
        if len == 0 {
            return Err(StarryError::InvalidInput);
        }
        let mut buf = [0u8; 4096];
        let (policy, read) = self.ops.read_chunk(&mut buf[..len], snapshot);
        let canonical = policy.canonical;
        let (taken, take_id) = match read {
            Ok(pair) => pair,
            Err(err) => return Ok((policy, Err(err))),
        };
        match dst.write_partial(&buf[..taken]) {
            Ok(copied) => {
                self.ops.commit_take(take_id, copied);
                Ok((
                    policy,
                    Ok(TtyChunk {
                        taken,
                        copied,
                        take_id,
                        canonical,
                    }),
                ))
            }
            Err(err) => {
                self.ops.commit_take(take_id, 0);
                Ok((policy, Err(StarryError::from(err))))
            }
        }
    }

    fn read_raw_chunk_user(&self, dst: &mut IoDst) -> StarryResult<TtyChunk> {
        let len = dst.remaining_mut().min(4096);
        if len == 0 {
            return Ok(TtyChunk {
                taken: 0,
                copied: 0,
                take_id: 0,
                canonical: false,
            });
        }
        let mut buf = [0u8; 4096];
        match self.ops.read_raw_chunk(&mut buf[..len]) {
            Some(Ok((taken, take_id))) => {
                let copied = match dst.write_partial(&buf[..taken]) {
                    Ok(copied) => copied,
                    Err(err) => {
                        self.ops.commit_take(take_id, 0);
                        return Err(StarryError::from(err));
                    }
                };
                self.ops.commit_take(take_id, copied);
                Ok(TtyChunk {
                    taken,
                    copied,
                    take_id,
                    canonical: false,
                })
            }
            Some(Err(err)) => Err(err),
            None => Ok(TtyChunk {
                taken: 0,
                copied: 0,
                take_id: 0,
                canonical: false,
            }),
        }
    }
}

impl FileLike for TtyFile {
    fn path(&self) -> Cow<'_, str> {
        Cow::Borrowed("/dev/tty")
    }

    fn validate_write_access(&self) -> StarryResult {
        Ok(())
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        let task = crate::task::current_user_task();
        let nonblocking = self.nonblocking();
        self.read_with_wait(dst, |deadline, operation| {
            // A non-blocking caller completes on the first attempt: the
            // operation itself reports the queued prefix or EAGAIN. VMIN is
            // not a return threshold (review ZR233 4996683816).
            let outcome = crate::task::future::block_on_user_timeout(
                &task,
                if nonblocking { None } else { deadline },
                crate::task::future::poll_io(self, IoEvents::IN, nonblocking, operation),
            );
            match outcome {
                crate::task::future::UserWaitOutcome::Ready(result) => TtyWait::Ready(result),
                crate::task::future::UserWaitOutcome::TimedOut => TtyWait::TimedOut,
                crate::task::future::UserWaitOutcome::Interrupted => TtyWait::Interrupted,
            }
        })
    }

    fn open_flags(&self) -> u32 {
        self.flags
    }

    fn nonblocking(&self) -> bool {
        self.nonblocking
    }

    fn set_nonblocking(&self, _flag: bool) -> StarryResult {
        // The flags live on the open description; accept and ignore, matching
        // how File derives its view from the open flags.
        Ok(())
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        // One-shot pull from the source into a kernel bounce, then the tty
        // writer takes it. Keeps the session's write path on the same
        // cursor contract as every other FileLike.
        let mut buf = [0u8; 4096];
        let want = src.remaining().min(buf.len());
        let got = src.read(&mut buf[..want])?;
        self.ops.write_at(&buf[..got])
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        self.ops.ioctl(current, cmd, arg)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Err(StarryError::NotATty)
    }

    fn shared_mapping(&self, _offset: u64, _length: u64) -> StarryResult<Option<SharedMapping>> {
        Ok(None)
    }

    fn seek(&self, _pos: SeekFrom) -> StarryResult<u64> {
        Err(StarryError::InvalidInput)
    }
}

impl Pollable for TtyFile {
    fn poll(&self) -> IoEvents {
        self.ops.poll_events()
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
    }
}
