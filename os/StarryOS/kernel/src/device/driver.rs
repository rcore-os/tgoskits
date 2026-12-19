use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};

use axfs_ng_vfs::{Location, NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;

use crate::{
    StarryError, StarryResult,
    task::{
        UserTaskRef,
        future::{block_on_user, poll_exclusive},
    },
};

/// Interruptible, cancellation-safe per-device write serialization lock for
/// staged byte-stream devices (matching Linux `tty_write_lock`).
///
/// No spin lock is held across readiness suspension. If an interrupted waiter
/// is popped right as the lock becomes free, it relays the exclusive wake so
/// remaining queued writers are never stranded.
pub struct StreamWriteLock {
    locked: AtomicBool,
    waiters: PollSet,
}

/// Guard releasing [`StreamWriteLock`] on drop and waking the next waiter.
pub struct StreamWriteGuard<'a> {
    lock: &'a StreamWriteLock,
}

impl StreamWriteLock {
    /// Creates an unlocked stream write gate.
    pub const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
            waiters: PollSet::new(),
        }
    }

    /// Attempts to acquire the write gate without blocking.
    pub fn try_lock(&self) -> Option<StreamWriteGuard<'_>> {
        self.locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| StreamWriteGuard { lock: self })
    }

    /// Acquires the write gate for a user write call.
    ///
    /// Non-blocking callers fail immediately with `WouldBlock`; blocking
    /// callers wait interruptibly on `waiters` without holding any spin lock.
    pub fn lock_user(
        &self,
        task: &UserTaskRef,
        nonblocking: bool,
    ) -> StarryResult<StreamWriteGuard<'_>> {
        if let Some(guard) = self.try_lock() {
            return Ok(guard);
        }
        if nonblocking {
            return Err(StarryError::WouldBlock);
        }
        let outcome = block_on_user(
            task,
            poll_exclusive(
                || match self.try_lock() {
                    Some(guard) => Poll::Ready(guard),
                    None => Poll::Pending,
                },
                |registrar| {
                    // SAFETY: `try_lock` is re-checked after registration, and
                    // `StreamWriteGuard::drop` publishes `locked = false`
                    // before waking without holding any lock.
                    unsafe { registrar.register_exclusive(&self.waiters, IoEvents::OUT) };
                },
            ),
        );
        match outcome.into_result() {
            Ok(guard) => Ok(guard),
            Err(err) => {
                self.relay_wake_if_unlocked();
                Err(err.into())
            }
        }
    }

    fn relay_wake_if_unlocked(&self) {
        if !self.locked.load(Ordering::Acquire) {
            // SAFETY: no lock is held; waking one exclusive waiter preserves
            // progress if an earlier wake popped a waiter that was interrupted
            // before acquiring the gate.
            unsafe { self.waiters.wake(IoEvents::OUT) };
        }
    }
}

impl Default for StreamWriteLock {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for StreamWriteGuard<'_> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        // SAFETY: `locked = false` is Release-published before waking, and no
        // lock is held during the wake callback.
        unsafe { self.lock.waiters.wake(IoEvents::OUT) };
    }
}

/// How a driver supplies an open file description for a special inode.
pub enum DeviceOpenAction {
    /// Use the usual positioned I/O and lifetime hooks on this driver.
    Direct(ax_fs_ng::File),
    /// Open a different device inode selected by this driver.
    Redirect(ax_fs_ng::File),
    /// The driver allocated a per-open session with its own operations.
    Session(Arc<dyn crate::file::FileLike>),
}

/// Trait for device operations.
pub trait DeviceDriver: Send + Sync {
    /// Captures an already ACTIVE immutable backing, never a future binding.
    /// The DeviceOpen adapter retains the actual open lease in this snapshot.
    fn prepare_data(&self) -> VfsResult<ax_fs_ng::file::FileDataHandle> {
        Err(VfsError::OperationNotSupported)
    }

    /// Returns the addressable byte length, independently of stat's size field.
    fn len(&self) -> VfsResult<u64> {
        Ok(0)
    }

