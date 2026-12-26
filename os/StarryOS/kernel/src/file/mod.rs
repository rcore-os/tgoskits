// Shared contiguous dma-buf primitive for GPUs and other DMA devices.
pub mod dmabuf;
pub mod epoll;
#[cfg(test)]
mod epoll_axtest;
mod epoll_file;
mod epoll_topology;
pub mod event;
mod fs;
pub mod inotify;
pub mod io_uring;
#[cfg(feature = "sg2002")]
pub mod ion;
pub(crate) mod link;
pub mod memfd;
mod mount_table;
mod net;
pub mod netlink;
mod nsfd;
mod packet;
mod pidfd;
mod pipe;
pub mod signalfd;
mod table;
pub mod timerfd;
mod wext;

use alloc::{
    borrow::Cow,
    sync::{Arc, Weak},
};
use core::{
    cell::UnsafeCell,
    ffi::c_int,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use ax_fs_ng::vfs::{FileBackend, FileFlags, FsContext, OpenOptions};
use ax_io::prelude::*;
use ax_std::os::arceos::task::thread::ThreadState;
use axfs_ng_vfs::{DeviceId, FileTime, FilesystemId, Location};
use axpoll::Pollable;
use downcast_rs::{DowncastSync, impl_downcast};
use linux_raw_sys::general::{
    O_ACCMODE, O_PATH, O_RDWR, O_WRONLY, RLIMIT_NOFILE, STATX_ATTR_MOUNT_ROOT, STATX_BASIC_STATS,
    stat, statx, statx_timestamp,
};

#[cfg(feature = "qperf-metrics")]
pub(crate) use self::pipe::qperf_metrics_snapshot as pipe_qperf_metrics_snapshot;
#[cfg(all(test, axtest))]
pub(crate) use self::table::ensure_fd_capacity;
pub use self::{
    fs::{Directory, File, ResolveAtResult, resolve_fd},
    io_uring::IoUring,
    net::Socket,
    nsfd::NsFd,
    packet::{PacketSocket, SockAddrLl},
    pidfd::PidFd,
    pipe::Pipe,
    table::FileTable,
};
pub(crate) use self::{
    fs::{
        current_fs_snapshot, fs_snapshot, resolve_at, resolve_at_metadata, resolve_open_file,
        with_fs_snapshot,
    },
    mount_table::{MountTableFile, MountTableFormat, MountTableSource},
    pipe::AnonymousPipePath,
    table::{
        clone_file_table, clone_file_table_excluding, dup_at, insert_in_range, set_cloexec_range,
    },
};
#[cfg(all(test, axtest))]
use crate::task::AX_FILE_LIMIT;
use crate::{
    StarryError, StarryResult,
    mm::SharedMapping,
    sync::RawSpinRwLock,
    task::{PidIdentityId, Thread, current_user_task, tasks, try_thread_arc},
};

/// Mount-independent identity for inode-scoped state.
///
/// File descriptions pin the backing inode and filesystem. Mount-local device
/// numbers remain metadata only and must not split locks or FIFO channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InodeKey {
    Filesystem {
        filesystem: FilesystemId,
        inode: u64,
    },
    Socket(u64),
}

impl InodeKey {
    fn for_location(location: &Location) -> Self {
        Self::Filesystem {
            filesystem: location.mountpoint().filesystem_id(),
            inode: location.entry().inode(),
        }
    }
}

fn allocate_socket_inode() -> u64 {
    static NEXT_INODE: AtomicU64 = AtomicU64::new(1);
    NEXT_INODE
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            next.checked_add(1)
        })
        .expect("socket inode space exhausted")
}

#[derive(Debug, Clone, Copy)]
pub struct Kstat {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub blksize: u32,
    pub blocks: u64,
    pub rdev: DeviceId,
    pub atime: FileTime,
    pub mtime: FileTime,
    pub ctime: FileTime,
}

impl Default for Kstat {
    fn default() -> Self {
        Self {
            dev: 0,
            ino: 1,
            nlink: 1,
            mode: 0,
            uid: 1,
            gid: 1,
            size: 0,
            blksize: 4096,
            blocks: 0,
            rdev: DeviceId::default(),
            atime: FileTime::ZERO,
            mtime: FileTime::ZERO,
            ctime: FileTime::ZERO,
        }
    }
}

impl From<Kstat> for stat {
    fn from(value: Kstat) -> Self {
        // SAFETY: valid for stat
        let mut stat: stat = unsafe { core::mem::zeroed() };
        stat.st_dev = value.dev as _;
        stat.st_ino = value.ino as _;
        stat.st_nlink = value.nlink as _;
        stat.st_mode = value.mode as _;
        stat.st_uid = value.uid as _;
        stat.st_gid = value.gid as _;
        stat.st_size = value.size as _;
        stat.st_blksize = value.blksize as _;
        stat.st_blocks = value.blocks as _;
        stat.st_rdev = value.rdev.0 as _;

        stat.st_atime = value.atime.sec() as _;
        stat.st_atime_nsec = value.atime.nsec() as _;
        stat.st_mtime = value.mtime.sec() as _;
        stat.st_mtime_nsec = value.mtime.nsec() as _;
        stat.st_ctime = value.ctime.sec() as _;
        stat.st_ctime_nsec = value.ctime.nsec() as _;

        stat
    }
}

impl From<Kstat> for statx {
    fn from(value: Kstat) -> Self {
        // SAFETY: valid for statx
        let mut statx: statx = unsafe { core::mem::zeroed() };
        // We always populate the basic stats; Linux returns the same mask.
        // Mount-root state is a VFS attribute, so every statx result advertises
        // support for it. The syscall layer sets the value when it has a
        // resolved filesystem location.
        statx.stx_mask = STATX_BASIC_STATS;
        statx.stx_attributes_mask = STATX_ATTR_MOUNT_ROOT as u64;
        statx.stx_blksize = value.blksize as _;
        statx.stx_nlink = value.nlink as _;
        statx.stx_uid = value.uid as _;
        statx.stx_gid = value.gid as _;
        statx.stx_mode = value.mode as _;
        statx.stx_ino = value.ino as _;
        statx.stx_size = value.size as _;
        statx.stx_blocks = value.blocks as _;
        let dev = DeviceId(value.dev);
        statx.stx_dev_major = dev.major();
        statx.stx_dev_minor = dev.minor();
        statx.stx_rdev_major = value.rdev.major();
        statx.stx_rdev_minor = value.rdev.minor();

        fn time_to_statx(time: &FileTime) -> statx_timestamp {
            statx_timestamp {
                tv_sec: time.sec(),
                tv_nsec: time.nsec(),
                __reserved: 0,
            }
        }
        statx.stx_atime = time_to_statx(&value.atime);
        statx.stx_ctime = time_to_statx(&value.ctime);
        statx.stx_mtime = time_to_statx(&value.mtime);

        statx
    }
}

pub trait WriteBuf: Write + IoBufMut {}
impl<T: Write + IoBufMut> WriteBuf for T {}
pub type IoDst<'a> = dyn WriteBuf + 'a;

/// A sampled `/proc` fd slot: the installed file and its identity token.
pub(crate) type ProcFdInstallation = (Arc<dyn FileLike>, Arc<()>);

/// A sampled `/proc` fd slot before a missing identity token is created.
pub(crate) type ProcSlotSnapshot = (Arc<dyn FileLike>, Option<Arc<()>>);

pub trait ReadBuf: Read + IoBuf {}
impl<T: Read + IoBuf> ReadBuf for T {}
pub type IoSrc<'a> = dyn ReadBuf + 'a;

/// Apply Linux dma-buf size-probe seek semantics.
///
/// A dma-buf has no file cursor. It accepts only `SEEK_SET(0)` and
/// `SEEK_END(0)` so userspace can query the exported buffer size.
pub(crate) fn dma_buf_seek(size: u64, pos: ax_io::SeekFrom) -> StarryResult<u64> {
    match pos {
        ax_io::SeekFrom::Start(0) => Ok(0),
        ax_io::SeekFrom::End(0) => Ok(size),
        _ => Err(StarryError::InvalidInput),
    }
}

/// Filesystem identity used by the `fstatfs` syscall.
pub enum StatfsIdentity<'a> {
    /// Use the VFS filesystem and mount referenced by the open file.
    Mounted(&'a Location),
    /// Use the unique magic of a singleton kernel filesystem without a VFS device.
    Pseudo(u32),
    /// Use the filesystem's VFS device when the open file has no VFS location.
    PseudoWithDevice { magic: u32, device: u64 },
}

/// Mode and owner of an anonymous in-kernel inode (pipe or socket).
///
/// Linux protects these fields with the inode lock, so one `chmod`/`chown`
/// request commits mode and owner together. Keeping them in one mutex-guarded
/// value gives this kernel the same commit boundary: concurrent `fchown`
/// calls can only end with the owner pair of one complete request, never a
/// mix of two.
pub(crate) struct AnonInodeMeta {
    mode: u32,
    uid: u32,
    gid: u32,
}

impl AnonInodeMeta {
    pub(crate) const fn new(mode: u32, uid: u32, gid: u32) -> Self {
        Self { mode, uid, gid }
    }

    pub(crate) const fn mode(&self) -> u32 {
        self.mode
    }

    pub(crate) const fn uid(&self) -> u32 {
        self.uid
    }

    pub(crate) const fn gid(&self) -> u32 {
        self.gid
    }

    /// Applies one `fchmod`/`fchown` request in a single commit.
    ///
    /// `type_bits` are the inode's file-type bits (for example `S_IFIFO`).
    /// A request carrying `mode` sets the permission bits absolutely;
    /// a `fchown`-only request (`mode == None`) clears SUID unconditionally
    /// and SGID when the group-execute bit is set, mirroring
    /// `chown_common()`'s privileged-bit rules.
    pub(crate) fn apply(
        &mut self,
        type_bits: u32,
        mode: Option<u32>,
        owner: Option<(Option<u32>, Option<u32>)>,
    ) {
        if let Some(mode) = mode {
            self.mode = type_bits | (mode & 0o7777);
        } else {
            let mut perm = self.mode & 0o7777;
            perm &= !0o4000;
            if perm & 0o0010 != 0 {
                perm &= !0o2000;
            }
            self.mode = type_bits | perm;
        }
        if let Some((uid, gid)) = owner {
            if let Some(uid) = uid {
                self.uid = uid;
            }
            if let Some(gid) = gid {
                self.gid = gid;
            }
        }
    }

    /// Authorizes and then applies one `fchmod`/`fchown` request.
    ///
    /// `authorize` sees the metadata this request is about to replace; an
    /// error aborts the update with the metadata untouched. Callers hold
    /// their lock on `self` for both steps, so the permission decision cannot
    /// be made against a state another shared fd already changed — the same
    /// serialization Linux gets from `inode_lock` covering `setattr_prepare`
    /// and `notify_change` in `chown_common()`.
    pub(crate) fn update_authorized(
        &mut self,
        authorize: &dyn Fn(u32, u32, u32) -> StarryResult<()>,
        type_bits: u32,
        mode: Option<u32>,
        owner: Option<(Option<u32>, Option<u32>)>,
    ) -> StarryResult<()> {
        authorize(self.mode, self.uid, self.gid)?;
        self.apply(type_bits, mode, owner);
        Ok(())
    }
}

