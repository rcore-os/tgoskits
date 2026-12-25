use alloc::{borrow::Cow, boxed::Box, string::ToString, sync::Arc, vec::Vec};
use core::{
    ffi::c_int,
    hint::likely,
    ops::ControlFlow,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use ax_fs_ng::{
    file::FileCursor,
    vfs::{FileBackend, FileFlags, FsContext, ResolveFlags},
};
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
    Errno, StarryError, StarryResult,
    device::{DeviceOpen, driver_at},
    file::{IoDst, IoSrc},
    mm::{SharedMapping, VmMutPtr, VmPtr},
    pseudofs::StarryLinkResolver,
    sync::Mutex,
    task::{
        PidIdentity, PidNumber, current_pid_view, current_user_task,
        future::{block_on_user, poll_io},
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

    /// Reject explicit offsets before checking access direction or importing
    /// user buffers, as Linux does for nonseekable device descriptions.
    pub(crate) fn validate_positioned_io(&self) -> StarryResult {
        self.inner.access(FileFlags::empty())?;
        if self
            .device
            .as_ref()
            .is_some_and(|device| !device.driver.supports_positioned_io())
        {
            return Err(Errno::ESPIPE.into());
        }
        Ok(())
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

    fn stream_write_lock(&self) -> Option<&crate::sync::Mutex<()>> {
        let flags = self.node_flags();
        if self.inner.has_position()
            || !flags.contains(NodeFlags::STREAM)
            || flags.intersects(NodeFlags::BLOCKING | NodeFlags::PACKET)
        {
            return None;
        }
        self.device
            .as_ref()
            .and_then(|device| device.driver.stream_write_lock())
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
        let has_cursor = cursor.is_some();
        let mut write = |src: &mut IoSrc| match cursor.as_deref_mut() {
            Some(writer) => writer.write(src),
            None => inner.write(src),
        };
        let result: StarryResult<usize> = if likely(self.is_blocking()) {
            Ok(write(src)?)
        } else if let Some(record) = &packet_record {
            let task = current_user_task();
            block_on_user(
                &task,
                poll_io(self, IoEvents::OUT, self.nonblocking(), || {
                    Ok(write(&mut record.as_slice())?)
                }),
            )
            .into_result()?
        } else if !has_cursor
            && let Some(write_lock) = self.stream_write_lock()
        {
            inner.access(FileFlags::WRITE)?;
            let task = current_user_task();
            let nonblocking = self.nonblocking();
            let write_guard = crate::sync::lock_mutex_for_user(write_lock, &task, nonblocking)?;
            let device = self
                .device
                .as_ref()
                .expect("stream write retry requires an open device");
            let write_result =
                write_stream_staged(src, nonblocking, ax_io::DEFAULT_BUF_SIZE, |slice| {
                    if slice.is_empty() {
                        return Ok(inner.write_stream_once(&[])?);
                    }
                    block_on_user(
                        &task,
                        poll_io(self, IoEvents::OUT, nonblocking, || {
                            Ok(inner.write_stream_once(slice)?)
                        }),
                    )
                    .into_result()?
                });
            drop(write_guard);
            device.driver.on_stream_write_unlocked();
            write_result
        } else {
            let task = current_user_task();
            block_on_user(
                &task,
                poll_io(self, IoEvents::OUT, self.nonblocking(), || {
                    Ok(write(&mut *src)?)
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

/// Stages a user byte-stream source in bounded heap chunks (`<= chunk_limit`)
/// and drives readiness-based retries without re-reading `src`.
///
/// Contract:
/// - `write_chunk` receives an immutable slice of staged input bytes and
///   returns the number of **input bytes consumed** (`0..=slice.len()`).
/// - Zero-length writes invoke `write_chunk(&[])` directly without allocating.
/// - Blocking writes loop until all staged bytes are consumed or `write_chunk`
///   returns `Ok(0)` / an error.
/// - Once `total > 0` input bytes have been consumed, a subsequent error
///   (interruption, `EAGAIN` on a later chunk, peer `EIO`, or source fault)
///   returns `Ok(total)` so committed progress is never lost.
fn write_stream_staged<S, F>(
    src: &mut S,
    nonblocking: bool,
    chunk_limit: usize,
    mut write_chunk: F,
) -> StarryResult<usize>
where
    S: ax_io::Read + ax_io::IoBuf + ?Sized,
    F: FnMut(&[u8]) -> StarryResult<usize>,
{
    let remaining = src.remaining();
    if remaining == 0 {
        return write_chunk(&[]);
    }
    let cap = remaining.min(chunk_limit.max(1));
    let mut chunk = Vec::new();
    chunk
        .try_reserve_exact(cap)
        .map_err(|_| StarryError::NoMemory)?;
    chunk.resize(cap, 0);

    let mut total = 0usize;
    while src.remaining() > 0 {
        let limit = src.remaining().min(chunk.len());
        let read = match src.read(&mut chunk[..limit]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) if total > 0 => break,
            Err(err) => return Err(err.into()),
        };
        let mut offset = 0usize;
        while offset < read {
            match write_chunk(&chunk[offset..read]) {
                Ok(0) => return Ok(total),
                Ok(written) => {
                    let consumed = written.min(read - offset);
                    offset += consumed;
                    total += consumed;
                    if nonblocking && offset < read {
                        return Ok(total);
                    }
                }
                Err(_) if total > 0 => return Ok(total),
                Err(err) => return Err(err),
            }
        }
    }
    Ok(total)
}

fn path_for(loc: &Location) -> Cow<'static, str> {
    loc.absolute_path()
        .map_or_else(|_| "<error>".into(), |f| Cow::Owned(f.to_string()))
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
        if likely(self.is_blocking()) {
            Ok(inner.read(dst)?)
        } else {
            let task = current_user_task();
            self.wait_device_readable(&task)?;
            block_on_user(
                &task,
                poll_io(self, IoEvents::IN, self.nonblocking(), || {
                    Ok(inner.read(&mut *dst)?)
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
    use alloc::vec::Vec;

    use ax_io::{IoBuf, Read};

    use super::{StarryError, write_stream_staged};

    struct CountingSrc {
        data: Vec<u8>,
        pos: usize,
        read_calls: usize,
    }

    impl CountingSrc {
        fn new(data: &[u8]) -> Self {
            Self {
                data: data.to_vec(),
                pos: 0,
                read_calls: 0,
            }
        }
    }

    impl IoBuf for CountingSrc {
        fn remaining(&self) -> usize {
            self.data.len() - self.pos
        }
    }

    impl Read for CountingSrc {
        fn read(&mut self, buf: &mut [u8]) -> ax_io::Result<usize> {
            self.read_calls += 1;
            let n = buf.len().min(self.remaining());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn metadata_to_kstat_conversion_rules_hold() {
        assert!(super::metadata_to_kstat_conversion_rules_hold_for_test());
    }

    #[test]
    fn write_stream_staged_reads_once_per_chunk_and_retries_without_loss() {
        let input: Vec<u8> = (0u8..20).collect();
        let mut src = CountingSrc::new(&input);
        let mut sink = Vec::new();
        let mut attempts = 0usize;

        let written = write_stream_staged(&mut src, false, 8, |slice| {
            // Simulate poll_io retrying the exact same staged slice after
            // WouldBlock before making partial progress (3 bytes at a time).
            let mut inner_tries = 0usize;
            loop {
                attempts += 1;
                inner_tries += 1;
                if inner_tries < 3 {
                    continue;
                }
                let take = slice.len().min(3);
                sink.extend_from_slice(&slice[..take]);
                return Ok(take);
            }
        })
        .expect("blocking staged write must succeed");

        assert_eq!(written, input.len());
        assert_eq!(sink, input);
        // 20 bytes / 8-byte chunks = 3 source reads regardless of retry count.
        assert_eq!(src.read_calls, 3);
        assert!(attempts > 3);
    }

    #[test]
    fn write_stream_staged_preserves_partial_progress_on_interrupt_or_error() {
        let mut src = CountingSrc::new(b"abcdefghij");
        let mut sink = Vec::new();
        let mut calls = 0usize;

        let res = write_stream_staged(&mut src, false, 6, |slice| {
            calls += 1;
            if calls == 1 {
                sink.extend_from_slice(&slice[..4]);
                Ok(4)
            } else {
                Err(StarryError::Interrupted)
            }
        });
        assert!(matches!(res, Ok(4)));
        assert_eq!(sink, b"abcd");

        // Zero progress propagates the error directly.
        let mut src2 = CountingSrc::new(b"xy");
        let err = write_stream_staged(&mut src2, true, 8, |_| Err(StarryError::WouldBlock));
        assert!(matches!(err, Err(StarryError::WouldBlock)));
    }

    #[test]
    fn write_stream_staged_handles_nonblocking_partial_zero_len_and_eof() {
        // Non-blocking partial write returns immediately.
        let mut src = CountingSrc::new(b"0123456789");
        let mut calls = 0usize;
        let n = write_stream_staged(&mut src, true, 6, |slice| {
            calls += 1;
            Ok(slice.len().min(3))
        })
        .expect("non-blocking partial write");
        assert_eq!(n, 3);
        assert_eq!(calls, 1);
        assert_eq!(src.read_calls, 1);

        // Zero-length write calls backend once with empty slice and never reads src.
        let mut empty = CountingSrc::new(b"");
        let mut saw_empty = false;
        let z = write_stream_staged(&mut empty, false, 8, |slice| {
            saw_empty = slice.is_empty();
            Ok(0)
        })
        .expect("zero-length write");
        assert_eq!(z, 0);
        assert!(saw_empty);
        assert_eq!(empty.read_calls, 0);

        // Zero-length write propagates terminal EIO.
        let mut empty_err = CountingSrc::new(b"");
        let err = write_stream_staged(&mut empty_err, false, 8, |_| Err(StarryError::Io));
        assert!(matches!(err, Err(StarryError::Io)));

        // Backend returning Ok(0) terminates cleanly with committed progress.
        let mut src_eof = CountingSrc::new(b"abcdef");
        let mut step = 0usize;
        let done = write_stream_staged(&mut src_eof, false, 6, |_| {
            step += 1;
            if step == 1 { Ok(2) } else { Ok(0) }
        })
        .expect("Ok(0) stops loop");
        assert_eq!(done, 2);
    }
}