    /// Flushes device data and, unless `data_only`, its backing metadata.
    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        Err(VfsError::InvalidInput)
    }

    /// Reads data from the device at the specified offset.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;
    /// Writes data to the device at the specified offset.
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;
    /// Manipulates the underlying device parameters of special files.
    fn ioctl(
        &self,
        _current: &crate::task::UserTaskRef,
        _cmd: u32,
        _arg: usize,
    ) -> VfsResult<usize> {
        Err(VfsError::NotATty)
    }

    /// Handles controlling-terminal acquisition after a successful open.
    fn acquire_controlling_terminal(&self, _process: &crate::task::Process, _location: &Location) {}

    /// Binds an explicitly selected pty to the current session.
    fn bind_pty_terminal(&self, _location: Location) -> Option<crate::StarryResult<usize>> {
        None
    }

    /// Casts the device operations to a [`Pollable`].
    fn as_pollable(&self) -> Option<&dyn Pollable> {
        None
    }

    /// Returns the memory mapping behavior of the device for the given offset.
    ///
    /// # Arguments
    /// * `offset` - The offset from the start of the device
    /// * `length` - The length of the mapping
    fn shared_mapping(&self, _offset: u64, _length: u64) -> Option<crate::mm::SharedMapping> {
        None
    }

    /// Returns the flags for the device node.
    fn flags(&self) -> NodeFlags {
        NodeFlags::empty()
    }

    /// Returns the per-device write serialization lock if `File::write` may
    /// stage and chunk writes into this device as a byte stream with
    /// readiness-driven retry on `WouldBlock`.
    ///
    /// Record-oriented and single-shot devices (such as `/dev/kmsg`,
    /// `/dev/pinmux`, and `NodeFlags::PACKET` devices) keep `None` so a user
    /// write is never split across multiple backend calls. Backpressured
    /// byte-stream devices whose `write_at` returns consumed input bytes and
    /// `WouldBlock` when full (such as PTYs) return `Some(&self.write_lock)`,
    /// serializing concurrent user write calls across multi-chunk waits.
    fn stream_write_lock(&self) -> Option<&StreamWriteLock> {
        None
    }

    /// Selects the open file implementation after VFS authorization.
    fn open_file(
        &self,
        _current: &crate::task::UserTaskRef,
        file: ax_fs_ng::File,
        _flags: u32,
    ) -> crate::StarryResult<DeviceOpenAction> {
        Ok(DeviceOpenAction::Direct(file))
    }

    /// Called when the device is opened. `exclusive` is true if O_EXCL was set.
    fn open(&self, _exclusive: bool) -> VfsResult<()> {
        Ok(())
    }

    /// Called when the last file descriptor to this device is closed.
    fn close(&self, _exclusive: bool) {}
}

impl Pollable for dyn DeviceDriver {
    fn poll(&self) -> IoEvents {
        if let Some(pollable) = self.as_pollable() {
            pollable.poll()
        } else {
            IoEvents::IN | IoEvents::OUT
        }
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        if let Some(pollable) = self.as_pollable() {
            unsafe { pollable.register_shared(sink, events) };
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        if let Some(pollable) = self.as_pollable() {
            unsafe { pollable.register_exclusive(sink, events) };
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::sync::Arc;
    use core::{
        sync::atomic::{AtomicUsize, Ordering},
        task::Waker,
    };

    use axpoll::{ExclusiveConsumer, IoEvents, PollRegistrar};

    use super::StreamWriteLock;

    struct CountWaker(AtomicUsize);

    impl alloc::task::Wake for CountWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn stream_write_lock_serializes_and_wakes_on_drop() {
        let lock = StreamWriteLock::new();
        let guard = lock.try_lock().expect("unlocked gate must acquire");
        assert!(lock.try_lock().is_none(), "contended try_lock must fail");

        let woken = Arc::new(CountWaker(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&woken));
        let mut reg = PollRegistrar::<ExclusiveConsumer>::new(&waker);
        unsafe { reg.register_exclusive(&lock.waiters, IoEvents::OUT) };

        drop(guard);
        assert_eq!(woken.0.load(Ordering::Acquire), 1);

        let guard2 = lock
            .try_lock()
            .expect("released gate must allow next writer");
        drop(guard2);
    }

    #[test]
    fn stream_write_lock_cancel_relay_wakes_next_waiter() {
        let lock = StreamWriteLock::new();
        let guard = lock.try_lock().expect("initial acquire");

        let first = Arc::new(CountWaker(AtomicUsize::new(0)));
        let second = Arc::new(CountWaker(AtomicUsize::new(0)));
        let w1 = Waker::from(Arc::clone(&first));
        let w2 = Waker::from(Arc::clone(&second));
        let mut reg1 = PollRegistrar::<ExclusiveConsumer>::new(&w1);
        let mut reg2 = PollRegistrar::<ExclusiveConsumer>::new(&w2);
        unsafe {
            reg1.register_exclusive(&lock.waiters, IoEvents::OUT);
            reg2.register_exclusive(&lock.waiters, IoEvents::OUT);
        }

        // Releasing wakes the first exclusive waiter.
        drop(guard);
        assert_eq!(first.0.load(Ordering::Acquire), 1);
        assert_eq!(second.0.load(Ordering::Acquire), 0);

        // Simulate the first waiter aborting on signal before taking the lock:
        // relaying while unlocked wakes the second queued waiter.
        drop(reg1);
        lock.relay_wake_if_unlocked();
        assert_eq!(second.0.load(Ordering::Acquire), 1);
        drop(reg2);
    }
}