#[allow(dead_code)]
pub trait FileLike: Pollable + DowncastSync {
    /// Seek a special file using its own offset rules.
    ///
    /// Files without a seek operation return ESPIPE. Implementations own any
    /// cursor state and must reject offsets or origins their file type forbids.
    fn seek(&self, _pos: ax_io::SeekFrom) -> StarryResult<u64> {
        Err(StarryError::from(crate::Errno::ESPIPE))
    }

    /// Whether this file supports epoll interest registration.
    ///
    /// A file may provide synchronous poll readiness without supporting epoll
    /// registration. Such file types must opt out here so epoll_ctl returns
    /// EPERM before creating or looking up an interest.
    fn supports_epoll(&self) -> bool {
        true
    }

    /// Validate write access before importing a user buffer.
    ///
    /// Every file type must declare this capability explicitly so a newly
    /// added implementation cannot silently import user memory before
    /// reporting an object-level write error. This hook must not perform
    /// operation-specific checks such as memfd seals.
    fn validate_write_access(&self) -> StarryResult;

    /// Validate a scalar write length before importing the user buffer.
    ///
    /// File types with count errors that take precedence over `EFAULT` can
    /// override this hook. The full write operation must repeat any invariant
    /// needed to remain correct for non-scalar callers.
    fn validate_write_len(&self, _len: usize) -> StarryResult {
        Ok(())
    }

    fn read(&self, _dst: &mut IoDst) -> StarryResult<usize> {
        Err(StarryError::InvalidInput)
    }

    fn write(&self, _src: &mut IoSrc) -> StarryResult<usize> {
        Err(StarryError::InvalidInput)
    }

    /// Rejects vectored I/O for devices with a different vector wire format.
    fn validate_vectored_io(&self, _len: usize) -> StarryResult {
        Ok(())
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Ok(Kstat::default())
    }

    /// Updates mode bits and/or owner for a file-like whose backing object is
    /// an in-kernel inode rather than a filesystem location (an anonymous pipe
    /// or socket). `mode` carries the permission bits only; implementations
    /// keep their own file-type bits. `mode == None` marks a `fchown`-style
    /// call, whose `chown_common()` contract clears privileged mode bits even
    /// when no owner field is named; `owner` names the fields to commit —
    /// `None` inside the tuple leaves that field unchanged — so a partial
    /// update never overwrites a concurrent update of the other field.
    ///
    /// `authorize` runs inside the same critical section as the commit and
    /// receives the object's current `(mode, uid, gid)`. Returning an error
    /// leaves the metadata unchanged. The caller's permission decision is
    /// therefore taken against the state the commit replaces, never against a
    /// snapshot another shared descriptor may have superseded.
    ///
    /// File kinds that cannot persist the change must return an error so
    /// `fchmod`/`fchown` do not report success they did not honor.
    fn update_inode_metadata(
        &self,
        _mode: Option<u32>,
        _owner: Option<(Option<u32>, Option<u32>)>,
        _authorize: &dyn Fn(u32, u32, u32) -> StarryResult<()>,
    ) -> StarryResult<()> {
        Err(StarryError::OperationNotSupported)
    }

    /// Describe the backing filesystem, independently of the file's inode metadata.
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        None
    }

    fn path(&self) -> Cow<'_, str>;

    fn file_mmap(&self) -> StarryResult<(FileBackend, FileFlags)> {
        // man 2 mmap ENODEV: "The underlying filesystem of the specified file
        // does not support memory mapping." This is the right errno for fd
        // kinds that do not back onto a mappable file (directory, pipe,
        // socket, epoll, eventfd, etc.).
        Err(StarryError::NoSuchDevice)
    }

    /// Prepares a shared mapping owned by this open file.
    fn shared_mapping(&self, _offset: u64, _length: u64) -> StarryResult<Option<SharedMapping>> {
        Ok(None)
    }

    fn ioctl(
        &self,
        _current: &crate::task::UserTaskRef,
        _cmd: u32,
        _arg: usize,
    ) -> StarryResult<usize> {
        Err(StarryError::NotATty)
    }

    fn open_flags(&self) -> u32 {
        0
    }

    fn nonblocking(&self) -> bool {
        false
    }

    fn set_nonblocking(&self, _nonblocking: bool) -> StarryResult {
        Ok(())
    }

    fn async_mode(&self) -> bool {
        false
    }

    fn supports_async_mode(&self) -> bool {
        false
    }

    fn set_async_mode(&self, _async_mode: bool) -> StarryResult {
        Err(StarryError::NotATty)
    }

    fn owner(&self) -> StarryResult<i32> {
        Err(StarryError::NotATty)
    }

    fn set_owner(&self, _owner: i32) -> StarryResult {
        Err(StarryError::NotATty)
    }

    /// Mount-independent inode identity for advisory file locks and cleanup.
    ///
    /// Filesystem-backed descriptions and sockets override this.
    /// `None` means this description does not expose an advisory-lock identity.
    fn inode_key(&self) -> Option<InodeKey> {
        None
    }

    /// Reports the live append state of this description.
    fn append(&self) -> bool {
        false
    }

    fn set_append(&self, _append: bool) -> StarryResult {
        Ok(())
    }

    /// Per-close hook, invoked with the closing process's stable identity
    /// generation whenever a file
    /// descriptor referring to this object is dropped from an fd table -
    /// explicit `close`, `close_range`, `dup2`/`dup3` replacement, exec
    /// CLOEXEC, or process exit. This mirrors Linux `f_op->flush`
    /// (`filp_flush`, fs/open.c:1470), which runs on every fd-closing path
    /// rather than only on the last reference. The default is a no-op; POSIX
    /// message-queue descriptors override it to drop a matching `mq_notify`
    /// registration (`mqueue_flush_file`, ipc/mqueue.c:658).
    fn on_close(&self, _owner: PidIdentityId) {}

    fn from_fd(fd: c_int) -> StarryResult<Arc<Self>>
    where
        Self: Sized + 'static,
    {
        get_file_like(fd)?
            .downcast_arc()
            .map_err(|_| StarryError::InvalidInput)
    }

    fn add_to_fd_table(self, cloexec: bool) -> StarryResult<c_int>
    where
        Self: Sized + 'static,
    {
        add_file_like(Arc::new(self), cloexec)
    }
}
impl_downcast!(sync FileLike);

#[derive(Clone)]
pub struct FileDescriptor {
    pub inner: Arc<dyn FileLike>,
    pub cloexec: bool,
}

enum FileSlot {
    Reserved,
    Installed {
        descriptor: FileDescriptor,
        proc_identity: Option<Arc<()>>,
    },
}

impl FileSlot {
    fn installed(descriptor: FileDescriptor) -> Self {
        Self::Installed {
            descriptor,
            proc_identity: None,
        }
    }

    /// Splits the slot into its descriptor and its `/proc` installation
    /// identity. Both halves may own the last reference to heap state, so
    /// callers take them out of the raw table lock before dropping them.
    pub(crate) fn into_parts(self) -> (Option<FileDescriptor>, Option<Arc<()>>) {
        match self {
            Self::Installed {
                descriptor,
                proc_identity,
            } => (Some(descriptor), proc_identity),
            Self::Reserved => (None, None),
        }
    }
}

/// A descriptor and `/proc` installation identity detached from a table slot.
///
/// Destroying either half can reach the heap: the identity frees its `Arc<()>`
/// allocation and the descriptor can close the last `FileLike`. Table
/// operations therefore hand this value out of the raw table lock, and every
/// caller drops it after unlocking.
pub(crate) struct DetachedSlot {
    descriptor: Option<FileDescriptor>,
    identity: Option<Arc<()>>,
}

impl DetachedSlot {
    pub(crate) fn new(descriptor: Option<FileDescriptor>, identity: Option<Arc<()>>) -> Self {
        Self {
            descriptor,
            identity,
        }
    }

    pub(crate) const fn empty() -> Self {
        Self {
            descriptor: None,
            identity: None,
        }
    }

    /// Borrows the detached descriptor.
    pub(crate) fn descriptor(&self) -> Option<&FileDescriptor> {
        self.descriptor.as_ref()
    }

    /// Moves the descriptor out; the rest of the value is dropped at the call
    /// site, so both halves are destroyed outside the table lock.
    pub(crate) fn into_descriptor(self) -> Option<FileDescriptor> {
        let Self {
            descriptor,
            identity,
        } = self;
        drop(identity);
        descriptor
    }

    /// Splits the detached slot into its descriptor and identity token.
    #[cfg(all(test, axtest))]
    pub(crate) fn into_parts(self) -> (Option<FileDescriptor>, Option<Arc<()>>) {
        (self.descriptor, self.identity)
    }
}

const FILE_LOOKUP_CACHE_SLOTS: usize = 2;

struct FileLookupCacheEntry {
    table: usize,
    fd: c_int,
    generation: usize,
    // A lookup cache must not keep a closed file alive after its descriptor is
    // removed; the filesystem may perform final close-time state updates.
    file: Option<Weak<dyn FileLike>>,
}

impl FileLookupCacheEntry {
    const fn new() -> Self {
        Self {
            table: 0,
            fd: -1,
            generation: 0,
            file: None,
        }
    }
}

struct FileLookupCache {
    entries: [FileLookupCacheEntry; FILE_LOOKUP_CACHE_SLOTS],
}

impl FileLookupCache {
    const fn new() -> Self {
        Self {
            entries: [const { FileLookupCacheEntry::new() }; FILE_LOOKUP_CACHE_SLOTS],
        }
    }
}

/// Shared ownership of one file descriptor table and its generation counter.
///
/// Each strong reference represents one installed owner or one counted
/// preparation: a shared lease on this group or the sole unpublished owner of
/// a new private group. Temporary handles returned by [`current_fd_table`] and
/// [`Thread::fd_table`] clone the table handle alone and never count as owners.
struct FileTableGroup {
    table: Arc<RawSpinRwLock<FileTable>>,
    generation: Arc<AtomicUsize>,
}

enum PreparedFileTableOwner {
    SharedLease(Arc<FileTableGroup>),
    PrivateCopy(Arc<FileTableGroup>),
}

/// A file descriptor table prepared but not installed for a task.
///
/// A shared lease from [`FileTableScope::share`] already counts as an owner
/// reference on an installed group. Cancelling it is `put_files_struct`: if
/// it is last, it closes the descriptors just like installed-owner retirement.
/// Cancel a lease in task context outside locks that close callbacks may take.
///
/// An unpublished private copy owns a separate, unshared group. Cancelling it
/// only drops its references and never runs close callbacks. Installing either
/// preparation transfers its reference, without releasing it, to a scope.
pub(crate) struct PreparedFileTable {
    owner: Option<PreparedFileTableOwner>,
}

impl PreparedFileTable {
    /// Wraps a table that no task owns yet.
    pub(crate) fn from_table(table: FileTable) -> StarryResult<Self> {
        let generation = table.generation();
        let table = try_thread_arc(RawSpinRwLock::new(table)).map_err(|_| StarryError::NoMemory)?;
        let owner = try_thread_arc(FileTableGroup { table, generation })
            .map_err(|_| StarryError::NoMemory)?;
        Ok(Self {
            owner: Some(PreparedFileTableOwner::PrivateCopy(owner)),
        })
    }

