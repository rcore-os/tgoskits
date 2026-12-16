use alloc::{borrow::Cow, sync::Arc};
use core::{
    mem,
    sync::atomic::{AtomicBool, Ordering},
};

use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use starry_signal::{SignalInfo, SignalSet};
use zerocopy::{Immutable, IntoBytes};

use crate::{
    StarryError, StarryResult,
    file::{FileLike, IoDst, IoSrc, StatfsIdentity},
    sync::RawSpinLock,
    task::{
        current_user_task,
        future::{block_on_user, poll_io},
    },
};

/// The size of signalfd_siginfo structure (128 bytes as per Linux
/// specification)
const SIGNALFD_SIGINFO_SIZE: usize = 128;

/// signalfd_siginfo structure layout
/// This matches the Linux signalfd_siginfo structure (128 bytes)
#[repr(C)]
#[derive(Immutable, IntoBytes)]
struct SignalfdSiginfo {
    ssi_signo: u32,    // Signal number
    ssi_errno: i32,    // Error number (unused)
    ssi_code: i32,     // Signal code
    ssi_pid: u32,      // PID of sender
    ssi_uid: u32,      // Real UID of sender
    ssi_fd: i32,       // File descriptor (SIGIO)
    ssi_tid: u32,      // Kernel timer ID (POSIX timers)
    ssi_band: u32,     // Band event (SIGIO)
    ssi_overrun: u32,  // POSIX timer overrun count
    ssi_trapno: u32,   // Trap number that caused signal
    ssi_status: i32,   // Exit status or signal (SIGCHLD)
    ssi_int: i32,      // Integer sent by sigqueue(2)
    ssi_ptr: u64,      // Pointer sent by sigqueue(2)
    ssi_utime: u64,    // User CPU time consumed (SIGCHLD)
    ssi_stime: u64,    // System CPU time consumed (SIGCHLD)
    ssi_addr: u64,     // Address that generated signal
    ssi_addr_lsb: u16, // Least significant bit of address
    _pad: [u8; 46],    // Padding to make it 128 bytes
}

const _: [(); SIGNALFD_SIGINFO_SIZE] = [(); mem::size_of::<SignalfdSiginfo>()];

impl SignalfdSiginfo {
    /// Convert from SignalInfo to signalfd_siginfo
    fn from_signal_info(sig_info: &SignalInfo) -> Self {
        let errno = sig_info.errno();

        SignalfdSiginfo {
            ssi_signo: sig_info.signo() as u32,
            ssi_errno: errno,
            ssi_code: sig_info.code(),
            ssi_pid: sig_info.pid(),
            ssi_uid: sig_info.uid(),
            ssi_fd: -1,
            ssi_tid: 0,
            ssi_band: 0,
            ssi_overrun: sig_info.timer_overrun(),
            ssi_trapno: 0,
            ssi_status: 0,
            ssi_int: 0,
            ssi_ptr: 0,
            ssi_utime: 0,
            ssi_stime: 0,
            ssi_addr: 0,
            ssi_addr_lsb: 0,
            _pad: [0u8; 46],
        }
    }
}

pub struct Signalfd {
    // SignalSet is a single Copy bitset, so a short project-visible spin lock
    // is enough for now. Revisit this when a lockdep-aware project RwLock exists.
    mask: RawSpinLock<SignalSet>,
    non_blocking: AtomicBool,
    poll_rx: PollSet,
}

impl Signalfd {
    pub fn new(mask: SignalSet) -> Arc<Self> {
        Arc::new(Self {
            mask: RawSpinLock::new(mask),
            non_blocking: AtomicBool::new(false),
            poll_rx: PollSet::new(),
        })
    }

    pub fn update_mask(&self, mask: SignalSet) {
        {
            *self.mask.lock_irqsave() = mask;
        }
        // The signal mask update is visible before waking readers.
        unsafe { self.poll_rx.wake(IoEvents::IN) };
    }

    fn mask(&self) -> SignalSet {
        *self.mask.lock_irqsave()
    }

    /// Check if there are any pending signals matching the mask
    fn has_pending_signals(&self) -> bool {
        let mask = self.mask();
        let curr = current_user_task();
        let signal = curr.as_thread().signal();
        let pending = signal.pending();
        !(pending & mask).is_empty()
    }

