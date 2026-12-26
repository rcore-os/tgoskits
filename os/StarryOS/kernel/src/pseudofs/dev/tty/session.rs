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

use ax_io::{IoBuf, IoBufMut};
use axpoll::{IoEvents, Pollable};

use super::terminal::ldisc::TtyReadPolicy;
use crate::file::{File, FileLike, InodeKey, IoDst, IoSrc, Kstat, StatfsIdentity};
use crate::mm::SharedMapping;
use crate::task::UserTaskRef;
use crate::{StarryError, StarryResult};

/// One raw chunk attempt: staged bytes (framing + payload), the ring take,
/// and how many of the staged bytes came from the ring. Framing bytes (a
/// packet-mode status byte or data header) are not ring content and must not
/// be committed against the take.
pub struct RawChunk {
    /// Bytes staged in `buf` for the user copy (framing + payload).
    pub staged: usize,
    /// Ring take id; 0 when no ring bytes were taken.
    pub take_id: u64,
    /// Payload bytes taken from the ring (excludes framing).
    pub ring: usize,
}

/// One TTY read attempt's result: bytes taken from the ring and how many of
/// them reached user memory. The take is committed before this is built.
pub struct TtyChunk {
    pub taken: usize,
    pub copied: usize,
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
        snapshot: Option<TtyReadPolicy>,
    ) -> (TtyReadPolicy, StarryResult<(usize, u64)>);

    /// Raw stream chunk (pty master). `None` on a slave.
    fn read_raw_chunk(&self, buf: &mut [u8]) -> Option<StarryResult<RawChunk>>;

    /// Commits a take after the user copy; `delivered` is what landed.
    fn commit_take(&self, take_id: u64, delivered: usize);

    fn write_at(&self, buf: &[u8]) -> StarryResult<usize>;
    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize>;
    /// `true` on the pty master: raw byte stream, no termios.
    fn is_raw_stream(&self) -> bool;
}

/// Per-open TTY session installed by `DeviceOpenAction::Session`.
pub struct TtyFile {
    /// The generic open file description. It carries the whole fd contract —
    /// stat, path, open flags with the mutable nonblocking state — and the
    /// `DeviceOpen` that owns the driver lifecycle (open count, last-close
    /// peer notification) and the device's poll source (review ZR233
    /// 6442720811: reuse the existing file mechanisms instead of a parallel
    /// fd state).
    base: File,
    ops: Arc<dyn TtyOps>,
}

impl TtyFile {
    pub fn new(ops: Arc<dyn TtyOps>, file: ax_fs_ng::File, flags: u32) -> StarryResult<Arc<Self>> {
        let base = File::open_device(file, flags)?;
        Ok(Arc::new(Self { base, ops }))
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
        // One readable run ends a raw-stream read: every outcome completes
        // the request, so this is a single attempt, not a wait loop.
        match wait(None, &mut operation) {
            TtyWait::Ready(Ok(chunk)) => {
                if chunk.taken == 0 {
                    return Ok(total);
                }
                total += chunk.copied;
                Ok(total)
            }
            TtyWait::Ready(Err(err)) => {
                if total > 0 {
                    Ok(total)
                } else {
                    Err(err)
                }
            }
            TtyWait::TimedOut | TtyWait::Interrupted => Ok(total),
        }
    }

    fn read_chunk_user(
        &self,
        dst: &mut IoDst,
        snapshot: Option<TtyReadPolicy>,
    ) -> StarryResult<(TtyReadPolicy, StarryResult<TtyChunk>)> {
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
                canonical: false,
            });
        }
        let mut buf = [0u8; 4096];
        match self.ops.read_raw_chunk(&mut buf[..len]) {
            Some(Ok(chunk)) => {
                let copied = match dst.write_partial(&buf[..chunk.staged]) {
                    Ok(copied) => copied,
                    Err(err) => {
                        self.ops.commit_take(chunk.take_id, 0);
                        return Err(StarryError::from(err));
                    }
                };
                // Framing bytes are not ring content: only the delivered
                // payload prefix is committed against the take.
                let framing = chunk.staged - chunk.ring;
                self.ops
                    .commit_take(chunk.take_id, copied.saturating_sub(framing));
                Ok(TtyChunk {
                    taken: chunk.staged,
                    copied,
                    canonical: false,
                })
            }
            Some(Err(err)) => Err(err),
            None => Ok(TtyChunk {
                taken: 0,
                copied: 0,
                canonical: false,
            }),
        }
    }
}