    #[cfg(all(test, axtest))]
    pub(crate) fn try_new() -> StarryResult<Self> {
        Self::from_table(FileTable::try_new()?)
    }

    /// Returns a temporary table handle that does not count as a task owner.
    pub(crate) fn table(&self) -> Arc<RawSpinRwLock<FileTable>> {
        let owner = match self.owner.as_ref().expect("owner not yet installed") {
            PreparedFileTableOwner::SharedLease(owner)
            | PreparedFileTableOwner::PrivateCopy(owner) => owner,
        };
        Arc::clone(&owner.table)
    }
}

impl Drop for PreparedFileTable {
    fn drop(&mut self) {
        if let Some(PreparedFileTableOwner::SharedLease(owner)) = self.owner.take() {
            release_file_table_owner(owner);
        }
    }
}

/// One installed task owner of a file descriptor table.
///
/// A scope is what a task stores in [`FD_TABLE`]. It is created only by
/// installing a [`PreparedFileTable`] through an installation entry, and it is
/// retired only through [`retire_file_table_scope`], which completes the
/// descriptor lifecycle when it was the last counted reference to the group.
pub(crate) struct FileTableScope {
    owner: Arc<FileTableGroup>,
    cache: UnsafeCell<FileLookupCache>,
}

// SAFETY: a scope-local value is accessed by at most the task currently
// activated on that CPU. The cache is never exposed through another owner
// handle; every installation creates a fresh cache, while the shared table and
// generation remain synchronized by the table lock and release/acquire
// generation publication.
unsafe impl Sync for FileTableScope {}
unsafe impl Send for FileTableScope {}

impl FileTableScope {
    /// Converts an unpublished preparation into the installed task owner.
    ///
    /// This is the only conversion from a preparation into an installed owner.
    /// The installation entries (initial task setup, staged clone installation
    /// and [`replace_current_file_table`]) store the result in a task's
    /// [`FD_TABLE`] scope entry.
    pub(crate) fn install(mut prepared: PreparedFileTable) -> Self {
        let owner = match prepared.owner.take().expect("owner not yet installed") {
            PreparedFileTableOwner::SharedLease(owner)
            | PreparedFileTableOwner::PrivateCopy(owner) => owner,
        };
        Self {
            owner,
            cache: UnsafeCell::new(FileLookupCache::new()),
        }
    }

    #[cfg(all(test, axtest))]
    pub(crate) fn try_new() -> StarryResult<Self> {
        Ok(Self::install(PreparedFileTable::try_new()?))
    }

    /// Takes a counted shared lease for a future owner of this group.
    ///
    /// Until installed or cancelled, the lease keeps the table open even if
    /// all installed owners retire.
    pub(crate) fn share(&self) -> PreparedFileTable {
        PreparedFileTable {
            owner: Some(PreparedFileTableOwner::SharedLease(Arc::clone(&self.owner))),
        }
    }

    /// Returns a temporary table handle that does not count as an installed
    /// task owner.
    pub(crate) fn table(&self) -> Arc<RawSpinRwLock<FileTable>> {
        Arc::clone(&self.owner.table)
    }

    /// Whether another installed owner or a pending shared lease also holds
    /// this group. Temporary table handles do not count.
    fn is_shared(&self) -> bool {
        Arc::strong_count(&self.owner) > 1
    }

    /// Takes a temporary table handle only if the group has another counted
    /// reference at the time of the check. A lease alone can require a copy.
    fn shared_table(&self) -> Option<Arc<RawSpinRwLock<FileTable>>> {
        self.is_shared().then(|| self.table())
    }

    /// Samples the file and the lifetime of its current installation together.
    /// The token owns no file and is discarded on close or replacement.
    #[cfg(all(test, axtest))]
    pub(crate) fn proc_descriptor(&self, fd: usize) -> Option<ProcFdInstallation> {
        sample_proc_descriptor(&self.owner.table, fd)
    }

    /// Pins the file only if `fd` in this table still has the sampled installation.
    /// The comparison and reference acquisition share one read guard; no file
    /// operation or allocation takes place while it is held.
    #[cfg(all(test, axtest))]
    pub(crate) fn pin_proc_descriptor(
        &self,
        fd: usize,
        installation: &Weak<()>,
    ) -> Option<Arc<dyn FileLike>> {
        pin_proc_descriptor(&self.owner.table, fd, installation)
    }

    fn lookup(&self, fd: c_int) -> StarryResult<Arc<dyn FileLike>> {
        let table_key = Arc::as_ptr(&self.owner.table) as usize;
        let generation = self.owner.generation.load(Ordering::Acquire);
        // SAFETY: see the `Sync` contract above; this scope is active only on
        // the current task and this lookup is pinned by `LocalItem::with`.
        let cache = unsafe { &mut *self.cache.get() };
        for entry in &cache.entries {
            if entry.table == table_key
                && entry.fd == fd
                && entry.generation == generation
                && let Some(file) = entry.file.as_ref().and_then(Weak::upgrade)
            {
                return Ok(file);
            }
        }

        #[cfg(all(test, axtest))]
        FD_TABLE_LOOKUP_READ_LOCKS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `LocalItem::with` pins this task for the complete lookup.
        // File-table access is task-context-only, so local interrupt reentry
        // cannot acquire this lock. The atomic lock state serializes siblings.
        let table = unsafe { self.owner.table.read_raw() };
        let file = table
            .get(fd as usize)
            .map(|fd| Arc::clone(&fd.inner))
            .ok_or(StarryError::BadFileDescriptor)?;
        let generation = self.owner.generation.load(Ordering::Acquire);
        cache.entries.rotate_right(1);
        cache.entries[0] = FileLookupCacheEntry {
            table: table_key,
            fd,
            generation,
            file: Some(Arc::downgrade(&file)),
        };
        Ok(file)
    }
}

/// Samples the installed file and the lifetime of its current installation.
///
/// The installation identity is allocated outside the raw table lock and
/// published only while the sampled slot is still installed. Later samples of
/// the same installation reuse the recorded identity, while a copied table
/// starts without identities and creates fresh ones on demand.
pub(crate) fn sample_proc_descriptor(
    table: &Arc<RawSpinRwLock<FileTable>>,
    fd: usize,
) -> Option<ProcFdInstallation> {
    {
        let guard = table.read();
        let (file, identity) = guard.proc_descriptor_snapshot(fd)?;
        if let Some(identity) = identity {
            return Some((file, identity));
        }
    }
    let new_identity = try_thread_arc(()).ok()?;
    let mut guard = table.write();
    guard.install_proc_identity(fd, &new_identity)
}

/// Pins the installed file only if `fd` in `table` still has the sampled
/// installation. The comparison and reference acquisition share one read
/// guard; no file operation or allocation takes place while it is held.
pub(crate) fn pin_proc_descriptor(
    table: &Arc<RawSpinRwLock<FileTable>>,
    fd: usize,
    installation: &Weak<()>,
) -> Option<Arc<dyn FileLike>> {
    table.read().pin_proc_descriptor(fd, installation)
}

pub(crate) fn prepare_child_file_table(share: bool) -> StarryResult<PreparedFileTable> {
    if share {
        return FD_TABLE
            .with(|scope| Ok(scope.as_ref().expect("live task has no fd table").share()));
    }
    let source = current_fd_table();
    PreparedFileTable::from_table(clone_file_table(&source)?)
}

/// Copies the shared file table into an unpublished private scope.
///
/// Returns `None` when the active task has the only owner reference, so a caller
/// that only needs exclusivity allocates nothing. A prepared copy that is never
/// installed rolls its references back when it is dropped: the copy's
/// descriptors only release their references and no installed descriptor runs
/// its close callback, because the operation that prepared the copy never
/// committed a close.
pub(crate) fn prepare_private_file_table(
    exclude: Option<(usize, usize)>,
) -> StarryResult<Option<PreparedFileTable>> {
    let shared = FD_TABLE.with(|scope| {
        scope
            .as_ref()
            .expect("live task has no fd table")
            .shared_table()
    });
    let Some(shared) = shared else {
        return Ok(None);
    };
    Ok(Some(PreparedFileTable::from_table(
        clone_file_table_excluding(&shared, exclude)?,
    )?))
}

/// Installs `replacement` as the current task's fd-table owner and returns the
/// retired owner so the caller can retire it outside the scope mutation guard.
pub(crate) fn replace_current_file_table(
    thread: &Thread,
    replacement: PreparedFileTable,
) -> Option<FileTableScope> {
    let installed = FileTableScope::install(replacement);
    thread.with_current_scope_mut(|scope| FD_TABLE.scope_mut(scope).replace(installed))
}

/// Retires an installed fd-table owner (Linux `put_files_struct`).
///
/// This is the single retirement entry for every installed owner: task exit
/// ([`close_all_fds`]), an `unshare(CLONE_FILES)` replacement, a
/// `close_range(CLOSE_RANGE_UNSHARE)` replacement and an exec replacement all
/// end here, whether or not the replacement duplicated the descriptors.
///
/// If another installed owner or a pending shared lease holds the group, the
/// descriptors stay installed. The last installed owner (or the last lease
/// cancelled after it) detaches storage and closes those descriptors. An
/// unpublished private copy does not participate in this retirement.
pub(crate) fn retire_file_table_scope(scope: FileTableScope) {
    let FileTableScope { owner, .. } = scope;
    release_file_table_owner(owner);
}

/// Releases one counted reference. Only its final release takes the table,
/// invalidates the generation by detaching storage, and runs callbacks outside
/// the table lock. Temporary table handles never delay that handoff.
fn release_file_table_owner(owner: Arc<FileTableGroup>) {
    let Some(FileTableGroup { table, .. }) = Arc::into_inner(owner) else {
        return;
    };
    let detached = table.write().take_storage();
    for descriptor in detached.into_installed_descriptors() {
        release_locks_on_close(descriptor);
    }
}

/// Whether the active task's file table has another owner or shared lease.
#[cfg(all(test, axtest))]
pub(crate) fn current_file_table_is_shared() -> bool {
    FD_TABLE.with(|scope| {
        scope
            .as_ref()
            .expect("live task has no fd table")
            .is_shared()
    })
}

/// Closes every installed descriptor in the inclusive range `[first, last]`.
///
/// Each descriptor is detached under a short table write guard and the shared
/// close callback runs after unlocking, so no descriptor destructor or
/// allocation executes inside the raw lock.
pub(crate) fn close_installed_range(
    table: &Arc<RawSpinRwLock<FileTable>>,
    first: usize,
    last: usize,
) {
    table::drain_installed_range(table, first, last, |_| true, release_locks_on_close);
}

/// Closes every close-on-exec descriptor of `table` (Linux
/// `do_close_on_exec`).
///
/// The cursor visits installed bits only, so a sparse table costs one bitmap
/// probe per installed descriptor instead of an integer scan over every
/// descriptor number, and callbacks run outside the raw table lock.
pub(crate) fn close_cloexec_descriptors(table: &Arc<RawSpinRwLock<FileTable>>) {
    table::drain_installed_range(
        table,
        0,
        usize::MAX,
        |descriptor| descriptor.cloexec,
        release_locks_on_close,
    );
}