    /// Dequeue a signal matching the mask
    fn dequeue_signal(&self) -> Option<SignalInfo> {
        let mask = self.mask();
        let curr = current_user_task();
        let signal = curr.as_thread().signal();
        signal.dequeue_signal(&mask)
    }
}

impl FileLike for Signalfd {
    fn open_flags(&self) -> u32 {
        linux_raw_sys::general::O_RDWR
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        // Linux rejects signalfd writes because the descriptor has no write
        // operation. This check precedes user-buffer validation, so EINVAL
        // also takes priority over EFAULT for an invalid source pointer.
        Err(StarryError::InvalidInput)
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        if dst.remaining_mut() < SIGNALFD_SIGINFO_SIZE {
            return Err(StarryError::InvalidInput);
        }
        let max_records = dst.remaining_mut() / SIGNALFD_SIGINFO_SIZE;

        let task = current_user_task();
        block_on_user(
            &task,
            poll_io(self, IoEvents::IN, self.nonblocking(), || {
                if let Some(mut sig_info) = self.dequeue_signal() {
                    let mut written = 0;

                    loop {
                        let sfd_info = SignalfdSiginfo::from_signal_info(&sig_info);
                        // Each record copies record-atomically (Linux
                        // signalfd.c:148-149 `copy_to_iter_full`): a torn
                        // record fails whole and is never counted. The signal
                        // was dequeued before the copy (:216-221), so it is
                        // consumed either way, and the read returns
                        // `total ? total : ret` (:226): the completed prefix
                        // wins over a later fault; only a zero-progress fault
                        // reports EFAULT.
                        let copied = dst.write(sfd_info.as_bytes());
                        match copied {
                            Ok(copied) if copied == SIGNALFD_SIGINFO_SIZE => {
                                written += SIGNALFD_SIGINFO_SIZE;
                            }
                            _ => {
                                if written == 0 {
                                    return Err(StarryError::BadAddress);
                                }
                                break;
                            }
                        }

                        if written / SIGNALFD_SIGINFO_SIZE == max_records {
                            break;
                        }

                        let Some(next_sig_info) = self.dequeue_signal() else {
                            break;
                        };
                        sig_info = next_sig_info;
                    }

                    // Wake up other waiters if there are more signals pending
                    if self.has_pending_signals() {
                        // Remaining pending signals are visible before re-wake.
                        unsafe { self.poll_rx.wake(IoEvents::IN) };
                    }

                    Ok(written)
                } else {
                    Err(crate::StarryError::WouldBlock)
                }
            }),
        )
        .into_result()?
    }

    fn write(&self, _src: &mut IoSrc) -> StarryResult<usize> {
        // Linux signalfd descriptors reject write(2) through the file
        // operation with EINVAL, rather than treating the live fd as bad.
        Err(StarryError::InvalidInput)
    }

    fn nonblocking(&self) -> bool {
        self.non_blocking.load(Ordering::Acquire)
    }

    fn set_nonblocking(&self, non_blocking: bool) -> StarryResult {
        self.non_blocking.store(non_blocking, Ordering::Release);
        Ok(())
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[signalfd]".into()
    }
}

impl Pollable for Signalfd {
    fn poll(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        events.set(IoEvents::IN, self.has_pending_signals());
        events
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        if events.contains(IoEvents::IN) {
            // The private poll set covers mask updates and additional queued
            // signals. New signal delivery wakes the current thread's shared
            // signalfd poll set, so an already-blocked epoll waiter must be
            // registered with both sources.
            unsafe {
                sink.register_shared(&self.poll_rx, IoEvents::IN);
                sink.register_shared(
                    current_user_task().as_thread().signalfd_poll_source(),
                    IoEvents::IN,
                );
            }
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        if events.contains(IoEvents::IN) {
            unsafe {
                sink.register_exclusive(&self.poll_rx, IoEvents::IN);
                sink.register_exclusive(
                    current_user_task().as_thread().signalfd_poll_source(),
                    IoEvents::IN,
                );
            }
        }
    }
}
