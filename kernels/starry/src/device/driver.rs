use alloc::sync::Arc;

use axfs_ng_vfs::{Location, NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable};

/// How a driver supplies an open file description for a special inode.
pub enum DeviceOpenAction {
    /// Use the usual positioned I/O and lifetime hooks on this driver.
    Direct(ax_fs_ng::File),
    /// Open a different device inode selected by this driver.
    Redirect(ax_fs_ng::File),
    /// The driver allocated a per-open session with its own operations.
    #[cfg(any(
        feature = "audio",
        feature = "graphics",
        feature = "input",
        all(target_arch = "x86_64", feature = "kvm"),
        feature = "net",
        feature = "usb"
    ))]
    Session(Arc<dyn crate::file::FileLike>),
}

/// Optional write-session capability for backpressured byte-stream devices.
///
/// Implementors (all TTY endpoints) serialize an entire user `write()` —
/// including staging, chunking, and readiness waits — across all descriptors
/// targeting the same endpoint, and notify write-readiness observers after
/// releasing the write lock on every exit path.
///
/// Lock ordering: this write session sits outside line-discipline, backend
/// queue, and hardware I/O locks. Echo, input readers, TX workers, flush,
/// termios updates, and close must never wait on this user write lock.
pub trait StreamWrite: Send + Sync {
    /// Acquires the endpoint's user write lock on behalf of `task` (returning
    /// `WouldBlock` immediately when `nonblocking` and contended, or
    /// `Interrupted` if cancelled while waiting), executes `run` once, drops
    /// the write lock, and notifies TX observers before returning.
    ///
    /// If lock acquisition fails, `run` is not called.
    fn with_write(
        &self,
        task: &crate::task::UserTaskRef,
        nonblocking: bool,
        run: &mut dyn FnMut() -> crate::StarryResult<usize>,
    ) -> crate::StarryResult<usize>;
}

/// Trait for device operations.
pub trait DeviceDriver: Send + Sync {
    /// Bind dynamic aliases to a single device for the lifetime of this open.
    fn resolve_open(&self) -> Option<Arc<dyn DeviceDriver>> {
        None
    }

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

    /// Whether the device accepts user requests with an explicit I/O offset.
    ///
    /// A device can ignore its cursor (for example, /dev/null) and still
    /// accept positioned reads and writes.
    fn supports_positioned_io(&self) -> bool {
        true
    }

    /// Reads data from the device at the specified offset.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;
    /// Prepares a blocking task read using this opened driver's readiness rules.
    fn wait_readable(&self, _task: &crate::task::UserTaskRef) -> crate::StarryResult {
        Ok(())
    }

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

    /// Returns the per-endpoint byte-stream write session capability when
    /// `File::write` should stage and chunk writes into this device with
    /// readiness-driven retry on `WouldBlock`.
    ///
    /// Record-oriented and single-shot devices (such as `/dev/kmsg`,
    /// `/dev/pinmux`, and `NodeFlags::PACKET` devices) keep `None` so user
    /// writes are never split across multiple backend calls. All TTY endpoints
    /// (PTY, serial, and USB serial) return `Some(self)`.
    fn stream_writer(&self) -> Option<&dyn StreamWrite> {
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
