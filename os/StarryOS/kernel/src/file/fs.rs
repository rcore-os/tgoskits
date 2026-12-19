use alloc::{borrow::Cow, boxed::Box, string::ToString, sync::Arc, vec::Vec};
use core::{
    ffi::c_int,
    hint::likely,
    ops::ControlFlow,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};

use ax_fs_ng::{
    file::FileCursor,
    vfs::{FileBackend, FileFlags, FsContext, ResolveFlags},
};
use ax_io::IoBufMut;
use axfs_ng_vfs::{
    DetachedMount, DirectoryCursor, DirectoryReadState, Location, Metadata, NodeFlags, NodeType,
    PinnedLocation, VfsResult,
};
use axpoll::{IoEvents, Pollable};
use linux_raw_sys::{
    general::{AT_EMPTY_PATH, AT_FDCWD, AT_SYMLINK_NOFOLLOW, O_APPEND, O_EXCL},
    ioctl::{FIONREAD, TIOCSCTTY},
};

use super::{FileLike, InodeKey, Kstat, StatfsIdentity, get_file_like};
use crate::{
    StarryError, StarryResult,
    device::{DeviceOpen, TtyReadPolicy, driver_at},
    file::{IoDst, IoSrc},
    mm::{SharedMapping, VmMutPtr, VmPtr},
    pseudofs::StarryLinkResolver,
    sync::Mutex,
    task::{
        PidIdentity, PidNumber, current_pid_view, current_user_task,
        future::{UserWaitOutcome, block_on_user, block_on_user_timeout, poll_io},
    },
};

// FusionIO/directFS atomic-write toggle used by MySQL.
const DFS_IOCTL_ATOMIC_WRITE_SET: u32 = 0x4004_9502;

/// Takes the context before invoking inode operations.
pub(crate) fn current_fs_snapshot() -> FsContext {
    let context = ax_fs_ng::vfs::current_fs_context();
    // Readers only copy an Arc. Give another CPU a short chance to finish
    // that copy before parking. Writers may sleep, so always bound the wait.
    for _ in 0..16 {
        if let Some(fs) = context.try_lock() {
            return fs
                .clone()
                .with_link_resolver(crate::pseudofs::starry_link_resolver);
        }
        core::hint::spin_loop();
    }
    let fs = context.lock().clone();
    fs.with_link_resolver(crate::pseudofs::starry_link_resolver)
}

pub(crate) fn fs_snapshot(dirfd: c_int) -> StarryResult<FsContext> {
    let fs = current_fs_snapshot();
    if dirfd == AT_FDCWD {
        Ok(fs)
    } else {
        let directory = Directory::from_fd(dirfd)?;
        Ok(fs.with_current_dir(directory.inner().clone())?)
    }
}

pub(crate) fn with_fs_snapshot<R>(
    dirfd: c_int,
    f: impl FnOnce(&FsContext) -> StarryResult<R>,
) -> StarryResult<R> {
    f(&fs_snapshot(dirfd)?)
}

pub enum ResolveAtResult {
    File(Location),
    Other(Arc<dyn FileLike>),
}

impl ResolveAtResult {
    pub fn into_file(self) -> Option<Location> {
        match self {
            Self::File(file) => Some(file),
            Self::Other(_) => None,
        }
    }

    pub fn stat(&self) -> StarryResult<Kstat> {
        match self {
            Self::File(file) => Ok(metadata_to_kstat(&file.metadata()?)),
            Self::Other(file_like) => file_like.stat(),
        }
    }
}

/// Resolves an actual file descriptor without interpreting AT_FDCWD.
pub fn resolve_fd(fd: c_int) -> StarryResult<ResolveAtResult> {
    Ok(resolve_open_file(get_file_like(fd)?))
}

pub(crate) fn resolve_open_file(file_like: Arc<dyn FileLike>) -> ResolveAtResult {
    if let Some(file) = file_like.downcast_ref::<File>() {
        // Use location() directly: backend() rejects PATH-only fds
        // (BadFileDescriptor) which would break fstat(O_PATH-fd).
        // man "O_PATH": fstat(2) is in the allowed-operations list.
        // Fixes bug-open-path-fstat-ebadf.
        ResolveAtResult::File(file.inner().location().clone())
    } else if let Some(file) = file_like
        .downcast_ref::<super::Pipe>()
        .and_then(super::Pipe::named_file)
    {
        ResolveAtResult::File(file.inner().location().clone())
    } else if let Some(dir) = file_like.downcast_ref::<Directory>() {
        ResolveAtResult::File(dir.inner().clone())
    } else {
        ResolveAtResult::Other(file_like)
    }
}

/// Resolves the same dirfd/empty-path contract with directory search admission.
pub(crate) fn resolve_at(
    dirfd: c_int,
    path: Option<&str>,
    flags: u32,
    cred: &crate::task::Cred,
) -> StarryResult<ResolveAtResult> {
    resolve_at_with_search(dirfd, path, flags, cred, AtTarget::Location)
}