/// Copies an fd table into a private scope and binds its cache to the copy.
#[cfg(all(test, axtest))]
pub(crate) fn clone_file_table_scope(
    table: &Arc<RawSpinRwLock<FileTable>>,
) -> StarryResult<FileTableScope> {
    Ok(FileTableScope::install(PreparedFileTable::from_table(
        clone_file_table(table)?,
    )?))
}

scope_local::scope_local! {
    /// The current file descriptor table and its task-local lookup cache.
    pub(crate) static FD_TABLE: Option<FileTableScope> = None;
}

/// Returns an owned reference to the file table of the active scope.
///
/// The CPU pin is released after cloning the `Arc`, before callers acquire the
/// table lock or run descriptor destructors.
pub fn current_fd_table() -> Arc<RawSpinRwLock<FileTable>> {
    FD_TABLE.with(|scope| {
        scope
            .as_ref()
            .expect("file descriptor table already released")
            .table()
    })
}

/// Pins one open description from the named thread's actual file table.
///
/// Scope access ends before taking the table lock. Remote inspection must not
/// use the active task's lookup cache, especially after `unshare(CLONE_FILES)`.
pub(crate) fn task_file_description(
    task: &crate::task::UserTaskRef,
    fd: u32,
) -> StarryResult<Arc<dyn FileLike>> {
    let table = task
        .as_thread()
        .fd_table()
        .ok_or(StarryError::BadFileDescriptor)?;
    let description = table
        .read()
        .get(fd as usize)
        .map(|descriptor| Arc::clone(&descriptor.inner))
        .ok_or(StarryError::BadFileDescriptor)?;
    Ok(description)
}

#[cfg(all(test, axtest))]
static FD_TABLE_LOOKUP_READ_LOCKS: AtomicUsize = AtomicUsize::new(0);

/// An unpublished fd slot reserved before an operation can block.
pub(crate) struct FileDescriptorReservation {
    table: Arc<RawSpinRwLock<FileTable>>,
    fd: Option<usize>,
}

impl FileDescriptorReservation {
    /// Reserves a slot in the originating fd table without exposing a file.
    pub(crate) fn new() -> StarryResult<Self> {
        let limit = current_user_task()
            .as_thread()
            .proc_data
            .rlimit_current(RLIMIT_NOFILE);
        let table = current_fd_table();
        let fd = table::reserve_in_range(&table, 0, limit as usize)?;
        Ok(Self {
            table,
            fd: Some(fd),
        })
    }

    pub(crate) const fn fd(&self) -> c_int {
        self.fd.expect("installed fd reservation queried") as c_int
    }

    pub(crate) fn install(mut self, descriptor: FileDescriptor) {
        let fd = self.fd.take().expect("fd reservation installed twice");
        let install = self.table.write().install_reserved(fd, descriptor);
        if let Err(descriptor) = install {
            // Destruction may wake waiters; keep it outside the table lock.
            drop(descriptor);
            panic!("prepared file descriptor lost its reservation before install");
        }
    }
}

impl Drop for FileDescriptorReservation {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() {
            self.table.write().release_reserved(fd);
        }
    }
}

/// A file descriptor number prepared by a fallible syscall transaction.
///
/// Dropping it before [`PreparedFileDescriptor::install`] rolls the descriptor
/// back from its originating table.
pub struct PreparedFileDescriptor {
    table: Arc<RawSpinRwLock<FileTable>>,
    fd: usize,
    state: DescriptorPreparation,
}

enum DescriptorPreparation {
    Reserved,
    Ready(FileDescriptor),
    Installed,
}

impl PreparedFileDescriptor {
    fn prepare_in(
        table: Arc<RawSpinRwLock<FileTable>>,
        create: impl FnOnce() -> StarryResult<FileDescriptor>,
        max_entries: usize,
    ) -> StarryResult<Self> {
        let mut prepared = Self::reserve_in(table, max_entries)?;
        // The factory and its destructors run outside the table lock. A
        // creation failure drops the reservation even before a file exists.
        prepared.state = DescriptorPreparation::Ready(create()?);
        Ok(prepared)
    }

    fn reserve_in(table: Arc<RawSpinRwLock<FileTable>>, max_entries: usize) -> StarryResult<Self> {
        let fd = table::reserve_in_range(&table, 0, max_entries)?;
        Ok(Self {
            table,
            fd,
            state: DescriptorPreparation::Reserved,
        })
    }

    pub const fn fd(&self) -> c_int {
        self.fd as c_int
    }

    pub fn install(mut self) {
        let DescriptorPreparation::Ready(descriptor) =
            core::mem::replace(&mut self.state, DescriptorPreparation::Installed)
        else {
            panic!("prepared descriptor installed without a file");
        };
        let install = self.table.write().install_reserved(self.fd, descriptor);
        if let Err(descriptor) = install {
            // Keep descriptor destruction outside the preemption-disabling
            // table lock even when an internal reservation invariant fails.
            drop(descriptor);
            panic!("prepared file descriptor lost its reservation before install");
        }
    }
}

impl Drop for PreparedFileDescriptor {
    fn drop(&mut self) {
        let state = core::mem::replace(&mut self.state, DescriptorPreparation::Installed);
        if !matches!(state, DescriptorPreparation::Installed) {
            self.table.write().release_reserved(self.fd);
        }
        // File destructors may wake waiters. Drop them only after releasing
        // the raw table lock, including cancellation before installation.
        drop(state);
    }
}

/// Reserves a descriptor, then creates its file outside the raw table lock.
///
/// File creation failure releases the reservation. A successful result remains
/// invisible to lookups until the caller commits it with `install`.
pub fn prepare_file_like(
    create: impl FnOnce() -> StarryResult<Arc<dyn FileLike>>,
    cloexec: bool,
) -> StarryResult<PreparedFileDescriptor> {
    let max_nofile = current_user_task()
        .as_thread()
        .proc_data
        .rlimit_current(RLIMIT_NOFILE);
    let table = current_fd_table();
    PreparedFileDescriptor::prepare_in(
        table,
        || {
            Ok(FileDescriptor {
                inner: create()?,
                cloexec,
            })
        },
        max_nofile as usize,
    )
}

/// Reserves two descriptors and copies their numbers before creating files.
///
/// Both callbacks run outside the raw table lock. Failure in either callback
/// releases both reservations; returned files stay hidden until installation.
pub(crate) fn prepare_file_pair(
    copy_out: impl FnOnce([c_int; 2]) -> StarryResult<()>,
    create: impl FnOnce() -> StarryResult<[Arc<dyn FileLike>; 2]>,
    cloexec: bool,
) -> StarryResult<[PreparedFileDescriptor; 2]> {
    let max_nofile = current_user_task()
        .as_thread()
        .proc_data
        .rlimit_current(RLIMIT_NOFILE) as usize;
    let table = current_fd_table();
    let mut first = PreparedFileDescriptor::reserve_in(table.clone(), max_nofile)?;
    let mut second = PreparedFileDescriptor::reserve_in(table, max_nofile)?;
    copy_out([first.fd(), second.fd()])?;
    let [first_file, second_file] = create()?;
    first.state = DescriptorPreparation::Ready(FileDescriptor {
        inner: first_file,
        cloexec,
    });
    second.state = DescriptorPreparation::Ready(FileDescriptor {
        inner: second_file,
        cloexec,
    });
    Ok([first, second])
}

/// Get a file-like object by `fd`.
pub fn get_file_like(fd: c_int) -> StarryResult<Arc<dyn FileLike>> {
    FD_TABLE.with(|fd_table| {
        fd_table
            .as_ref()
            .expect("file descriptor table already released")
            .lookup(fd)
    })
}

/// Returns true iff `fd` was opened with `O_PATH`.
///
/// Used by syscalls that man explicitly forbids on PATH file descriptors
/// (fchmod / fchown / fsetxattr / ioctl / mmap / fallocate / ...). Per
/// man 2 open §"O_PATH": "other file operations ... fail with the error
/// EBADF."
pub fn fd_is_path(fd: c_int) -> bool {
    get_file_like(fd)
        .map(|f| f.open_flags() & O_PATH != 0)
        .unwrap_or(false)
}

/// Add a file to the file descriptor table.
pub fn add_file_like(f: Arc<dyn FileLike>, cloexec: bool) -> crate::StarryResult<c_int> {
    let max_nofile = current_user_task()
        .as_thread()
        .proc_data
        .rlimit_current(RLIMIT_NOFILE);
    let fd_table = current_fd_table();
    let fd = table::insert_in_range(
        &fd_table,
        0,
        max_nofile.min(crate::task::NR_OPEN as u64) as usize,
        FileDescriptor { inner: f, cloexec },
    )?;
    Ok(fd as c_int)
}

/// Close a file by `fd`.
pub fn close_file_like(fd: c_int) -> StarryResult {
    let removed = current_fd_table().write().remove(fd as usize);
    let Some(f) = removed.into_descriptor() else {
        return Err(StarryError::BadFileDescriptor);
    };
    debug!("close_file_like <= count: {}", Arc::strong_count(&f.inner));
    release_locks_on_close(f);
    Ok(())
}

fn fd_tables_contain_file(file: &Arc<dyn FileLike>) -> bool {
    tasks().into_iter().any(|task| {
        if task.state() == ThreadState::Exited {
            return false;
        }
        let Some(table) = task.as_thread().fd_table() else {
            return false;
        };
        let table = table.read();
        table
            .ids()
            .any(|id| table.get(id).is_some_and(|fd| Arc::ptr_eq(&fd.inner, file)))
    })
}

fn notify_close_write(fd: &FileDescriptor) {
    let access = fd.inner.open_flags() & O_ACCMODE;
    let filesystem_backed = fd.inner.is::<File>()
        || fd
            .inner
            .downcast_ref::<Pipe>()
            .and_then(Pipe::named_file)
            .is_some();
    if (access == O_WRONLY || access == O_RDWR) && filesystem_backed {
        let path = fd.inner.path();
        inotify::notify_close_write_path(path.as_ref());
    }
}

/// Close-time advisory-lock cleanup (the kernel side of POSIX
/// "close-eats-locks", plus OFD release-on-last-close):
///
///   1. Drop every POSIX record lock the calling pid owns on the inode
///      (Linux `locks_remove_posix()` driven by `filp_close()`).
///   2. Drop the `FileDescriptor` so the `Arc<dyn FileLike>` ref
///      count goes down — if this was the last reference, any OFD locks
///      held against the now-dead OFD are released (their entries are
///      pruned the next time something walks the table).
///   3. Wake `F_SETLKW`/`F_OFD_SETLKW` waiters parked on this inode so
///      they can re-check whether the freed range now lets them through.
///
/// `fd` is taken by value so the `Arc` actually drops before step 3 — a
/// pre-drop wake would leave the waiter to re-check, see the OFD's
/// `Weak` still alive, and sleep forever.
pub fn release_locks_on_close(fd: FileDescriptor) {
    let key = fd.inner.inode_key();
    let owner = current_user_task().as_thread().proc_data.identity().id();
    // Linux `filp_flush` runs `f_op->flush` on every fd-closing path (explicit
    // close, close_range, dup2/dup3 replacement, exec CLOEXEC, process exit),
    // all of which funnel through here. This is where an mq descriptor drops a
    // matching `mq_notify` registration (`mqueue_flush_file`).
    fd.inner.on_close(owner);
    notify_close_write(&fd);
    if let Some(k) = key {
        crate::syscall::release_inode_posix_locks(owner, k);
        crate::syscall::release_flock_lock_on_close(k, &fd.inner, || {
            fd_tables_contain_file(&fd.inner)
        });
    }
    drop(fd);
    if let Some(k) = key {
        crate::syscall::wake_lock_waiters(k);
        crate::syscall::wake_flock_waiters(k);
    }
}

