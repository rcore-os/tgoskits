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
    Session(Arc<dyn crate::file::FileLike>),
}

/// Terminal read policy reported by a tty driver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TtyReadPolicy {
    /// Whether the terminal is in canonical mode.
    pub canonical: bool,
    /// Minimum bytes for a non-canonical read (`VMIN`).
    pub vmin: usize,
    /// Inter-byte timeout in deciseconds (`VTIME`).
    pub vtime: u64,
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

    /// Whether this device implements tty semantics.
    fn is_tty(&self) -> bool {
        false
    }

    /// Returns the terminal read policy when this device implements tty semantics.
    fn tty_read_policy(&self) -> Option<TtyReadPolicy> {
        None
    }

    /// Reads from a tty and reports the policy sampled under the terminal's
    /// serialization.
    ///
    /// `snapshot` is the VMIN/VTIME snapshot of an in-progress read; `None`
    /// asks for the first attempt, whose returned policy becomes that
    /// snapshot. Linux keeps these locals across sleeps and releases
    /// `termios_rwsem` while waiting, so a concurrent `TCSETS` completes but
    /// cannot change this read's decisions. Non-tty devices return `None`.
    fn read_tty_policy_at(
        &self,
        _buf: &mut [u8],
        _snapshot: Option<TtyReadPolicy>,
    ) -> Option<(TtyReadPolicy, VfsResult<(usize, u64)>)> {
        None
    }

    /// Reads one RAW tty chunk (the pty master stream) and reports the take
    /// id WITHOUT committing it: the caller commits only the bytes delivered
    /// to user memory via [`Self::commit_tty_bytes`], exactly like the chunks
    /// from `read_tty_policy_at`. `Ok((0, 0))` is EOF (the peer is closed and
    /// the queue is drained). Devices without a raw stream return `None`.
    fn read_tty_raw_at(&self, _buf: &mut [u8]) -> Option<VfsResult<(usize, u64)>> {
        None
    }

    /// Commits a tty chunk take after its user copy. `delivered` is the
    /// number of bytes that reached user memory; only that prefix is
    /// consumed and the un-delivered suffix of the chunk taken by
    /// `read_tty_policy_at` becomes readable again at its original stream
    /// position (Linux advances the tty read buffer only past the bytes
    /// `copy_to_iter` actually copied). A take id whose chunk was discarded
    /// by a concurrent `TCIFLUSH`/`TCSETSF` finds nothing to restore: the
    /// flush wins, as in Linux where consumption runs under `termios_rwsem`.
    /// Non-tty devices never short-copy this way and keep the no-op.
    fn commit_tty_bytes(&self, _take_id: u64, _delivered: usize) {}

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