/// Resolves a metadata target without reopening it, including terminal objects.
pub(crate) fn resolve_at_metadata(
    dirfd: c_int,
    path: Option<&str>,
    flags: u32,
    cred: &crate::task::Cred,
) -> StarryResult<ResolveAtResult> {
    resolve_at_with_search(dirfd, path, flags, cred, AtTarget::Metadata)
}

#[derive(Clone, Copy)]
enum AtTarget {
    Location,
    Metadata,
}

fn resolve_at_with_search(
    dirfd: c_int,
    path: Option<&str>,
    flags: u32,
    cred: &crate::task::Cred,
    target: AtTarget,
) -> StarryResult<ResolveAtResult> {
    match path {
        Some("") | None => {
            if flags & AT_EMPTY_PATH == 0 {
                return Err(StarryError::NotFound);
            }
            if dirfd == AT_FDCWD {
                return with_fs_snapshot(dirfd, |fs| {
                    Ok(ResolveAtResult::File(fs.current_dir().clone()))
                });
            }
            resolve_fd(dirfd)
        }
        Some(path) => {
            let dirfd = if path.starts_with('/') {
                AT_FDCWD
            } else {
                dirfd
            };
            with_fs_snapshot(dirfd, |fs| {
                let check_search = |dir: &Location| cred.check_search(dir);
                let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
                if matches!(target, AtTarget::Metadata) {
                    return Ok(
                        match fs.resolve_with_terminal(
                            path,
                            ResolveFlags::empty(),
                            follow,
                            &mut StarryLinkResolver,
                            check_search,
                        )? {
                            ControlFlow::Continue(location) => ResolveAtResult::File(location),
                            ControlFlow::Break(terminal) => {
                                ResolveAtResult::Other(terminal.into_file_like())
                            }
                        },
                    );
                }
                let location = if follow {
                    fs.resolve_checked(path, check_search)
                } else {
                    fs.resolve_no_follow_checked(path, check_search)
                }?;
                Ok(ResolveAtResult::File(location))
            })
        }
    }
}

fn metadata_to_kstat(metadata: &Metadata) -> Kstat {
    let ty = metadata.node_type as u8;
    let perm = metadata.mode.bits() as u32;
    let mode = ((ty as u32) << 12) | perm;
    Kstat {
        dev: metadata.device,
        ino: metadata.inode,
        mode,
        nlink: metadata.nlink as _,
        uid: metadata.uid,
        gid: metadata.gid,
        size: metadata.size,
        blksize: metadata.block_size as _,
        blocks: metadata.blocks,
        rdev: metadata.rdev,
        atime: metadata.atime,
        mtime: metadata.mtime,
        ctime: metadata.ctime,
    }
}

enum FileOwner {
    Process(Arc<PidIdentity>),
    ProcessGroup(Arc<PidIdentity>),
}

/// File wrapper for `ax_fs_ng::fops::File`.
pub struct File {
    inner: ax_fs_ng::File,
    open_flags: u32,
    device: Option<Arc<DeviceOpen>>,
    poll_source: Option<Arc<dyn Pollable + Send + Sync>>,
    nonblock: AtomicBool,
    owner: Mutex<Option<FileOwner>>,
    detached_mount: Option<DetachedMount>,
    _mount_use: PinnedLocation,
}

impl File {
    pub(crate) fn from_file_like(any: &Arc<dyn FileLike>) -> StarryResult<Arc<Self>> {
        if let Ok(file) = any.clone().downcast_arc::<File>() {
            return Ok(file);
        }
        // Memfd wraps a regular File and is meant to behave as one for
        // every read-data / size-changing syscall (lseek, fallocate,
        // sendfile, pread, pwrite, ...). Hand back the inner File so
        // those paths don't trip on the wrapper. Seal-aware ftruncate
        // already takes a separate Memfd::from_fd branch upstream.
        if let Some(memfd) = any.downcast_ref::<crate::file::memfd::Memfd>() {
            return Ok(memfd.inner().clone());
        }
        if let Some(mount_table) = any.downcast_ref::<crate::file::MountTableFile>() {
            return Ok(mount_table.inner().clone());
        }
        Err(if any.is::<Directory>() {
            StarryError::IsADirectory
        } else {
            StarryError::InvalidInput
        })
    }

    pub fn new(inner: ax_fs_ng::File, open_flags: u32) -> VfsResult<Self> {
        let poll_source = crate::pseudofs::poll_source(inner.location().entry());
        Self::with_io(inner, open_flags, None, poll_source)
    }

    pub(crate) fn new_detached_mount(mount: DetachedMount, open_flags: u32) -> VfsResult<Self> {
        use ax_fs_ng::vfs::{FileBackend, FileFlags};

        let inner =
            ax_fs_ng::File::new(FileBackend::Direct(mount.root_location()), FileFlags::PATH);
        let mut file = Self::new(inner, open_flags)?;
        file.detached_mount = Some(mount);
        Ok(file)
    }

    pub(crate) fn detached_mount(&self) -> Option<&DetachedMount> {
        self.detached_mount.as_ref()
    }

