//! Sleepable gate serializing blocking tty reads with termios updates.
//!
//! Linux's `n_tty_read` holds `termios_rwsem` for reading across its wait and
//! `TCSETS`/`TCSETS2` take it for writing, so an active read never mixes the
//! VMIN/VTIME snapshot it started with and a concurrently applied terminal
//! configuration. The kernel cannot hold a spinlock across a blocking wait, so
//! this gate implements the same reader/writer ordering with a sleepable wait
//! queue instead.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ax_std::os::arceos::task::sync::WaitQueue;

/// Reader/writer gate mirroring the tty `termios_rwsem` ordering.
pub struct TtyTermiosGate {
    readers: AtomicUsize,
    /// A writer owns or is waiting for the gate; new readers must wait.
    writer_waiting: AtomicBool,
    /// Wakes the waiting writer once the last reader leaves.
    readers_idle: WaitQueue,
    /// Wakes readers and other writers once the writer leaves.
    writer_done: WaitQueue,
}

impl Default for TtyTermiosGate {
    fn default() -> Self {
        Self::new()
    }
}

impl TtyTermiosGate {
    pub const fn new() -> Self {
        Self {
            readers: AtomicUsize::new(0),
            writer_waiting: AtomicBool::new(false),
            readers_idle: WaitQueue::new(),
            writer_done: WaitQueue::new(),
        }
    }

    /// Acquires the reader side, sleeping while a termios update is pending.
    ///
    /// The returned guard must span the whole blocking read so the terminal
    /// configuration cannot change between the file layer's VMIN/VTIME
    /// snapshot and the line discipline's per-chunk reads.
    pub fn begin_read(self: &Arc<Self>) -> TtyReadGuard {
        loop {
            if !self.writer_waiting.load(Ordering::Acquire) {
                self.readers.fetch_add(1, Ordering::AcqRel);
                // The writer may have claimed the gate between the check and
                // the increment; back out and let it drain first.
                if !self.writer_waiting.load(Ordering::Acquire) {
                    return TtyReadGuard { gate: self.clone() };
                }
                self.readers.fetch_sub(1, Ordering::AcqRel);
                self.readers_idle.notify_all();
            }
            self.writer_done
                .wait_until(|| !self.writer_waiting.load(Ordering::Acquire));
        }
    }

    /// Acquires the writer side for one termios update.
    ///
    /// Only one writer claims the gate at a time; later writers sleep until
    /// the current one releases it. New readers wait behind the writer, which
    /// matches Linux's writer-preferring `termios_rwsem`.
    pub fn begin_update(self: &Arc<Self>) -> TtyUpdateGuard {
        loop {
            if self
                .writer_waiting
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
            self.writer_done
                .wait_until(|| !self.writer_waiting.load(Ordering::Acquire));
        }
        self.readers_idle
            .wait_until(|| self.readers.load(Ordering::Acquire) == 0);
        TtyUpdateGuard { gate: self.clone() }
    }
}

/// Holds the reader side of a [`TtyTermiosGate`].
pub struct TtyReadGuard {
    gate: Arc<TtyTermiosGate>,
}

impl Drop for TtyReadGuard {
    fn drop(&mut self) {
        if self.gate.readers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.gate.readers_idle.notify_all();
        }
    }
}

/// Holds the writer side of a [`TtyTermiosGate`].
pub struct TtyUpdateGuard {
    gate: Arc<TtyTermiosGate>,
}

impl Drop for TtyUpdateGuard {
    fn drop(&mut self) {
        self.gate.writer_waiting.store(false, Ordering::Release);
        self.gate.writer_done.notify_all();
    }
}