impl FileLike for TtyFile {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        self.base.statfs_identity()
    }

    fn validate_write_access(&self) -> StarryResult {
        self.base.validate_write_access()
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        let task = crate::task::current_user_task();
        let nonblocking = self.base.nonblocking();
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

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        // Loop the whole request like Linux n_tty_write (review 6462325214
        // row write/writev): the old one-shot pull capped a single write(2)
        // at the 4 KiB bounce buffer. Output-side backpressure (blocking
        // wait on a full pty ring, EAGAIN short writes) is the PTY
        // write-backpressure work (#3317); until its `write_user` contract
        // lands, the writer accepts whole chunks and a short or failed
        // write ends the submission with the consumed count.
        let mut buf = [0u8; 4096];
        let mut total = 0usize;
        loop {
            let want = src.remaining().min(buf.len());
            if want == 0 {
                break;
            }
            let got = src.read(&mut buf[..want])?;
            if got == 0 {
                break;
            }
            match self.ops.write_at(&buf[..got]) {
                Ok(n) => {
                    total += n;
                    if n < got {
                        break;
                    }
                }
                Err(err) => {
                    return if total > 0 { Ok(total) } else { Err(err) };
                }
            }
        }
        Ok(total)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        self.base.stat()
    }

    fn inode_key(&self) -> Option<InodeKey> {
        self.base.inode_key()
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        // TIOCSCTTY binds the terminal with the opened file's exact location
        // (a private devpts mount included). The driver-level ioctl binds the
        // location-less variant, and /dev/tty can no longer resolve the
        // terminal back (ENOENT). Same split `File::ioctl` had before the
        // session move; the serial-console TIOCSCTTY still falls through to
        // the driver (bind_pty_at_location returns None there).
        if cmd == linux_raw_sys::ioctl::TIOCSCTTY
            && let Some(result) = crate::pseudofs::dev::tty::bind_pty_at_location(
                self.base.inner().backend()?.location().clone(),
            )
        {
            return result;
        }
        self.ops.ioctl(current, cmd, arg)
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> StarryResult<Option<SharedMapping>> {
        self.base.shared_mapping(offset, length)
    }

    fn set_nonblocking(&self, flag: bool) -> StarryResult {
        self.base.set_nonblocking(flag)
    }

    fn nonblocking(&self) -> bool {
        self.base.nonblocking()
    }

    fn owner(&self) -> StarryResult<i32> {
        self.base.owner()
    }

    fn set_owner(&self, owner: i32) -> StarryResult {
        self.base.set_owner(owner)
    }

    fn append(&self) -> bool {
        self.base.append()
    }

    fn set_append(&self, flag: bool) -> StarryResult {
        self.base.set_append(flag)
    }

    fn open_flags(&self) -> u32 {
        // F_GETFL re-derives O_NONBLOCK from nonblocking(); the open-time
        // copy must not go stale after F_SETFL (same convention as AudioFile).
        self.base.open_flags() & !linux_raw_sys::general::O_NONBLOCK
    }

    fn path(&self) -> Cow<'_, str> {
        self.base.path()
    }
    // seek is deliberately not overridden: the trait default reports ESPIPE,
    // matching Linux lseek/pread on a tty (`nonseekable_open`).
}

impl Pollable for TtyFile {
    fn poll(&self) -> IoEvents {
        self.base.poll()
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        // SAFETY: the base open file owns the device's poll source.
        unsafe { self.base.register_shared(sink, events) };
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        // SAFETY: the base open file owns the device's poll source.
        unsafe { self.base.register_exclusive(sink, events) };
    }
}