    /// Opens a known device inode for startup or a driver-owned file session.
    pub(crate) fn open_device(inner: ax_fs_ng::File, open_flags: u32) -> VfsResult<Self> {
        let driver = driver_at(inner.location())?;
        let device = DeviceOpen::new(driver, open_flags & O_EXCL != 0)?;
        Self::new_device(inner, open_flags, device)
    }

    pub(crate) fn new_device(
        inner: ax_fs_ng::File,
        open_flags: u32,
        device: Arc<DeviceOpen>,
    ) -> VfsResult<Self> {
        Self::with_io(
            inner.bind_opened_io(device.clone()),
            open_flags,
            Some(device.clone()),
            Some(device),
        )
    }

    fn with_io(
        inner: ax_fs_ng::File,
        open_flags: u32,
        device: Option<Arc<DeviceOpen>>,
        poll_source: Option<Arc<dyn Pollable + Send + Sync>>,
    ) -> VfsResult<Self> {
        let mount_use = match inner.mount_lease() {
            Some(pin) => pin.clone(),
            None => PinnedLocation::new(inner.location().clone())?,
        };
        Ok(Self {
            inner,
            open_flags,
            device,
            poll_source,
            nonblock: AtomicBool::new(false),
            owner: Mutex::new(None),
            detached_mount: None,
            _mount_use: mount_use,
        })
    }

    fn owner_state(&self) -> StarryResult<&Mutex<Option<FileOwner>>> {
        // File also wraps devices and path-only handles, which keep their prior behavior.
        if self.inner.is_path() || self.inner.location().node_type() != NodeType::RegularFile {
            return Err(StarryError::NotATty);
        }
        Ok(&self.owner)
    }

    pub fn inner(&self) -> &ax_fs_ng::File {
        &self.inner
    }
}

impl File {
    fn node_flags(&self) -> NodeFlags {
        self.device
            .as_ref()
            .map_or_else(|| self.inner.io_flags(), |device| device.driver.flags())
    }

    fn is_blocking(&self) -> bool {
        self.node_flags().contains(NodeFlags::BLOCKING)
    }

    /// Runs a device's own wait ahead of a blocking read; O_NONBLOCK readers
    /// skip it and take the device's EAGAIN.
    pub fn wait_device_readable(&self, task: &crate::task::UserTaskRef) -> StarryResult {
        if !self.nonblocking()
            && let Some(device) = &self.device
        {
            device.driver.wait_readable(task)?;
        }
        Ok(())
    }

    /// Use the borrowed writer for an ordered transfer, including poll retries.
    pub(crate) fn write_with_cursor(
        &self,
        src: &mut IoSrc,
        mut cursor: Option<&mut FileCursor<'_>>,
    ) -> StarryResult<usize> {
        let inner = self.inner();
        let packet_record = if !self.is_blocking() && self.node_flags().contains(NodeFlags::PACKET)
        {
            inner.access(FileFlags::WRITE)?;
            Some(Self::stage_packet_record(src)?)
        } else {
            None
        };
        let mut write = |src: &mut IoSrc| match cursor.as_deref_mut() {
            Some(writer) => writer.write(src),
            None => inner.write(src),
        };
        let result: StarryResult<usize> = if likely(self.is_blocking()) {
            Ok(write(src)?)
        } else {
            let task = current_user_task();
            block_on_user(
                &task,
                poll_io(self, IoEvents::OUT, self.nonblocking(), || {
                    if let Some(record) = &packet_record {
                        Ok(write(&mut record.as_slice())?)
                    } else {
                        Ok(write(&mut *src)?)
                    }
                }),
            )
            .into_result()?
        };
        if let Ok(bytes) = result
            && bytes > 0
        {
            let path = path_for(inner.location()).into_owned();
            crate::file::inotify::notify_modify_path(&path);
        }
        result
    }

    /// Whether this file's device implements tty semantics.
    pub(crate) fn is_tty(&self) -> bool {
        self.device
            .as_ref()
            .is_some_and(|device| device.driver.is_tty())
    }

    /// Reads from this file at `offset` without moving the file cursor.
    ///
    /// This is the `read_iter`-equivalent entry shared by io_uring and legacy
    /// AIO: a tty has no seekable position, so the offset is ignored and the
    /// read follows the line-discipline `VMIN`/`VTIME` rules. Synchronous
    /// `pread64`/`preadv` apply the `FMODE_PREAD` capability gate separately
    /// through [`File::check_positional_read`] before importing user buffers.
    pub fn read_at<W: crate::file::WriteBuf>(&self, mut dst: W, offset: u64) -> StarryResult<usize> {
        if self.is_tty() {
            FileLike::read(self, &mut dst)
        } else {
            Ok(self.inner().read_at(dst, offset)?)
        }
    }

    /// Rejects positioned reads on files without the `FMODE_PREAD` capability.
    ///
    /// `tty_open` calls `nonseekable_open`, which clears `FMODE_PREAD`, so
    /// `ksys_pread64`/`do_preadv` report `ESPIPE` on a tty instead of consuming
    /// terminal input (fs/open.c:1560-1563, fs/read_write.c:753-766). The
    /// check runs before any user-buffer import because Linux tests the
    /// capability before the iovec: an unreadable iovec still reports `ESPIPE`.
    pub fn check_positional_read(&self) -> StarryResult<()> {
        if self.is_tty() {
            return Err(StarryError::from(crate::Errno::ESPIPE));
        }
        Ok(())
    }