/// Detaches this task's fd-table owner and closes its descriptors if it held
/// the group's last counted reference.
///
/// This must be called whenever a thread exits because `unshare(CLONE_FILES)`
/// can give one thread a private table. Shared tables remain intact while
/// another installed owner or pending lease exists. Tasks that never
/// installed a table have nothing to release.
pub fn close_all_fds() {
    // Detach the owner from the task scope first: an exiting task must expose
    // no attached table, and only the remaining owners decide whether the
    // shared table still has live sharers. Descriptor destruction runs after
    // the scope mutation guard is released because close-time callbacks walk
    // every task's fd table.
    let owner = current_user_task()
        .as_thread()
        .with_current_scope_mut(|scope| FD_TABLE.scope_mut(scope).take());
    let Some(owner) = owner else {
        return;
    };
    retire_file_table_scope(owner);
}

/// Populate init's unpublished table. Discard the table on installation failure.
pub fn add_stdio(fd_table: &mut FileTable) -> StarryResult<()> {
    assert_eq!(fd_table.count(), 0);
    let cx = fs_snapshot(linux_raw_sys::general::AT_FDCWD)?;
    let console = match open_init_console(&cx) {
        Ok(file) => file,
        Err(err) => {
            warn!("Failed to open /dev/console: {err:?}, starting init without stdio");
            return Ok(());
        }
    };
    install_stdio(fd_table, console)
}

fn open_init_console(cx: &FsContext) -> StarryResult<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(cx, "/dev/console")?
        .into_file()?;
    Ok(File::open_device(file, O_RDWR)?)
}

fn install_stdio(fd_table: &mut FileTable, console: File) -> StarryResult<()> {
    let descriptor = FileDescriptor {
        inner: Arc::new(console),
        cloexec: false,
    };
    for _ in 0..3 {
        fd_table
            .add(descriptor.clone())
            .map_err(|_| StarryError::TooManyOpenFiles)?;
    }
    Ok(())
}

#[cfg(all(test, axtest))]
fn prepared_descriptor_stays_hidden_until_install_for_test() -> bool {
    fn descriptor() -> FileDescriptor {
        let (read_end, _write_end) = Pipe::new();
        FileDescriptor {
            inner: Arc::new(read_end),
            cloexec: true,
        }
    }

    let table = Arc::new(RawSpinRwLock::new(
        FileTable::try_new().expect("file table allocation failed"),
    ));
    let prepared =
        PreparedFileDescriptor::prepare_in(table.clone(), || Ok(descriptor()), AX_FILE_LIMIT)
            .unwrap();
    let reserved_fd = prepared.fd;
    let hidden = table.read().get(reserved_fd).is_none();
    let counted_against_limit =
        PreparedFileDescriptor::prepare_in(table.clone(), || Ok(descriptor()), 1).is_err();
    let installed_descriptor = descriptor();
    let Ok(installed_fd) = table.write().add(installed_descriptor) else {
        return false;
    };
    let allocation_skipped_reservation = installed_fd != reserved_fd;
    let cloned = clone_file_table(&table).expect("cloned table allocation failed");
    let clone_excluded_reservation = cloned.get(reserved_fd).is_none()
        && cloned.get(installed_fd).is_some()
        && cloned.count() == 1;
    drop(prepared);
    let reused_descriptor = descriptor();
    let Ok(reused_fd) = table.write().add(reused_descriptor) else {
        return false;
    };
    let rollback_released_number = reused_fd == reserved_fd;

    let install_table = Arc::new(RawSpinRwLock::new(
        FileTable::try_new().expect("file table allocation failed"),
    ));
    let prepared = PreparedFileDescriptor::prepare_in(
        install_table.clone(),
        || Ok(descriptor()),
        AX_FILE_LIMIT,
    )
    .unwrap();
    let installed_fd = prepared.fd;
    prepared.install();
    let install_made_visible = install_table.read().get(installed_fd).is_some();

    hidden
        && counted_against_limit
        && allocation_skipped_reservation
        && clone_excluded_reservation
        && rollback_released_number
        && install_made_visible
}

#[cfg(all(test, axtest))]
fn stable_descriptor_lookup_avoids_repeated_read_lock_for_test() -> bool {
    let (read_end, _write_end) = Pipe::new();
    let scope = FileTableScope::try_new().expect("file table scope allocation failed");
    assert!(
        scope
            .table()
            .write()
            .add(FileDescriptor {
                inner: Arc::new(read_end),
                cloexec: false,
            })
            .is_ok()
    );
    let before = FD_TABLE_LOOKUP_READ_LOCKS.load(Ordering::Relaxed);
    scope.lookup(0).unwrap();
    scope.lookup(0).unwrap();

    FD_TABLE_LOOKUP_READ_LOCKS.load(Ordering::Relaxed) - before == 1
}

#[cfg(all(test, axtest))]
fn alternating_descriptor_lookup_avoids_cache_thrashing_for_test() -> bool {
    let (first_read, _first_write) = Pipe::new();
    let (second_read, _second_write) = Pipe::new();
    let scope = FileTableScope::try_new().expect("file table scope allocation failed");
    assert!(
        scope
            .table()
            .write()
            .add(FileDescriptor {
                inner: Arc::new(first_read),
                cloexec: false,
            })
            .is_ok()
    );
    assert!(
        scope
            .table()
            .write()
            .add(FileDescriptor {
                inner: Arc::new(second_read),
                cloexec: false,
            })
            .is_ok()
    );
    let before = FD_TABLE_LOOKUP_READ_LOCKS.load(Ordering::Relaxed);
    scope.lookup(0).unwrap();
    scope.lookup(1).unwrap();
    scope.lookup(0).unwrap();
    scope.lookup(1).unwrap();

    FD_TABLE_LOOKUP_READ_LOCKS.load(Ordering::Relaxed) - before == 2
}

#[cfg(all(test, axtest))]
fn descriptor_lookup_invalidates_after_reuse_for_test() -> bool {
    let scope = FileTableScope::try_new().expect("file table scope allocation failed");
    let (first_read, _first_write) = Pipe::new();
    let (second_read, _second_write) = Pipe::new();
    assert!(
        scope
            .table()
            .write()
            .add(FileDescriptor {
                inner: Arc::new(first_read),
                cloexec: false,
            })
            .is_ok()
    );
    let first = scope.lookup(0).ok();
    let removed = scope.table().write().remove(0);
    assert!(removed.descriptor().is_some());
    drop(removed);
    assert!(
        scope
            .table()
            .write()
            .add(FileDescriptor {
                inner: Arc::new(second_read),
                cloexec: false,
            })
            .is_ok()
    );
    let second = scope.lookup(0).ok();
    match (first, second) {
        (Some(first), Some(second)) => !Arc::ptr_eq(&first, &second),
        _ => false,
    }
}