    /// Returns the tty read policy when this file's device owns a line
    /// discipline. The pty master and non-tty devices return `None`.
    pub(crate) fn tty_read_policy(&self) -> Option<TtyReadPolicy> {
        self.device
            .as_ref()
            .and_then(|device| device.driver.tty_read_policy())
    }

    /// Reads one non-blocking chunk from a tty and reports the policy sampled
    /// under the terminal's serialization lock.
    ///
    /// `snapshot` carries the VMIN/VTIME values of an in-progress read; `None`
    /// starts a new read. The driver samples the current policy and copies
    /// input in one critical section, releasing its lock before the caller can
    /// sleep. The chunk is copied through a bounded kernel buffer because the
    /// driver interface takes a slice; a user-copy fault mid-chunk stops at the
    /// fault point and reports the copied prefix in [`TtyChunk`], so the caller
    /// can end the read with a short count instead of losing it.
    fn read_tty_chunk(
        &self,
        dst: &mut IoDst,
        snapshot: Option<TtyReadPolicy>,
    ) -> StarryResult<(TtyReadPolicy, StarryResult<TtyChunk>)> {
        let device = self.device.as_ref().ok_or(StarryError::NotATty)?;
        let len = dst.remaining_mut().min(4096);
        if len == 0 {
            return Err(StarryError::InvalidInput);
        }
        let mut buf = [0u8; 4096];
        let (policy, read) = device
            .driver
            .read_tty_policy_at(&mut buf[..len], snapshot)
            .ok_or(StarryError::NotATty)?;
        let canonical = policy.canonical;
        let chunk = match read.map_err(StarryError::from) {
            Ok((taken, take_id)) => {
                // One partial copy stops at the fault point and reports its
                // prefix; only a fault before the first byte fails the read,
                // because no count is observable then. Either way the commit
                // consumes only the bytes that reached user memory and the
                // un-delivered suffix of the taken chunk becomes readable
                // again at its stream position: Linux's do_tty_read advances
                // the read buffer only past the bytes copy_to_iter actually
                // copied.
                match dst.write_partial(&buf[..taken]) {
                    Ok(copied) => {
                        device.driver.commit_tty_bytes(take_id, copied);
                        Ok(TtyChunk {
                            taken,
                            copied,
                            canonical,
                        })
                    }
                    Err(err) => {
                        device.driver.commit_tty_bytes(take_id, 0);
                        Err(StarryError::from(err))
                    }
                }
            }
            Err(err) => Err(err),
        };
        Ok((policy, chunk))
    }

    /// One raw (pty master) chunk with the same take/commit discipline as
    /// [`Self::read_tty_chunk`]: only the bytes that reached user memory are
    /// consumed and the un-delivered suffix becomes readable again at its
    /// stream position. `taken == 0` in the result is EOF (or a zero-length
    /// destination, which completes with 0 like Linux's `n_tty_read`).
    fn read_tty_raw_chunk(&self, dst: &mut IoDst) -> StarryResult<Option<TtyChunk>> {
        let device = self.device.as_ref().ok_or(StarryError::NotATty)?;
        let len = dst.remaining_mut().min(4096);
        if len == 0 {
            // Callers short-circuit zero-length reads first (like
            // `read_tty_with_policy` and `read_raw_tty_aio`); an empty
            // destination reaching the chunk is a no-op, never `InvalidInput`.
            return Ok(Some(TtyChunk {
                taken: 0,
                copied: 0,
                canonical: false,
            }));
        }
        let mut buf = [0u8; 4096];
        let Some(read) = device.driver.read_tty_raw_at(&mut buf[..len]) else {
            return Ok(None);
        };
        let (taken, take_id) = read.map_err(StarryError::from)?;
        match dst.write_partial(&buf[..taken]) {
            Ok(copied) => {
                device.driver.commit_tty_bytes(take_id, copied);
                Ok(Some(TtyChunk {
                    taken,
                    copied,
                    canonical: false,
                }))
            }
            Err(err) => {
                device.driver.commit_tty_bytes(take_id, 0);
                Err(StarryError::from(err))
            }
        }
    }

    fn stage_packet_record(src: &mut IoSrc<'_>) -> StarryResult<Vec<u8>> {
        let len = src.remaining();
        if len > ax_fs_ng::file::MAX_PACKET_RECORD {
            return Err(StarryError::InvalidInput);
        }
        let mut record = Vec::new();
        record
            .try_reserve_exact(len)
            .map_err(|_| StarryError::NoMemory)?;
        record.resize(len, 0);
        src.read_exact(&mut record)?;
        Ok(record)
    }
}

/// One raw-tty read attempt: drain what is queued into `dst` with the
/// take/commit discipline and report the delivered count. `WouldBlock`
/// means the queue is empty while the peer is open; `Ok(0)` is EOF. A
/// user-copy fault with progress returns the delivered prefix (the restored
/// suffix stays readable); a zero-progress fault reports the error. This is
/// the pty master's twin of the `read_tty_with_policy` loop — Linux runs
/// master and slave through the same `tty_read` read_iter copy discipline.
pub(crate) fn read_tty_raw_stream(file: &File, dst: &mut IoDst) -> StarryResult<usize> {
    if dst.remaining_mut() == 0 {
        return Ok(0);
    }
    let mut total = 0;
    loop {
        match file.read_tty_raw_chunk(dst) {
            Ok(None) => return Err(StarryError::NotATty),
            Ok(Some(chunk)) => {
                total += chunk.copied;
                if chunk.taken == 0 || chunk.copied < chunk.taken {
                    // EOF, or a short copy ends the read: Linux's do_tty_read
                    // returns the delivered prefix and leaves the rest.
                    return Ok(total);
                }
                if dst.remaining_mut() == 0 {
                    return Ok(total);
                }
            }
            Err(error) => return if total > 0 { Ok(total) } else { Err(error) },
        }
    }
}

fn path_for(loc: &Location) -> Cow<'static, str> {
    loc.absolute_path()
        .map_or_else(|_| "<error>".into(), |f| Cow::Owned(f.to_string()))
}

/// One non-blocking tty read attempt: `taken` bytes popped from the line
/// discipline, `copied` of which reached user memory.
///
/// `copied < taken` means the user copy faulted at `copied`, and the read must
/// end with a short count of `total + copied`: the prefix is already visible
/// to the user and must not be folded into an error (Linux's `do_tty_read`
/// stops when `copy_to_iter` returns short). `canonical` is the canonical-mode
/// flag sampled together with this chunk's policy.
pub(crate) struct TtyChunk {
    pub taken: usize,
    pub copied: usize,
    /// Canonical-mode flag sampled together with this chunk's policy.
    pub canonical: bool,
}

/// Outcome of one wait for tty input under the `VTIME` policy.
pub(crate) enum TtyWait<T> {
    /// The wait completed with the read operation's result.
    Ready(T),
    /// The inter-byte timer expired before the byte target was reached.
    TimedOut,
    /// The wait was interrupted (signal delivery or worker teardown).
    Interrupted,
}