#[cfg(all(test, axtest))]
fn cloned_table_scope_invalidates_after_fd_reuse_for_test() -> bool {
    let parent = FileTableScope::try_new().expect("file table scope allocation failed");
    let (parent_read, _parent_write) = Pipe::new();
    assert!(
        parent
            .table()
            .write()
            .add(FileDescriptor {
                inner: Arc::new(parent_read),
                cloexec: false,
            })
            .is_ok()
    );

    let child =
        clone_file_table_scope(&parent.table()).expect("cloned table scope allocation failed");
    let first = child.lookup(0).ok();
    let removed = child.table().write().remove(0);
    assert!(removed.descriptor().is_some());
    drop(removed);
    let (child_read, _child_write) = Pipe::new();
    assert!(
        child
            .table()
            .write()
            .add(FileDescriptor {
                inner: Arc::new(child_read),
                cloexec: false,
            })
            .is_ok()
    );
    let second = child.lookup(0).ok();

    match (first, second) {
        (Some(first), Some(second)) => !Arc::ptr_eq(&first, &second),
        _ => false,
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    /// The anonymous-inode metadata commit is exhaustive over serial orders:
    /// any sequence of partial `fchown` requests keeps the fields that were
    /// not named, and any sequence of complete requests ends on exactly one
    /// of them — never a mix. The value type has a single mutating entry
    /// (`apply`), which is also the production commit path, so the model and
    /// the implementation cannot drift apart.
    #[axtest::axtest]
    fn anon_inode_owner_commits_are_whole() {
        use super::AnonInodeMeta;

        let partial = [(Some(2000), None), (None, Some(3000))];
        for order in [[0usize, 1], [1, 0]] {
            let mut meta = AnonInodeMeta::new(0o010600, 1000, 1000);
            for index in order {
                meta.apply(0o010600, None, Some(partial[index]));
            }
            assert_eq!(
                (meta.uid(), meta.gid()),
                (2000, 3000),
                "partial requests must preserve the unnamed field"
            );
        }

        let complete = [(Some(2000), Some(2000)), (Some(3000), Some(3000))];
        for order in [[0usize, 1], [1, 0]] {
            let mut meta = AnonInodeMeta::new(0o010600, 1000, 1000);
            for index in order {
                meta.apply(0o010600, None, Some(complete[index]));
            }
            assert!(
                matches!((meta.uid(), meta.gid()), (2000, 2000) | (3000, 3000)),
                "complete requests must end on one whole owner pair"
            );
        }

        // A chown-only request clears privileged bits even with no named
        // owner field, and a chmod request sets its bits absolutely.
        let mut meta = AnonInodeMeta::new(0o017777, 0, 0);
        meta.apply(0o010000, None, Some((None, None)));
        assert_eq!(meta.mode() & 0o6000, 0, "chown clears SUID/SGID");
        assert_eq!(meta.mode() & 0o1000, 0o1000, "sticky survives chown");
        meta.apply(0o010000, Some(0o4644), None);
        assert_eq!(meta.mode(), 0o014644, "chmod sets bits absolutely");
    }

    /// Authorization observes the metadata the commit replaces, and a denied
    /// request leaves it untouched. The production entry (`update_authorized`)
    /// runs both steps under the caller's single lock, so the owner a check was
    /// granted against cannot change before the update lands.
    #[axtest::axtest]
    fn anon_inode_authorization_precedes_commit() {
        use super::*;

        let mut meta = AnonInodeMeta::new(0o010600, 1000, 2000);
        let denied = meta.update_authorized(
            &|_, uid, gid| {
                assert_eq!((uid, gid), (1000, 2000), "authorize sees current owner");
                Err(StarryError::OperationNotPermitted)
            },
            0o010600,
            Some(0o4644),
            Some((Some(0), Some(0))),
        );
        assert!(matches!(denied, Err(StarryError::OperationNotPermitted)));
        assert_eq!(
            (meta.mode(), meta.uid(), meta.gid()),
            (0o010600, 1000, 2000),
            "a denied request must not modify metadata"
        );

        let granted = meta.update_authorized(
            &|_, uid, gid| {
                assert_eq!((uid, gid), (1000, 2000), "authorize sees current owner");
                Ok(())
            },
            0o010600,
            None,
            Some((Some(3000), None)),
        );
        assert!(granted.is_ok());
        assert_eq!(
            (meta.mode(), meta.uid(), meta.gid()),
            (0o010600, 3000, 2000),
            "an authorized partial request commits only the named field"
        );
    }
    use crate::task::{
        PidReservation, PidReservationKind, ROOT_PID_NS, UserThreadOptions, new_test_user_thread,
        prepare_user_thread,
    };

    #[axtest::axtest]
    fn proc_installation_identity_follows_the_table_not_the_file() {
        use super::*;

        let original = FileTableScope::try_new().expect("file table scope allocation failed");
        let (read_end, _write_end) = Pipe::new();
        let descriptor = FileDescriptor {
            inner: Arc::new(read_end),
            cloexec: false,
        };
        let fd = original
            .table()
            .write()
            .add(descriptor.clone())
            .ok()
            .unwrap();
        let duplicate = original.table().write().add(descriptor).ok().unwrap();
        let (file, token) = original.proc_descriptor(fd).unwrap();
        let (_, duplicate_token) = original.proc_descriptor(duplicate).unwrap();
        assert!(!Arc::ptr_eq(&token, &duplicate_token));

        // A second prepared owner shares the table: the /proc installation
        // identity follows the table, so both owners observe the same token.
        let shared = original.share();
        let shared_table = shared.table();
        original.table().write().set_cloexec(fd, true).unwrap();
        let (_, shared_token) = sample_proc_descriptor(&shared_table, fd).unwrap();
        assert!(Arc::ptr_eq(&token, &shared_token));
        let pinned = pin_proc_descriptor(&shared_table, fd, &Arc::downgrade(&token)).unwrap();
        assert!(Arc::ptr_eq(&file, &pinned));

        let copied = clone_file_table_scope(&original.table())
            .expect("cloned table scope allocation failed");
        let (copied_file, copied_token) = copied.proc_descriptor(fd).unwrap();
        assert!(Arc::ptr_eq(&file, &copied_file));
        assert!(!Arc::ptr_eq(&token, &copied_token));
        assert!(Arc::ptr_eq(
            &copied_file,
            &copied
                .pin_proc_descriptor(fd, &Arc::downgrade(&copied_token))
                .unwrap()
        ));
    }

    #[axtest::axtest]
    fn descriptor_reservation_precedes_fallible_file_creation() {
        use super::*;
        let table = Arc::new(RawSpinRwLock::new(
            FileTable::try_new().expect("file table allocation failed"),
        ));
        let result = PreparedFileDescriptor::prepare_in(
            table.clone(),
            || {
                let guard = table
                    .try_write()
                    .expect("file creation must run outside the table lock");
                assert_eq!(guard.count(), 1, "reserve the fd before creating its file");
                assert!(guard.is_reserved(0));
                assert!(guard.get(0).is_none());
                Err(StarryError::NoMemory)
            },
            AX_FILE_LIMIT,
        );
        assert!(matches!(result, Err(StarryError::NoMemory)));
        assert_eq!(
            table.read().count(),
            0,
            "failed creation must release its reservation"
        );
        assert_eq!(
            table::reserve_in_range(&table, 0, crate::task::NR_OPEN).unwrap(),
            0
        );
        let result = PreparedFileDescriptor::prepare_in(
            table.clone(),
            || panic!("fd exhaustion must precede file allocation"),
            1,
        );
        assert!(matches!(result, Err(StarryError::TooManyOpenFiles)));
        table.write().release_reserved(0);
    }
    #[axtest::axtest]
    fn prepared_descriptor_stays_hidden_until_install() {
        assert!(super::prepared_descriptor_stays_hidden_until_install_for_test());
    }

    #[axtest::axtest]
    fn stable_descriptor_lookup_avoids_repeated_shared_read_lock() {
        assert!(
            super::stable_descriptor_lookup_avoids_repeated_read_lock_for_test(),
            "a stable descriptor lookup must not update one shared reader-count cache line twice"
        );
    }

    #[axtest::axtest]
    fn alternating_descriptor_lookup_avoids_cache_thrashing() {
        assert!(
            super::alternating_descriptor_lookup_avoids_cache_thrashing_for_test(),
            "two stable descriptors must not evict each other from the task-local lookup cache"
        );
    }

    #[axtest::axtest]
    fn descriptor_lookup_invalidates_after_fd_reuse() {
        assert!(
            super::descriptor_lookup_invalidates_after_reuse_for_test(),
            "fd reuse must invalidate the task-local lookup cache"
        );
    }

    #[axtest::axtest]
    fn cloned_table_scope_invalidates_after_fd_reuse() {
        assert!(
            super::cloned_table_scope_invalidates_after_fd_reuse_for_test(),
            "a private fd-table clone must bind its lookup cache to the cloned table generation"
        );
    }

    /// A descriptor that counts its close callbacks.
    struct CloseCounter {
        closes: AtomicUsize,
    }

    impl CloseCounter {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                closes: AtomicUsize::new(0),
            })
        }

        fn closes(&self) -> usize {
            self.closes.load(Ordering::Relaxed)
        }
    }

    impl axpoll::Pollable for CloseCounter {
        fn poll(&self) -> axpoll::IoEvents {
            axpoll::IoEvents::empty()
        }

        unsafe fn register_shared(
            &self,
            _sink: &mut dyn axpoll::SharedRegistrationSink,
            _events: axpoll::IoEvents,
        ) {
        }
    }

    impl FileLike for CloseCounter {
        fn validate_write_access(&self) -> StarryResult {
            Ok(())
        }

        fn path(&self) -> Cow<'_, str> {
            Cow::Borrowed("close-counter")
        }

        fn on_close(&self, _owner: PidIdentityId) {
            self.closes.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn descriptor(file: &Arc<CloseCounter>, cloexec: bool) -> FileDescriptor {
        FileDescriptor {
            inner: file.clone(),
            cloexec,
        }
    }

    /// Runs `body` in a real task that owns a fresh private file table.
    fn run_with_file_table(name: &str, body: impl FnOnce() + Send + 'static) {
        let mut scope = scope_local::Scope::new();
        *FD_TABLE.scope_mut(&mut scope) =
            Some(FileTableScope::try_new().expect("allocate fd table for test task"));
        let (reservation, thread) = new_test_user_thread(scope);
        let options = UserThreadOptions::new(name).expect("prepare file-table test task name");
        let task = prepare_user_thread(body, thread, options)
            .expect("prepare file-table test task")
            .stage()
            .expect("stage file-table test task")
            .activate();
        assert_eq!(task.join(), 0, "{name}: kernel test body did not complete");
        drop(reservation);
    }

    #[axtest::axtest]
    fn exec_snapshot_is_taken_after_the_sibling_teardown() {
        use super::*;

        run_with_file_table("exec-fd-handoff", || {
            let task = current_user_task();
            let thread = task.as_thread();
            let shared_table = current_fd_table();
            let kept = CloseCounter::new();
            let cloexec = CloseCounter::new();
            let closed = CloseCounter::new();
            // fd 0 survives exec, fd 1 is marked close-on-exec by a sibling and
            // fd 2 is closed by a sibling, both before the snapshot point.
            {
                let mut guard = shared_table.write();
                assert!(guard.add(descriptor(&kept, false)).is_ok());
                assert!(guard.add(descriptor(&cloexec, false)).is_ok());
                assert!(guard.add(descriptor(&closed, false)).is_ok());
            }
            let sibling_owner = FD_TABLE.with(|scope| scope.as_ref().unwrap().share());
            // The sibling teardown is complete before the snapshot: the live
            // table already holds the siblings' last CLOEXEC change and close.
            assert!(shared_table.write().set_cloexec(1, true).is_ok());
            let removed = shared_table.write().remove(2);
            assert!(removed.descriptor().is_some());
            drop(removed);

            // The single inheritance snapshot is taken at the commit point, so
            // the new image sees exactly the table its siblings left behind.
            let prepared = prepare_private_file_table(None)
                .unwrap()
                .expect("a still shared table must be copied at the commit point");
            assert!(!Arc::ptr_eq(&prepared.table(), &shared_table));
            assert!(
                prepared.table().read().get(1).unwrap().cloexec,
                "the snapshot must pick up a sibling's last CLOEXEC change"
            );
            assert!(
                prepared.table().read().get(2).is_none(),
                "the snapshot must pick up a sibling's last close"
            );

            // Installing the private table retires the old installed owner
            // through the shared retirement entry.
            let retired = replace_current_file_table(thread, prepared)
                .expect("the shared owner must be replaced");
            retire_file_table_scope(retired);

            // The exec'ing task is unbound from its sibling: it owns a private
            // table holding the snapshot.
            assert!(!current_file_table_is_shared());
            let private = current_fd_table();
            assert!(!Arc::ptr_eq(&private, &shared_table));
            assert!(private.read().get(0).is_some());
            assert!(
                private.read().get(1).unwrap().cloexec,
                "the snapshot keeps a sibling's CLOEXEC change"
            );
            // The sharer still owns its table and keeps its descriptors.
            assert_eq!(shared_table.read().count(), 2);
            assert!(shared_table.read().get(0).is_some());
            assert_eq!(kept.closes(), 0);
            assert_eq!(cloexec.closes(), 0);
            assert_eq!(closed.closes(), 0);

            // The shared CLOEXEC close operates on the private table only.
            close_cloexec_descriptors(&private);
            assert_eq!(kept.closes(), 0);
            assert_eq!(cloexec.closes(), 1);
            assert!(private.read().get(0).is_some());
            assert!(private.read().get(1).is_none());
            assert_eq!(
                shared_table.read().count(),
                2,
                "a sharer keeps the descriptor the private table closed"
            );
            assert_eq!(cloexec.closes(), 1);

            // The lease is now the last reference to the old group. Its
            // cancellation closes that table, not the exec snapshot.
            drop(sibling_owner);
            assert_eq!(kept.closes(), 1);
            assert_eq!(cloexec.closes(), 2);
            assert_eq!(closed.closes(), 0);
            assert_eq!(shared_table.read().count(), 0);
        });
    }

    #[axtest::axtest]
    fn installed_owner_retirement_closes_only_for_the_last_owner() {
        use super::*;

        run_with_file_table("fd-owner-retirement", || {
            let task = current_user_task();
            let thread = task.as_thread();
            // A temporary table handle stays alive across the whole test: it
            // never counts as an owner and never delays a close.
            let table = current_fd_table();
            let file = CloseCounter::new();
            assert!(table.write().add(descriptor(&file, false)).is_ok());

            let lease = FD_TABLE.with(|scope| scope.as_ref().unwrap().share());
            assert!(current_file_table_is_shared());
            drop(lease);
            assert!(!current_file_table_is_shared());
            assert_eq!(file.closes(), 0, "cancellation leaves the owner intact");
            assert!(Arc::ptr_eq(&current_fd_table(), &table));
            assert!(table.read().get(0).is_some());

            // A second installed owner: retiring one of two owners only gives
            // up that ownership, so the shared descriptor stays open.
            let sharer =
                FileTableScope::install(FD_TABLE.with(|scope| scope.as_ref().unwrap().share()));
            assert!(current_file_table_is_shared());
            retire_file_table_scope(sharer);
            assert!(!current_file_table_is_shared());
            assert_eq!(file.closes(), 0, "a table with a live owner must not close");
            assert_eq!(table.read().count(), 1);

            // Install a lease and retire the previous owner first. Installation
            // transfers the lease without an intermediate release.
            let lease = FD_TABLE.with(|scope| scope.as_ref().unwrap().share());
            let old = replace_current_file_table(thread, lease).expect("replaced");
            retire_file_table_scope(old);
            assert!(!current_file_table_is_shared());
            assert_eq!(file.closes(), 0);
            assert!(Arc::ptr_eq(&current_fd_table(), &table));
            assert!(table.read().get(0).is_some());

            // A private replacement duplicates the descriptors, but the old
            // installed owner still completes its lifecycle through the same
            // retirement entry.
            let sharer =
                FileTableScope::install(FD_TABLE.with(|scope| scope.as_ref().unwrap().share()));
            let prepared = prepare_private_file_table(None)
                .unwrap()
                .expect("a shared table must be copied");
            // The sharer leaves first, so the replacement retires the last
            // owner of the old table.
            retire_file_table_scope(sharer);
            assert_eq!(file.closes(), 0, "a sharer that is not last closes nothing");
            let retired = replace_current_file_table(thread, prepared).expect("replaced");
            retire_file_table_scope(retired);
            assert_eq!(
                file.closes(),
                1,
                "the last owner of the replaced table closes exactly once"
            );
            assert_eq!(
                table.read().count(),
                0,
                "the retired table detached its storage although a temporary handle is alive"
            );
            let private = current_fd_table();
            assert!(!Arc::ptr_eq(&private, &table));
            assert!(
                private.read().get(0).is_some(),
                "the replacement keeps the descriptor the retired table closed"
            );
            assert_eq!(file.closes(), 1);

            // The final installed owner closes every remaining descriptor once.
            let remaining = CloseCounter::new();
            assert!(private.write().add(descriptor(&remaining, false)).is_ok());
            crate::file::close_all_fds();
            assert_eq!(
                file.closes(),
                2,
                "the last owner closes the replacement's descriptor too"
            );
            assert_eq!(remaining.closes(), 1);
            assert_eq!(private.read().count(), 0);

            // If the last installed owner retires before the lease is
            // cancelled, the lease must finish the close without waiting for
            // a temporary handle to drop.
            let owner = FileTableScope::try_new().unwrap();
            let table = owner.table();
            let file = CloseCounter::new();
            assert!(table.write().add(descriptor(&file, false)).is_ok());
            let lease = owner.share();
            retire_file_table_scope(owner);
            assert_eq!(file.closes(), 0);
            assert!(table.read().get(0).is_some());
            drop(lease);
            assert_eq!(file.closes(), 1);
            assert_eq!(table.read().count(), 0);
        });
    }

    #[axtest::axtest]
    fn unshare_close_range_privatizes_without_affecting_sharers() {
        use super::*;

        run_with_file_table("close-range-unshare", || {
            let task = current_user_task();
            let thread = task.as_thread();
            let shared_table = current_fd_table();
            let kept = CloseCounter::new();
            let closed = CloseCounter::new();
            ensure_fd_capacity(&shared_table, 1500).unwrap();
            {
                let mut guard = shared_table.write();
                assert!(guard.add_at(0, descriptor(&kept, false)).is_ok());
                assert!(guard.add_at(2, descriptor(&closed, false)).is_ok());
                assert!(guard.add_at(1500, descriptor(&kept, false)).is_ok());
            }
            let sibling_owner = FD_TABLE.with(|scope| scope.as_ref().unwrap().share());

            // close_range(2, 2, CLOSE_RANGE_UNSHARE): a descriptor survives above
            // the range, so the private copy keeps the middle hole and closes it
            // there before the single scope replacement commits.
            let prepared = prepare_private_file_table(Some((2, 2)))
                .unwrap()
                .expect("a shared table must prepare a private copy");
            let private = prepared.table();
            assert_eq!(
                private.read().ids().collect::<Vec<_>>(),
                alloc::vec![0, 2, 1500]
            );
            close_installed_range(&private, 2, 2);
            let retired = replace_current_file_table(thread, prepared)
                .expect("the shared owner must be replaced");
            retire_file_table_scope(retired);

            assert_eq!(closed.closes(), 1);
            assert_eq!(kept.closes(), 0);
            let current = current_fd_table();
            assert!(!Arc::ptr_eq(&current, &shared_table));
            assert_eq!(
                current.read().ids().collect::<Vec<_>>(),
                alloc::vec![0, 1500]
            );
            assert!(!current_file_table_is_shared());
            // The sharer keeps the closed descriptor: only the private table
            // closed the range.
            assert_eq!(
                shared_table.read().ids().collect::<Vec<_>>(),
                alloc::vec![0, 2, 1500]
            );
            // The private table needs no further copy for a later unshare.
            assert!(prepare_private_file_table(None).unwrap().is_none());
            drop(sibling_owner);
            assert_eq!(closed.closes(), 2);
            assert_eq!(kept.closes(), 2);
            assert_eq!(shared_table.read().count(), 0);
        });
    }

    #[axtest::axtest]
    fn prepared_private_table_rollback_keeps_shared_table_and_skips_closes() {
        use super::*;

        run_with_file_table("prepared-fd-rollback", || {
            let shared_table = current_fd_table();
            let file = CloseCounter::new();
            assert!(shared_table.write().add(descriptor(&file, false)).is_ok());
            let sibling_owner = FD_TABLE.with(|scope| scope.as_ref().unwrap().share());

            // A copy that is never published only rolls its references back.
            let prepared = prepare_private_file_table(None)
                .unwrap()
                .expect("a shared table must prepare a private copy");
            drop(prepared);
            assert!(Arc::ptr_eq(&current_fd_table(), &shared_table));
            assert_eq!(shared_table.read().count(), 1);
            assert!(shared_table.read().get(0).is_some());
            assert_eq!(file.closes(), 0, "an unpublished copy must not close");

            // A failed preparation leaves the shared table, its owner and its
            // descriptors untouched.
            let probe =
                ax_std::os::arceos::task::thread::ThreadAllocationProbe::fail_at(0).unwrap();
            let failed = prepare_private_file_table(None);
            drop(probe);
            assert!(matches!(failed, Err(StarryError::NoMemory)));
            assert!(Arc::ptr_eq(&current_fd_table(), &shared_table));
            assert!(current_file_table_is_shared());
            assert_eq!(shared_table.read().count(), 1);
            assert!(shared_table.read().get(0).is_some());
            assert_eq!(file.closes(), 0);
            drop(sibling_owner);
        });
    }

    #[axtest::axtest]
    fn dup_at_capacity_failure_preserves_target_and_identity() {
        use super::*;

        run_with_file_table("dup-at-capacity-failure", || {
            let table = current_fd_table();
            let source = CloseCounter::new();
            let target = CloseCounter::new();
            let source_dyn: Arc<dyn FileLike> = source.clone();
            let target_dyn: Arc<dyn FileLike> = target.clone();
            assert!(
                table
                    .write()
                    .add(FileDescriptor {
                        inner: source_dyn.clone(),
                        cloexec: false,
                    })
                    .is_ok()
            );
            ensure_fd_capacity(&table, 5).unwrap();
            assert!(
                table
                    .write()
                    .add_at(
                        5,
                        FileDescriptor {
                            inner: target_dyn.clone(),
                            cloexec: false,
                        }
                    )
                    .is_ok()
            );
            let identity = Arc::new(());
            assert!(table.write().install_proc_identity(5, &identity).is_some());
            let capacity = table.read().capacity();
            let generation = table.read().generation().load(Ordering::Acquire);

            // Growing the table for a high target is fallible: the injected
            // ENOMEM must leave the target slot, its descriptor and its /proc
            // installation identity untouched.
            let probe =
                ax_std::os::arceos::task::thread::ThreadAllocationProbe::fail_at(0).unwrap();
            let result = dup_at(&table, 0, 1500, true);
            assert_eq!(probe.attempts(), 1);
            drop(probe);
            assert!(matches!(result, Err(StarryError::NoMemory)));
            assert!(table.read().get(1500).is_none());
            assert_eq!(table.read().count(), 2);
            let (_, kept) = table.read().proc_descriptor_snapshot(5).unwrap();
            assert!(Arc::ptr_eq(&kept.unwrap(), &identity));
            assert!(Arc::ptr_eq(
                &table.read().get(5).unwrap().inner,
                &target_dyn
            ));

            // Linux still reports EBADF if the source is invalid when the
            // locked operation interprets the failed growth result.
            let probe =
                ax_std::os::arceos::task::thread::ThreadAllocationProbe::fail_at(0).unwrap();
            let invalid_source = dup_at(&table, 99, 1600, true);
            assert_eq!(probe.attempts(), 1, "growth must actually report ENOMEM");
            drop(probe);
            assert!(matches!(
                invalid_source,
                Err(StarryError::BadFileDescriptor)
            ));
            assert_eq!(table.read().count(), 2);
            assert_eq!(table.read().capacity(), capacity);
            assert_eq!(
                table.read().generation().load(Ordering::Acquire),
                generation
            );
            assert_eq!(source.closes(), 0);
            assert_eq!(target.closes(), 0);

            // A target number beyond the unified table limit is an invalid
            // descriptor number, not a file-table limit error.
            assert!(matches!(
                dup_at(&table, 0, crate::task::NR_OPEN, false),
                Err(StarryError::BadFileDescriptor)
            ));
            assert_eq!(table.read().count(), 2);

            // A reserved target reports EBUSY and keeps its reservation, and an
            // invalid source still wins over the reservation check.
            let reserved = table::reserve_in_range(&table, 7, 8).unwrap();
            assert_eq!(reserved, 7);
            assert!(matches!(
                dup_at(&table, 0, 7, false),
                Err(StarryError::ResourceBusy)
            ));
            assert!(matches!(
                dup_at(&table, 99, 7, false),
                Err(StarryError::BadFileDescriptor)
            ));
            assert!(table.read().is_reserved(7));
            assert!(table.read().get(7).is_none());
            assert_eq!(table.read().count(), 3);
            table.write().release_reserved(reserved);
            assert_eq!(table.read().count(), 2);

            // Without the injected failure the same replacement grows the table
            // and installs the duplicate.
            let displaced = dup_at(&table, 0, 1500, true).unwrap();
            assert!(displaced.descriptor().is_none());
            assert_eq!(table.read().count(), 3);
            let installed = table.read().get(1500).unwrap().clone();
            assert!(installed.cloexec);
            assert!(Arc::ptr_eq(&installed.inner, &source_dyn));

            // The grown table still reports an allocation failure for the next
            // growth boundary and keeps the target slot untouched.
            let grown_identity = Arc::new(());
            assert!(
                table
                    .write()
                    .install_proc_identity(1500, &grown_identity)
                    .is_some()
            );
            let probe =
                ax_std::os::arceos::task::thread::ThreadAllocationProbe::fail_at(0).unwrap();
            let growth_failure = dup_at(&table, 0, 4000, false);
            drop(probe);
            assert!(matches!(growth_failure, Err(StarryError::NoMemory)));
            assert!(table.read().get(4000).is_none());
            assert_eq!(table.read().count(), 3);
            let (_, kept) = table.read().proc_descriptor_snapshot(1500).unwrap();
            assert!(Arc::ptr_eq(&kept.unwrap(), &grown_identity));
        });
    }

    #[axtest::axtest]
    fn sparse_high_fd_range_closes_outside_table_lock() {
        use super::*;

        run_with_file_table("sparse-range-close", || {
            let table = current_fd_table();
            ensure_fd_capacity(&table, 2047).unwrap();
            let file = CloseCounter::new();
            let file_dyn: Arc<dyn FileLike> = file.clone();
            {
                let mut guard = table.write();
                for fd in [0usize, 1500, 2047] {
                    assert!(
                        guard
                            .add_at(
                                fd,
                                FileDescriptor {
                                    inner: file_dyn.clone(),
                                    cloexec: false,
                                }
                            )
                            .is_ok()
                    );
                }
            }

            // The allocation audit belongs to the locked detach batch, not
            // the close callback, which runs in ordinary task context.
            table::drain_installed_range(
                &table,
                0,
                2047,
                |_| true,
                |descriptor| {
                    assert!(
                        table.try_write().is_some(),
                        "range close must release its table guard before the callback"
                    );
                    assert!(
                        ax_std::os::arceos::task::thread::current::validate_blocking_context()
                            .is_ok(),
                        "the callback must run outside an IRQ-off audit scope"
                    );
                    release_locks_on_close(descriptor);
                },
            );
            assert_eq!(table.read().count(), 0);
            assert_eq!(file.closes(), 3);
        });
    }

    #[axtest::axtest]
    fn detaching_a_slot_keeps_its_proc_identity_off_the_table_lock() {
        use super::*;

        run_with_file_table("detached-slot-identity", || {
            let table = current_fd_table();
            let file = CloseCounter::new();
            let sparse_fd = 1500;
            ensure_fd_capacity(&table, sparse_fd).unwrap();
            assert!(
                table
                    .write()
                    .add_at(sparse_fd, descriptor(&file, false))
                    .is_ok()
            );
            let identity = Arc::new(());
            assert!(
                table
                    .write()
                    .install_proc_identity(sparse_fd, &identity)
                    .is_some()
            );
            // The slot now holds the only strong reference to the identity.
            drop(identity);

            // Audit only the range-close batch under the table lock. The
            // detached slot and its identity must leave the IRQ-off window.
            let mut guard = table.write();
            let audit = ax_alloc::alloc_audit::AllocAuditScope::enter();
            let (step, removed) = guard.detach_next_in_range(1024, 2047, &|_| true);
            let counts = audit.finish_counts();
            drop(guard);
            assert!(matches!(step, table::RangeStep::Found(fd) if fd == sparse_fd));
            let removed = removed.expect("range close must detach the selected slot");
            assert_eq!(counts.allocations, 0, "the detach batch must not allocate");
            assert_eq!(
                counts.deallocations, 0,
                "the detach batch must not destroy its /proc identity under the table lock"
            );
            let (detached, identity) = removed.into_parts();
            assert!(
                identity.is_some(),
                "the /proc identity must leave the table lock with the detached slot"
            );
            drop(identity);
            drop(detached);

            // dup3: the displaced slot hands its identity out the same way.
            assert!(table.write().add(descriptor(&file, false)).is_ok());
            assert!(table.write().add(descriptor(&file, false)).is_ok());
            let identity = Arc::new(());
            assert!(table.write().install_proc_identity(1, &identity).is_some());
            drop(identity);
            let mut guard = table.write();
            let audit = ax_alloc::alloc_audit::AllocAuditScope::enter();
            let displaced = guard.replace_installed(0, 1, false);
            let counts = audit.finish_counts();
            drop(guard);
            let displaced = displaced.unwrap();
            assert_eq!(
                counts.allocations, 0,
                "dup3 must not allocate under the lock"
            );
            assert_eq!(
                counts.deallocations, 0,
                "dup3 must not destroy the displaced /proc identity under the lock"
            );
            let (detached, identity) = displaced.into_parts();
            assert!(
                identity.is_some(),
                "the displaced /proc identity must leave the table lock"
            );
            drop(identity);
            drop(detached);
            assert!(table.read().get(1).is_some());
        });
    }

    #[axtest::axtest]
    fn exec_snapshot_failure_is_fatal_instead_of_a_recoverable_success() {
        use core::ptr::null;

        use ax_runtime::hal::cpu::user::UserContext;
        use starry_signal::{SignalDisposition, SignalInfo, Signo};

        use crate::syscall::{do_execve, fail_next_exec_file_table_snapshot_for_test};

        extern "C" fn segv_handler(_: i32) {}

        // Like the clone publication fixture, reserve the init slot without
        // publishing a process so the test subjects accept SIGKILL.
        let _init_reservation =
            PidReservation::reserve(&ROOT_PID_NS, PidReservationKind::ProcessLeader)
                .expect("reserve init PID before spawning exec test tasks");

        for (name, private_kill) in [("exec-snapshot-segv", false), ("exec-snapshot-kill", true)] {
            run_with_file_table(name, move || {
                let task = current_user_task();
                let table = current_fd_table();
                let kept = CloseCounter::new();
                let fd = table
                    .write()
                    .add(descriptor(&kept, true))
                    .ok()
                    .expect("install a close-on-exec descriptor");
                let (_, installation) =
                    sample_proc_descriptor(&table, fd).expect("sample descriptor before exec");
                let lease = FD_TABLE.with(|scope| {
                    scope
                        .as_ref()
                        .expect("exec test task owns an fd table")
                        .share()
                });

                let fs = current_fs_snapshot();
                let (path, loc) = ["/bin/busybox", "/bin/sh", "/sbin/init", "/usr/bin/env"]
                    .into_iter()
                    .find_map(|path| fs.resolve(path).ok().map(|loc| (path, loc)))
                    .expect("exec snapshot test requires an executable candidate in the rootfs");

                let signal = task.as_thread().signal();
                let actions = signal.process().actions();
                actions.lock_irqsave()[Signo::SIGSEGV].disposition =
                    SignalDisposition::Handler(segv_handler);
                if private_kill {
                    let _ = signal.send_signal(SignalInfo::new_kernel(Signo::SIGKILL), false);
                }
                assert_eq!(
                    signal.private_pending().has(Signo::SIGKILL),
                    private_kill,
                    "{name}: unexpected private SIGKILL before exec"
                );

                // Stop at the syscall boundary. The ordinary return-to-user
                // signal delivery and exit paths own termination, not this fixture.
                let mut context = UserContext::new(0, 0usize.into(), 0);
                fail_next_exec_file_table_snapshot_for_test();
                let result = do_execve(&task, &mut context, loc, path.into(), null(), null());
                assert!(
                    matches!(result, Err(StarryError::NoMemory)),
                    "{name}: exec of {path} did not return the injected snapshot ENOMEM: \
                     {result:?}"
                );
                let pending = signal.private_pending();
                assert_eq!(
                    pending.has(Signo::SIGKILL),
                    private_kill,
                    "{name}: exec must preserve the original private SIGKILL state"
                );
                assert_eq!(
                    pending.has(Signo::SIGSEGV),
                    !private_kill,
                    "{name}: exec must force SIGSEGV only without private SIGKILL"
                );
                assert_eq!(
                    matches!(
                        actions.lock_irqsave()[Signo::SIGSEGV].disposition,
                        SignalDisposition::Default
                    ),
                    !private_kill,
                    "{name}: only a forced SIGSEGV overrides the old handler"
                );

                assert!(
                    Arc::ptr_eq(&current_fd_table(), &table),
                    "{name}: snapshot failure replaced the live table"
                );
                let owners = FD_TABLE.with(|scope| {
                    Arc::strong_count(&scope.as_ref().expect("exec retained its fd table").owner)
                });
                assert_eq!(
                    owners, 2,
                    "{name}: expected the installed owner and the lease"
                );
                assert_eq!(table.read().count(), 1, "{name}: fd count changed");
                let (_, unchanged) =
                    sample_proc_descriptor(&table, fd).expect("descriptor survives failed exec");
                assert!(
                    Arc::ptr_eq(&installation, &unchanged),
                    "{name}: snapshot failure changed the descriptor installation"
                );
                assert_eq!(kept.closes(), 0, "{name}: failed exec closed a descriptor");
                drop(lease);
                assert!(
                    !current_file_table_is_shared(),
                    "{name}: owner reference leaked"
                );
                assert_eq!(
                    kept.closes(),
                    0,
                    "{name}: cancelling a non-last lease closed a descriptor"
                );
            });
        }
    }

    #[axtest::axtest]
    fn shared_table_cloexec_unshare_marks_the_range_in_a_private_copy() {
        use super::*;

        run_with_file_table("close-range-cloexec-unshare", || {
            let task = current_user_task();
            let shared_table = current_fd_table();
            let file = CloseCounter::new();
            ensure_fd_capacity(&shared_table, 25).unwrap();
            assert!(
                shared_table
                    .write()
                    .add_at(20, descriptor(&file, false))
                    .is_ok()
            );
            assert!(
                shared_table
                    .write()
                    .add_at(25, descriptor(&file, false))
                    .is_ok()
            );
            let sibling_owner = FD_TABLE.with(|scope| scope.as_ref().unwrap().share());

            // Closing a range can shrink the copy while the highest installed
            // descriptor sits inside it; marking close-on-exec closes nothing,
            // so the private copy must keep every installed descriptor.
            // `CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC`.
            assert_eq!(
                crate::syscall::sys_close_range(&task, 20, 25, (1 << 1) | (1 << 2)).unwrap(),
                0
            );

            let private = current_fd_table();
            assert!(!Arc::ptr_eq(&private, &shared_table));
            assert!(!current_file_table_is_shared());
            let private_guard = private.read();
            for fd in [20usize, 25] {
                let installed = private_guard
                    .get(fd)
                    .unwrap_or_else(|| panic!("fd {fd} must stay installed in the private copy"));
                assert!(installed.cloexec, "fd {fd} must be close-on-exec");
            }
            drop(private_guard);
            let shared_guard = shared_table.read();
            for fd in [20usize, 25] {
                let installed = shared_guard
                    .get(fd)
                    .unwrap_or_else(|| panic!("the sharer must keep fd {fd}"));
                assert!(
                    !installed.cloexec,
                    "the sharer's fd {fd} must stay untouched"
                );
            }
            drop(shared_guard);
            assert_eq!(file.closes(), 0);
            drop(sibling_owner);
            assert_eq!(file.closes(), 2);
            assert_eq!(shared_table.read().count(), 0);
        });
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod flock_close_tests {
    use alloc::sync::Arc;

    use super::{Directory, FileLike};

    #[test]
    fn unlocked_close_does_not_inspect_other_descriptor_tables() {
        let filesystem = axfs_backends::memory::ramfs();
        let location = axfs_ng_vfs::Mountpoint::new_root(&filesystem).root_location();
        let file: Arc<dyn FileLike> = Arc::new(Directory::new(location, 0).unwrap());
        let key = file.inode_key().unwrap();
        crate::syscall::release_flock_lock_on_close(key, &file, || {
            panic!("an unlocked close must not inspect unrelated descriptor tables")
        });
    }
}