/// Reads a blocking tty, snapshotting its policy once for the whole read.
///
/// The first attempt samples the terminal policy under the tty's serialization
/// lock and returns it as this read's VMIN/VTIME snapshot. Linux's
/// `n_tty_read` takes that snapshot once before its wait loop and releases
/// `termios_rwsem` while sleeping, so a concurrent `TCSETS` completes but does
/// not change these decisions.
///
/// `VMIN=0` starts the `VTIME` timer at the call; `VMIN>0, VTIME>0` starts it
/// only after the first byte arrives and restarts it after every chunk of new
/// bytes, matching Linux's inter-byte timer. `VTIME=0` waits without a deadline
/// until `min(VMIN, count)` bytes arrive. The tty layer returns available bytes
/// without waiting for `VMIN`, so this function accumulates them until the byte
/// target or the timeout is reached.
///
/// `wait` blocks until the operation passed to it returns a result other than
/// `WouldBlock` or an optional relative deadline expires. User reads resolve
/// signals in that wait; kernel-worker reads (legacy AIO) resolve worker
/// teardown instead.
pub(crate) fn read_tty_with_policy<W>(
    file: &File,
    dst: &mut IoDst,
    mut wait: W,
) -> StarryResult<usize>
where
    W: FnMut(
        Option<Duration>,
        &mut dyn FnMut() -> StarryResult<TtyChunk>,
    ) -> TtyWait<StarryResult<TtyChunk>>,
{
    // Linux's vfs_read returns 0 for a zero-length request before reaching the
    // driver. Without this check the first attempt below would wait for input
    // even though the caller provided no buffer space.
    let count = dst.remaining_mut();
    if count == 0 {
        return Ok(0);
    }

    // Sample the policy while the tty lock is held and try to satisfy the read
    // in the same critical section. This first policy is the VMIN/VTIME
    // snapshot for the whole read, as in Linux's `n_tty_read`.
    let (policy, first) = file.read_tty_chunk(dst, None)?;
    let mut total = match first {
        // EOF or a legal zero-length read.
        Ok(chunk) if chunk.taken == 0 => return Ok(0),
        // A partial user copy ends the read with its short count.
        Ok(chunk) if chunk.copied < chunk.taken => return Ok(chunk.copied),
        Ok(chunk) => chunk.copied,
        Err(err) if err.is_would_block() => 0,
        Err(err) => return Err(err),
    };

    // POSIX: VTIME applies only to non-canonical reads; a canonical read has
    // no deadline and waits for its line.
    let timeout = (!policy.canonical && policy.vtime > 0)
        .then(|| Duration::from_millis(policy.vtime.saturating_mul(100)));

    // The canonical flag can change while the read sleeps; the VMIN/VTIME
    // snapshot cannot. A canonical policy on this first sample means the read
    // entered in canonical mode (or the mode changed before this attempt):
    // wait for one chunk and return it, as Linux's n_tty_read does when it
    // copies a canonical line.
    if policy.canonical || policy.vmin == 0 {
        if total > 0 {
            return Ok(total);
        }
        let mut operation = || {
            file.read_tty_chunk(dst, Some(policy))
                .and_then(|(_, chunk)| chunk)
        };
        return match wait(timeout, &mut operation) {
            // EOF (`taken == 0`) returns 0 and a partial user copy returns
            // its short count; both end this single-shot read at `copied`.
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
        // No timer runs before the first byte, and `VTIME=0` never runs one.
        // Afterwards every returned chunk restarts the inter-byte timer, as
        // Linux does with `timeout = time` while the minimum is still unmet.
        let deadline = match timeout {
            Some(timeout) if total > 0 => Some(timeout),
            _ => None,
        };
        let mut operation = || {
            file.read_tty_chunk(dst, Some(policy))
                .and_then(|(_, chunk)| chunk)
        };
        match wait(deadline, &mut operation) {
            TtyWait::Ready(Ok(chunk)) => {
                // EOF or hangup: return what was already transferred.
                if chunk.taken == 0 {
                    return Ok(total);
                }
                total += chunk.copied;
                // A partial user copy ends the read at the fault point: the
                // prefix is already in user memory, so report it as a short
                // read instead of failing with EFAULT (Linux's `do_tty_read`
                // stops when `copy_to_iter` returns short).
                if chunk.copied < chunk.taken {
                    return Ok(total);
                }
                // A canonical copy is a complete line: Linux's n_tty_read
                // breaks out after copying it, so the entry VMIN no longer
                // gates this read.
                if chunk.canonical {
                    return Ok(total);
                }
                if total >= target {
                    return Ok(total);
                }
            }
            // Linux's n_tty_read returns the completed prefix once bytes have
            // reached the user buffer; a later copy or device error must not
            // discard the progress the caller can already observe.
            TtyWait::Ready(Err(err)) => {
                return if total > 0 { Ok(total) } else { Err(err) };
            }
            // POSIX: a timed-out read returns the bytes already transferred.
            TtyWait::TimedOut => return Ok(total),
            // A signal after bytes were transferred returns the partial count;
            // with no data yet the read fails with EINTR.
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

/// User-context wait for [`read_tty_with_policy`]: signal delivery and the
/// inter-byte deadline both terminate one wait.
fn read_tty_with_policy_user(file: &File, dst: &mut IoDst) -> StarryResult<usize> {
    let task = current_user_task();
    read_tty_with_policy(file, dst, |deadline, operation| {
        match block_on_user_timeout(
            &task,
            deadline,
            poll_io(file, IoEvents::IN, false, operation),
        ) {
            UserWaitOutcome::Ready(result) => TtyWait::Ready(result),
            UserWaitOutcome::TimedOut => TtyWait::TimedOut,
            UserWaitOutcome::Interrupted => TtyWait::Interrupted,
        }
    })
}

impl FileLike for File {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Mounted(self.inner.location()))
    }

    fn validate_write_access(&self) -> StarryResult {
        if self.inner().flags().contains(FileFlags::WRITE) && !self.inner().is_path() {
            Ok(())
        } else {
            Err(StarryError::BadFileDescriptor)
        }
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        let inner = self.inner();
        // Every blocking tty read samples VMIN/VTIME on the first attempt and
        // releases the terminal lock before sleeping. Linux releases
        // `termios_rwsem` while sleeping, so a concurrent `TCSETS` completes
        // but does not change this read's decisions. The pty master carries
        // no termios (`tty_read_policy` is `None`) and reads through the raw
        // take/commit helper instead: `read_tty_policy_at` reports
        // `WouldBlock` for it forever, so the policy helper would never
        // finish, and the generic staging path would drop the un-copied
        // suffix of a torn copy.
        if self.tty_read_policy().is_some() && !self.nonblocking() {
            return read_tty_with_policy_user(self, dst);
        }
        let raw_tty = self.is_tty() && self.tty_read_policy().is_none();
        if raw_tty && dst.remaining_mut() == 0 {
            // Linux completes a zero-length read with 0 without entering any
            // wait loop (`n_tty_read`'s `while (nr)` never starts), so the
            // raw (pty master) path must neither reject it nor wait for input
            // readiness first. This mirrors the `count == 0` short-circuit in
            // `read_tty_with_policy` and the `remaining_mut() == 0` one in
            // `read_raw_tty_aio`.
            return Ok(0);
        }
        if likely(self.is_blocking()) && !raw_tty {
            Ok(inner.read(dst)?)
        } else {
            let task = current_user_task();
            self.wait_device_readable(&task)?;
            block_on_user(
                &task,
                poll_io(self, IoEvents::IN, self.nonblocking(), || {
                    if raw_tty {
                        read_tty_raw_stream(self, &mut *dst)
                    } else {
                        Ok(inner.read(&mut *dst)?)
                    }
                }),
            )
            .into_result()?
        }
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        self.write_with_cursor(src, None)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Ok(metadata_to_kstat(&self.inner().location().metadata()?))
    }

    fn inode_key(&self) -> Option<InodeKey> {
        Some(InodeKey::for_location(self.inner().location()))
    }

    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> StarryResult<usize> {
        let loc = self.inner().backend()?.location();
        if cmd == TIOCSCTTY
            && let Some(result) = crate::pseudofs::dev::tty::bind_pty_at_location(loc.clone())
        {
            return result;
        }
        match cmd {
            DFS_IOCTL_ATOMIC_WRITE_SET => {
                let _enabled: u32 = (arg as *const u32).vm_read(current)?;
                Ok(0)
            }
            FIONREAD if !self.inner.is_path() && loc.node_type() == NodeType::RegularFile => {
                // Linux do_vfs_ioctl reports inode size minus the open file position as a
                // signed 32-bit int, keeping the difference through truncation.
                let position = self.inner.position().ok_or(StarryError::NotATty)?;
                let size = loc.len()?;
                let available = (size as i128).wrapping_sub(position as i128) as i32;
                (arg as *mut i32).vm_write(current, available)?;
                Ok(0)
            }
            _ => {
                if let Some(device) = &self.device {
                    Ok(device.driver.ioctl(current, cmd, arg)?)
                } else {
                    Err(StarryError::NotATty)
                }
            }
        }
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> StarryResult<Option<SharedMapping>> {
        let Some(device) = &self.device else {
            return Ok(None);
        };
        let flags = self.inner().flags();
        Ok(device
            .driver
            .shared_mapping(offset, length)
            .map(|mapping| mapping.with_file_access(flags)))
    }

    fn file_mmap(&self) -> StarryResult<(FileBackend, FileFlags)> {
        Ok((self.inner().backend()?.clone(), self.inner().flags()))
    }

    fn set_nonblocking(&self, flag: bool) -> StarryResult {
        self.nonblock.store(flag, Ordering::Release);
        Ok(())
    }

    fn nonblocking(&self) -> bool {
        self.nonblock.load(Ordering::Acquire)
    }

    fn owner(&self) -> StarryResult<i32> {
        // Keep the owner stable until its role and namespace number have been checked.
        let owner = self.owner_state()?.lock();
        let Some(owner) = owner.as_ref() else {
            return Ok(0);
        };
        let view = current_pid_view();
        let (number, is_group) = match owner {
            FileOwner::Process(identity) => (
                view.visible_number(identity)
                    .filter(|_| identity.has_public_process()),
                false,
            ),
            FileOwner::ProcessGroup(identity) => (
                view.visible_number(identity).filter(|_| {
                    identity
                        .process_group()
                        .is_some_and(|group| group.has_attached_process())
                }),
                true,
            ),
        };
        let number = number
            .and_then(|number| i32::try_from(number.get()).ok())
            .unwrap_or(0);
        Ok(if is_group { -number } else { number })
    }

    fn set_owner(&self, owner: i32) -> StarryResult {
        let state = self.owner_state()?;
        let magnitude = owner.checked_abs().ok_or(StarryError::InvalidInput)?;
        let target = if let Some(number) = PidNumber::new(magnitude as u32) {
            // Like find_vpid(), lookup does not require the selected role to be attached yet.
            let identity = current_pid_view().resolve_identity(number)?;
            Some(if owner < 0 {
                FileOwner::ProcessGroup(identity)
            } else {
                FileOwner::Process(identity)
            })
        } else {
            None
        };
        let previous = core::mem::replace(&mut *state.lock(), target);
        drop(previous);
        Ok(())
    }

    fn append(&self) -> bool {
        self.inner().flags().contains(FileFlags::APPEND)
    }

    fn set_append(&self, flag: bool) -> StarryResult {
        self.inner().set_flag(FileFlags::APPEND, flag);
        Ok(())
    }

    fn open_flags(&self) -> u32 {
        self.open_flags
    }

    fn path(&self) -> Cow<'_, str> {
        path_for(self.inner.location())
    }

    fn from_fd(fd: c_int) -> StarryResult<Arc<Self>>
    where
        Self: Sized + 'static,
    {
        Self::from_file_like(&get_file_like(fd)?)
    }
}
impl Pollable for File {
    fn poll(&self) -> IoEvents {
        self.poll_source
            .as_deref()
            .map_or(IoEvents::IN | IoEvents::OUT, Pollable::poll)
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        if let Some(source) = &self.poll_source {
            // SAFETY: the caller is in task or deferred context and the
            // opened file owns its poll source.
            unsafe { source.register_shared(sink, events) };
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        if let Some(source) = &self.poll_source {
            // SAFETY: the caller is in task or deferred context and the
            // opened file owns its poll source.
            unsafe { source.register_exclusive(sink, events) };
        }
    }
}

/// Directory wrapper for `ax_fs_ng::fops::Directory`.
pub struct Directory {
    // Serialize the complete getdents/lseek transition for one open file
    // description. This is a sleepable mutex because filesystem reads may
    // block; dup/fork share the Directory and therefore this position.
    pub(crate) position: Mutex<DirectoryPosition>,
    /// Open flags including the live append bit shared by dup and fork.
    /// Updating O_APPEND does not publish any other state.
    open_flags: AtomicU32,
    /// Whether this is the original handle returned by fsmount(2).
    /// Reopening it as a normal directory deliberately drops this authority.
    detached_mount: Option<DetachedMount>,
    // Keep the admitted lease through directory read-state destruction.
    inner: PinnedLocation,
}

pub(crate) struct DirectoryPosition {
    pub(crate) cursor: DirectoryCursor,
    pub(crate) read_state: Option<Box<dyn DirectoryReadState>>,
}

impl Directory {
    pub fn new(inner: Location, open_flags: u32) -> VfsResult<Self> {
        Self::from_admitted(PinnedLocation::new(inner)?, open_flags)
    }

    /// Consumes an already admitted directory without acquiring another lease.
    pub(crate) fn from_admitted(inner: PinnedLocation, open_flags: u32) -> VfsResult<Self> {
        Self::with_kind(inner, open_flags, None)
    }

    pub(crate) fn new_detached_mount(mount: DetachedMount, open_flags: u32) -> VfsResult<Self> {
        let pin = PinnedLocation::new(mount.root_location())?;
        Self::with_kind(pin, open_flags, Some(mount))
    }

    fn with_kind(
        inner: PinnedLocation,
        open_flags: u32,
        detached_mount: Option<DetachedMount>,
    ) -> VfsResult<Self> {
        inner.check_is_dir()?;
        Ok(Self {
            inner,
            position: Mutex::new(DirectoryPosition {
                cursor: DirectoryCursor::START,
                read_state: None,
            }),
            open_flags: AtomicU32::new(open_flags),
            detached_mount,
        })
    }

    /// Get the inner node of the directory.
    pub fn inner(&self) -> &Location {
        self.inner.location()
    }

    pub(crate) fn detached_mount(&self) -> Option<&DetachedMount> {
        self.detached_mount.as_ref()
    }
}

impl FileLike for Directory {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Mounted(self.inner()))
    }

    fn supports_epoll(&self) -> bool {
        false
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::BadFileDescriptor)
    }

    fn read(&self, _dst: &mut IoDst) -> StarryResult<usize> {
        Err(StarryError::IsADirectory)
    }

    fn write(&self, _src: &mut IoSrc) -> StarryResult<usize> {
        // Directories cannot be opened for writing, so any write attempt
        // means the fd is not open for writing → EBADF.
        // Linux VFS checks FMODE_WRITE before reaching the filesystem layer.
        Err(StarryError::BadFileDescriptor)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Ok(metadata_to_kstat(&self.inner.metadata()?))
    }

    fn inode_key(&self) -> Option<InodeKey> {
        Some(InodeKey::for_location(&self.inner))
    }

    fn open_flags(&self) -> u32 {
        self.open_flags.load(Ordering::Relaxed)
    }

    fn append(&self) -> bool {
        self.open_flags() & O_APPEND != 0
    }

    fn set_append(&self, append: bool) -> StarryResult {
        if append {
            self.open_flags.fetch_or(O_APPEND, Ordering::Relaxed);
        } else {
            self.open_flags.fetch_and(!O_APPEND, Ordering::Relaxed);
        }
        Ok(())
    }

    fn path(&self) -> Cow<'_, str> {
        path_for(&self.inner)
    }

    fn from_fd(fd: c_int) -> StarryResult<Arc<Self>> {
        get_file_like(fd)?
            .downcast_arc()
            .map_err(|_| StarryError::NotADirectory)
    }
}
impl Pollable for Directory {
    fn poll(&self) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
    }
}
#[cfg(all(test, not(axtest)))]
fn metadata_to_kstat_conversion_rules_hold_for_test() -> bool {
    use axfs_ng_vfs::{DeviceId, FileTime, Metadata};

    // Create a Metadata with known values.
    let meta = Metadata {
        device: 42,
        inode: 100,
        nlink: 3,
        mode: axfs_ng_vfs::NodePermission::from_bits_truncate(0o644),
        node_type: axfs_ng_vfs::NodeType::RegularFile,
        uid: 1000,
        gid: 1000,
        size: 4096,
        block_size: 512,
        blocks: 8,
        rdev: DeviceId::default(),
        atime: FileTime::from_secs(1000),
        mtime: FileTime::new(2000, 500_000_000).unwrap(),
        ctime: FileTime::new(-1, 999_000_000).unwrap(),
    };

    let kstat = metadata_to_kstat(&meta);

    // Verify key fields are correctly transferred.
    kstat.dev == 42
        && kstat.ino == 100
        && kstat.nlink == 3
        && kstat.uid == 1000
        && kstat.gid == 1000
        && kstat.size == 4096
        && kstat.blksize == 512
        && kstat.blocks == 8
        && kstat.ctime == FileTime::new(-1, 999_000_000).unwrap()
        // mode should have type bits (S_IFREG=0100000) OR'd with 0644.
        && (kstat.mode >> 12) == (axfs_ng_vfs::NodeType::RegularFile as u32)
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn metadata_to_kstat_conversion_rules_hold() {
        assert!(super::metadata_to_kstat_conversion_rules_hold_for_test());
    }
}
