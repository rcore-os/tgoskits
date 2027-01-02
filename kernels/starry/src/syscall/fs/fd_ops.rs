use alloc::{borrow::Cow, format, string::String, sync::Arc};
use core::{
    ffi::{c_char, c_int},
    mem::size_of,
    ops::ControlFlow,
};

use ax_fs_ng::vfs::{FileFlags, OpenOptions, OpenResult, ResolveFlags};
use ax_memory_addr::PAGE_SIZE_4K;
use bitflags::bitflags;
use linux_raw_sys::general::*;

use crate::{
    StarryError, StarryResult,
    device::{DeviceOpen, DeviceOpenAction, driver_at},
    file::{
        AnonymousPipePath, Directory, File, FileDescriptor, FileLike, Kstat, MountTableFile,
        MountTableSource, NsFd, Pipe, add_file_like, close_file_like, close_installed_range,
        current_fd_table, dup_at, get_file_like, insert_in_range, memfd::Memfd,
        prepare_private_file_table, replace_current_file_table, retire_file_table_scope,
        set_cloexec_range, with_fs_snapshot,
    },
    mm::{VmMutPtr, VmPtr, vm_load, vm_load_path_string},
    pseudofs::{ProcTerminal, StarryLinkResolver, cgroup::bind_opened_control, dev::tty},
    task::Cred,
};

/// Convert open flags to [`OpenOptions`].
fn flags_to_options(flags: c_int, mode: __kernel_mode_t, (uid, gid): (u32, u32)) -> OpenOptions {
    let flags = flags as u32;
    let mut options = OpenOptions::new();
    options.mode(mode).user(uid, gid);
    match flags & 0b11 {
        O_RDONLY => options.read(true),
        O_WRONLY => options.write(true),
        _ => options.read(true).write(true),
    };
    if flags & O_APPEND != 0 {
        options.append(true);
    }
    if flags & O_TRUNC != 0 {
        options
            .truncate(true)
            .truncate_with(Memfd::truncate_on_open);
    }
    if flags & O_CREAT != 0 {
        options.create(true);
    }
    // O_EXCL only makes sense with O_CREAT (POSIX). Without O_CREAT, Linux
    // ignores O_EXCL for existing files — busybox blkdiscard opens block
    // devices with O_RDWR|O_EXCL (no O_CREAT).
    if flags & O_EXCL != 0 && flags & O_CREAT != 0 {
        options.create_new(true);
    }
    if flags & O_DIRECTORY != 0 {
        options.directory(true);
    }
    if flags & O_NOFOLLOW != 0 {
        options.no_follow(true);
    }
    if flags & O_DIRECT != 0 {
        options.direct(true);
    }
    // O_PATH must be applied LAST and override conflicting flags: man 2 open
    // "When O_PATH is specified in flags, flag bits other than O_CLOEXEC,
    //  O_DIRECTORY, and O_NOFOLLOW are ignored."
    // Fixes bug-open-path-honors-excl / -path-creat-creates /
    //       -path-dir-write-eisdir / -path-sym-write-enoent.
    if flags & O_PATH != 0 {
        options.path(true);
        // O_PATH: drop access mode (no I/O), drop create/excl/trunc/append
        options.read(true).write(false);
        options
            .create(false)
            .create_new(false)
            .truncate(false)
            .append(false);
    }
    options
}

fn add_to_fd(
    current: &crate::task::UserTaskRef,
    result: OpenResult,
    flags: u32,
    cred: &Arc<Cred>,
) -> StarryResult<i32> {
    let mut controlling_terminal = None;
    let f: Arc<dyn FileLike> = match result {
        OpenResult::File(file) => {
            if flags & O_PATH != 0 {
                return add_file_like(Arc::new(File::new(file, flags)?), flags & O_CLOEXEC != 0);
            }
            let special = file.location().entry().special_kind();
            if special == Some(axfs_ng_vfs::SpecialNodeKind::Fifo) {
                let reservation = crate::file::FileDescriptorReservation::new()?;
                let pipe = Pipe::open_fifo(current, file, flags)?;
                let fd = reservation.fd();
                reservation.install(crate::file::FileDescriptor {
                    inner: Arc::new(pipe),
                    cloexec: flags & O_CLOEXEC != 0,
                });
                return Ok(fd);
            }
            let mount_table = file.location().user_data().get::<MountTableSource>();
            if let Some(source) = mount_table {
                let opened = MountTableFile::open(current, &source, file, flags)?;
                return install_open_file(opened, flags);
            }
            if matches!(
                special,
                Some(
                    axfs_ng_vfs::SpecialNodeKind::CharacterDevice
                        | axfs_ng_vfs::SpecialNodeKind::BlockDevice
                )
            ) {
                let driver = driver_at(file.location())?;
                let (file, driver) = match driver.open_file(current, file, flags)? {
                    DeviceOpenAction::Direct(file) => (file, driver),
                    DeviceOpenAction::Redirect(file) => {
                        let redirected = driver_at(file.location())?;
                        (file, redirected)
                    }
                    #[cfg(any(
                        feature = "audio",
                        feature = "graphics",
                        feature = "input",
                        all(target_arch = "x86_64", feature = "kvm"),
                        feature = "net",
                        feature = "usb"
                    ))]
                    DeviceOpenAction::Session(file) => return install_open_file(file, flags),
                };
                let device = DeviceOpen::new(driver, flags & O_EXCL != 0)?;
                if flags & O_NOCTTY == 0 && flags & O_ACCMODE != O_WRONLY {
                    controlling_terminal = Some(file.location().clone());
                }
                Arc::new(File::new_device(file, flags, device)?)
            } else {
                let file = Arc::new(File::new(bind_opened_control(current, file, cred), flags)?);
                // Only seed effective NOATIME for an authorized opener. Open
                // admission is separate from changes to the live status flags.
                if flags & O_NOATIME != 0
                    && file.is_regular_file()
                    && check_noatime_owner(cred, file.inner().location().metadata()?.uid).is_ok()
                {
                    file.inner().set_flag(FileFlags::NOATIME, true);
                }
                match Memfd::from_open_file(file.clone()) {
                    Some(memfd) => memfd,
                    None => file,
                }
            }
        }
        OpenResult::Dir(dir) => Arc::new(Directory::from_admitted(dir, flags)?),
    };
    let fd = install_open_file(f, flags)?;
    // Linux reserves the descriptor before tty_open() makes the terminal the
    // caller's, so an open refused for want of one changes no session.
    if let Some(location) = controlling_terminal {
        tty::set_controlling_terminal_on_open(current, &location);
    }
    Ok(fd)
}

fn install_open_file(file: Arc<dyn FileLike>, flags: u32) -> StarryResult<i32> {
    if flags & O_NONBLOCK != 0 {
        file.set_nonblocking(true)?;
    }
    add_file_like(file, flags & O_CLOEXEC != 0)
}

/// Path-only reference to an anonymous object without a VFS dentry.
enum OpaquePath {
    Pipe(AnonymousPipePath),
    Namespace(Arc<NsFd>),
    Metadata { path: String, stat: Kstat },
}

impl OpaquePath {
    fn open(target: ProcTerminal, flags: u32) -> StarryResult<i32> {
        let cloexec = flags & O_CLOEXEC != 0;
        let path = match target {
            ProcTerminal::Namespace(ns) => Self::Namespace(ns),
            ProcTerminal::Descriptor(file) => {
                if file.downcast_ref::<Self>().is_some() {
                    return add_file_like(file, cloexec);
                }
                match file.downcast_arc::<NsFd>() {
                    Ok(ns) => Self::Namespace(ns),
                    Err(file) => {
                        if let Some(pipe) = file.downcast_ref::<Pipe>() {
                            Self::Pipe(pipe.anonymous_path())
                        } else {
                            // Do not keep the source open description alive, for
                            // example a socket whose peer expects EOF on close.
                            Self::Metadata {
                                path: file.path().into_owned(),
                                stat: file.stat()?,
                            }
                        }
                    }
                }
            }
        };
        add_file_like(Arc::new(path), cloexec)
    }

    fn reopen(&self, current: &crate::task::UserTaskRef, flags: u32) -> StarryResult<i32> {
        match self {
            Self::Pipe(pipe) => reopen_proc_pipe(current, pipe, flags),
            Self::Namespace(ns) => open_namespace(ns.clone(), flags),
            Self::Metadata { stat, .. } => unsupported_opaque_open(*stat),
        }
    }
}

impl axpoll::Readiness for OpaquePath {
    fn poll_ready(&self, _: &mut axpoll::Query<'_>) -> axpoll::IoEvents {
        axpoll::IoEvents::empty()
    }
}

impl FileLike for OpaquePath {
    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::BadFileDescriptor)
    }

    fn read(&self, _dst: &mut crate::file::IoDst) -> StarryResult<usize> {
        Err(StarryError::BadFileDescriptor)
    }

    fn write(&self, _src: &mut crate::file::IoSrc) -> StarryResult<usize> {
        Err(StarryError::BadFileDescriptor)
    }

    fn path(&self) -> Cow<'_, str> {
        match self {
            Self::Pipe(pipe) => pipe.path(),
            Self::Namespace(ns) => ns.path(),
            Self::Metadata { path, .. } => Cow::Borrowed(path),
        }
    }

    fn stat(&self) -> StarryResult<Kstat> {
        match self {
            Self::Pipe(pipe) => Ok(pipe.stat()),
            Self::Namespace(ns) => ns.stat(),
            Self::Metadata { stat, .. } => Ok(*stat),
        }
    }

    fn open_flags(&self) -> u32 {
        O_PATH
    }
}

fn open_proc_target(
    current: &crate::task::UserTaskRef,
    target: ProcTerminal,
    flags: u32,
) -> StarryResult<i32> {
    if flags & O_PATH != 0 {
        return OpaquePath::open(target, flags);
    }
    match target {
        ProcTerminal::Namespace(ns) => open_namespace(ns, flags),
        ProcTerminal::Descriptor(file) => match file.downcast_arc::<NsFd>() {
            Ok(ns) => open_namespace(ns, flags),
            Err(file) => {
                if let Some(pipe) = file.downcast_ref::<Pipe>() {
                    let path = pipe.anonymous_path();
                    drop(file);
                    reopen_proc_pipe(current, &path, flags)
                } else if let Some(path) = file.downcast_ref::<OpaquePath>() {
                    path.reopen(current, flags)
                } else {
                    unsupported_opaque_open(file.stat()?)
                }
            }
        },
    }
}

fn unsupported_opaque_open(stat: Kstat) -> StarryResult<i32> {
    Err(if stat.mode & S_IFMT == S_IFSOCK {
        StarryError::NoSuchDeviceOrAddress
    } else {
        StarryError::OperationNotSupported
    })
}

fn open_namespace(ns: Arc<NsFd>, flags: u32) -> StarryResult<i32> {
    if flags & O_ACCMODE != O_RDONLY || flags & O_TRUNC != 0 {
        return Err(StarryError::OperationNotPermitted);
    }
    add_file_like(ns, flags & O_CLOEXEC != 0)
}

fn check_noatime_owner(cred: &Cred, uid: u32) -> StarryResult<()> {
    if cred.fsuid != uid && !cred.has_cap_fowner() {
        Err(StarryError::OperationNotPermitted)
    } else {
        Ok(())
    }
}

fn check_proc_pipe_reopen_permissions(cred: &Cred, stat: &Kstat, flags: u32) -> StarryResult<()> {
    use axfs_ng_vfs::NodePermission as Perm;

    let mut required = match flags & O_ACCMODE {
        O_RDONLY => Perm::OTHER_READ,
        O_WRONLY => Perm::OTHER_WRITE,
        // Linux ACC_MODE(x) = "\004\002\006\006"[(x) & O_ACCMODE] checks
        // read+write DAC for both O_RDWR and invalid mode 3 before open
        // rejects mode 3 with EINVAL.
        _ => Perm::OTHER_READ | Perm::OTHER_WRITE,
    };
    if flags & O_TRUNC != 0 {
        required |= Perm::OTHER_WRITE;
    }
    cred.check_inode(
        stat.uid,
        stat.gid,
        Perm::from_bits_truncate(stat.mode as u16),
        false,
        required,
    )?;
    if flags & O_NOATIME != 0 {
        check_noatime_owner(cred, stat.uid)?;
    }
    Ok(())
}

fn reopen_proc_pipe(
    current: &crate::task::UserTaskRef,
    pipe: &AnonymousPipePath,
    flags: u32,
) -> StarryResult<i32> {
    let stat = pipe.stat();
    let cred = current.as_thread().cred();
    check_proc_pipe_reopen_permissions(&cred, &stat, flags)?;
    let reservation = crate::file::FileDescriptorReservation::new()?;
    let opened = Arc::new(pipe.reopen(flags)?);
    let fd = reservation.fd();
    reservation.install(FileDescriptor {
        inner: opened,
        cloexec: flags & O_CLOEXEC != 0,
    });
    Ok(fd)
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::AnyBitPattern)]
pub struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

const OPENAT2_VALID_RESOLVE: u64 = (RESOLVE_NO_XDEV
    | RESOLVE_NO_MAGICLINKS
    | RESOLVE_NO_SYMLINKS
    | RESOLVE_BENEATH
    | RESOLVE_IN_ROOT
    | RESOLVE_CACHED) as u64;

const OPENAT2_VALID_FLAGS: u64 = (O_ACCMODE
    | O_CREAT
    | O_EXCL
    | O_NOCTTY
    | O_TRUNC
    | O_APPEND
    | O_NONBLOCK
    | O_DSYNC
    | O_DIRECT
    | O_LARGEFILE
    | O_DIRECTORY
    | O_NOFOLLOW
    | O_NOATIME
    | O_CLOEXEC
    | O_SYNC
    | O_PATH
    | O_TMPFILE) as u64;

fn openat2_check_extra_bytes(
    current: &crate::task::UserTaskRef,
    how: *const OpenHow,
    size: usize,
) -> crate::StarryResult<()> {
    let base_size = size_of::<OpenHow>();
    if size <= base_size {
        return Ok(());
    }

    let extra = vm_load(
        current,
        unsafe { (how as *const u8).add(base_size) },
        size - base_size,
    )?;
    if extra.iter().any(|byte| *byte != 0) {
        return Err(StarryError::ArgumentListTooLong);
    }
    Ok(())
}

ax_tracepoint::define_event_trace!(
    sys_enter_openat,
    TP_kops(crate::tracepoint::KernelTraceAux),
    TP_system(syscalls),
    TP_PROTO(dfd: i32, path: *const u8, o_flags: u32, mode: u32),
    TP_STRUCT__entry {
        dfd: i32,
        o_flags: u32,
        path: u64,
        mode: u32,
    },
    TP_fast_assign {
        dfd: dfd,
        path: path as u64,
        o_flags: o_flags,
        mode: mode,
    },
    TP_ident(__entry),
    TP_printk({
        format!(
            "dfd: {}, path: {:#x}, o_flags: {:?}, mode: {:?}",
            __entry.dfd, __entry.path, __entry.o_flags, __entry.mode
        )
    })
);

/// Open or create a file.
/// fd: file descriptor
/// filename: file path to be opened or created
/// flags: open flags
/// mode: see man 7 inode
/// return new file descriptor if succeed, or return -1.
pub fn sys_openat(
    current: &crate::task::UserTaskRef,
    dirfd: c_int,
    path: *const c_char,
    flags: i32,
    mode: __kernel_mode_t,
) -> StarryResult<isize> {
    // call tp:trace_sys_enter_openat
    trace_sys_enter_openat(dirfd, path as _, flags as _, mode);

    let path = vm_load_path_string(current, path)?;
    open_path(current, dirfd, &path, flags, mode, ResolveFlags::empty())
}

fn open_path(
    current: &crate::task::UserTaskRef,
    dirfd: c_int,
    path: &str,
    flags: i32,
    mode: __kernel_mode_t,
    resolve: ResolveFlags,
) -> StarryResult<isize> {
    let thread = current.as_thread();
    let uflags = flags as u32;

    // Empty pathname → ENOENT. openat() does not accept AT_EMPTY_PATH.
    // Fixes bug-openat-empty-path-no-enoent.
    if path.is_empty() {
        return Err(StarryError::NotFound);
    }

    // O_CREAT|O_DIRECTORY is an invalid combination: open() cannot create
    // a directory. man: "EINVAL — flags contains an invalid value."
    // Fixes bug-open-creat-directory-einval.
    // Exception: O_PATH ignores O_CREAT, so still allow PATH|CREAT|DIRECTORY.
    if uflags & O_CREAT != 0 && uflags & O_DIRECTORY != 0 && uflags & O_PATH == 0 {
        return Err(StarryError::InvalidInput);
    }

    // O_TMPFILE requires O_RDWR or O_WRONLY. man: "EINVAL — O_TMPFILE was
    // specified in flags, but neither O_WRONLY nor O_RDWR was specified."
    // Fixes bug-open-tmpfile-no-einval.
    //
    // Exception: O_PATH ignores all flags except O_CLOEXEC/O_DIRECTORY/O_NOFOLLOW
    // (see flags_to_options PATH override below). On Linux, O_PATH|O_TMPFILE|RDONLY
    // is accepted as an O_PATH handle (TMPFILE/access bits ignored), not EINVAL.
    if uflags & O_TMPFILE == O_TMPFILE && uflags & 0b11 == O_RDONLY && uflags & O_PATH == 0 {
        return Err(StarryError::InvalidInput);
    }

    // Absolute path: man "If pathname is absolute, then dirfd is ignored."
    // the dirfd helper unconditionally calls Directory::from_fd(dirfd),
    // so invalid dirfd would EBADF before the abs-path shortcut applies.
    // Same pattern as resolve_at (PR #605) / sys_fchownat (PR #588).
    // Fixes bug-openat-abs-path-honors-invalid-dirfd.
    if path.starts_with('/') && resolve.contains(ResolveFlags::BENEATH) {
        return Err(StarryError::CrossesDevices);
    }
    let dirfd = if path.starts_with('/') && !resolve.contains(ResolveFlags::IN_ROOT) {
        AT_FDCWD
    } else {
        dirfd
    };

    let mode = mode & !thread.proc_data.umask();
    let cred = thread.cred();
    let options = flags_to_options(flags, mode, (cred.fsuid, cred.fsgid));
    let result = with_fs_snapshot(dirfd, |fs| {
        Ok(options.open_with_options_and_status(
            fs,
            path,
            cred.as_ref(),
            resolve,
            &mut StarryLinkResolver,
        )?)
    })?;
    let (fd, created_location) = match result {
        ControlFlow::Continue((opened, created)) => {
            let created_location = created.then(|| match &opened {
                OpenResult::File(file) => file.location().clone(),
                OpenResult::Dir(dir) => dir.location().clone(),
            });
            (add_to_fd(current, opened, uflags, &cred)?, created_location)
        }
        ControlFlow::Break(target) => (open_proc_target(current, target, uflags)?, None),
    };
    if let Some(location) = created_location {
        crate::file::inotify::notify_create_location(&location, false);
    }
    Ok(fd as isize)
}

pub fn sys_openat2(
    current: &crate::task::UserTaskRef,
    dirfd: c_int,
    path: *const c_char,
    how: *const OpenHow,
    size: usize,
) -> StarryResult<isize> {
    let base_size = size_of::<OpenHow>();
    if size < base_size {
        return Err(StarryError::InvalidInput);
    }
    if size > PAGE_SIZE_4K {
        return Err(StarryError::ArgumentListTooLong);
    }

    let how_value = how.vm_read(current)?;
    openat2_check_extra_bytes(current, how, size)?;

    if how_value.flags & !OPENAT2_VALID_FLAGS != 0 {
        return Err(StarryError::InvalidInput);
    }
    // Unlike openat, openat2 rejects flags incompatible with O_PATH instead
    // of silently discarding them, including when resolve is zero.
    if how_value.flags & O_PATH as u64 != 0
        && how_value.flags & !((O_PATH | O_CLOEXEC | O_DIRECTORY | O_NOFOLLOW) as u64) != 0
    {
        return Err(StarryError::InvalidInput);
    }
    if how_value.mode & !0o7777 != 0 {
        return Err(StarryError::InvalidInput);
    }
    if how_value.mode != 0 && how_value.flags & ((O_CREAT | O_TMPFILE) as u64) == 0 {
        return Err(StarryError::InvalidInput);
    }
    if how_value.resolve & !OPENAT2_VALID_RESOLVE != 0 {
        return Err(StarryError::InvalidInput);
    }
    if how_value.resolve & ((RESOLVE_BENEATH | RESOLVE_IN_ROOT) as u64)
        == (RESOLVE_BENEATH | RESOLVE_IN_ROOT) as u64
    {
        return Err(StarryError::InvalidInput);
    }
    if how_value.resolve & RESOLVE_CACHED as u64 != 0 {
        // The walker has no cache-only mode; never perform blocking lookup.
        return Err(StarryError::WouldBlock);
    }
    let resolve =
        ResolveFlags::from_bits(how_value.resolve as u8).ok_or(StarryError::InvalidInput)?;

    let flags: i32 = how_value
        .flags
        .try_into()
        .map_err(|_| StarryError::InvalidInput)?;
    let mode: __kernel_mode_t = how_value
        .mode
        .try_into()
        .map_err(|_| StarryError::InvalidInput)?;
    let path = vm_load_path_string(current, path)?;
    open_path(current, dirfd, &path, flags, mode, resolve)
}

/// Open a file by `filename` and insert it into the file descriptor table.
///
/// Return its index in the file table (`fd`). Return `EMFILE` if it already
/// has the maximum number of files open.
#[cfg(target_arch = "x86_64")]
pub fn sys_open(
    current: &crate::task::UserTaskRef,
    path: *const c_char,
    flags: i32,
    mode: __kernel_mode_t,
) -> crate::StarryResult<isize> {
    sys_openat(current, AT_FDCWD as _, path, flags, mode)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_creat(
    current: &crate::task::UserTaskRef,
    path: *const c_char,
    mode: __kernel_mode_t,
) -> crate::StarryResult<isize> {
    sys_openat(
        current,
        AT_FDCWD as _,
        path,
        (O_CREAT | O_WRONLY | O_TRUNC) as _,
        mode,
    )
}

pub fn sys_close(fd: c_int) -> StarryResult<isize> {
    debug!("sys_close <= {fd}");
    close_file_like(fd)?;
    Ok(0)
}

bitflags! {
    #[derive(Debug, Clone, Copy)]
    struct CloseRangeFlags: u32 {
        const UNSHARE = 1 << 1;
        const CLOEXEC = 1 << 2;
    }
}

pub fn sys_close_range(
    current: &crate::task::UserTaskRef,
    first: u32,
    last: u32,
    flags: u32,
) -> crate::StarryResult<isize> {
    if last < first {
        return Err(StarryError::InvalidInput);
    }
    let flags = CloseRangeFlags::from_bits(flags).ok_or(StarryError::InvalidInput)?;
    debug!("sys_close_range <= fds: [{first}, {last}], flags: {flags:?}");
    let first = first as usize;
    let last = last as usize;
    let cloexec = flags.contains(CloseRangeFlags::CLOEXEC);
    if flags.contains(CloseRangeFlags::UNSHARE) {
        // Only a table that is actually shared needs a private copy. Closing a
        // range may shrink that copy when the highest installed descriptor is
        // inside the range; marking CLOEXEC closes nothing, so every installed
        // descriptor is copied.
        let exclude = (!cloexec).then_some((first, last));
        if let Some(replacement) = prepare_private_file_table(exclude)? {
            // Apply the range to the unpublished private table first, so the
            // single scope replacement publishes an already-finished table and
            // the retired owner is released outside the scope mutation guard.
            let replacement_table = replacement.table();
            if cloexec {
                set_cloexec_range(&replacement_table, first, last);
            } else {
                close_installed_range(&replacement_table, first, last);
            }
            let retired = replace_current_file_table(current.as_thread(), replacement);
            if let Some(retired) = retired {
                // The retired owner goes through the shared retirement entry: it
                // only releases its own ownership while a sharer remains, and
                // completes the descriptor lifecycle when it was the last owner
                // of the table the replacement duplicated.
                retire_file_table_scope(retired);
            }
            return Ok(0);
        }
    }

    // A private table (or a caller without UNSHARE) closes the range in place.
    // Both operations detach under short table guards and run close callbacks
    // after unlocking, so no descriptor destructor runs under the raw lock.
    let current_fd_table = current_fd_table();
    if cloexec {
        set_cloexec_range(&current_fd_table, first, last);
    } else {
        close_installed_range(&current_fd_table, first, last);
    }

    Ok(0)
}

fn dup_fd(old_fd: c_int, cloexec: bool) -> StarryResult<isize> {
    let f = get_file_like(old_fd)?;
    let new_fd = add_file_like(f, cloexec)?;
    Ok(new_fd as _)
}

fn dup_fd_min(
    current: &crate::task::UserTaskRef,
    old_fd: c_int,
    min_fd: c_int,
    cloexec: bool,
) -> crate::StarryResult<isize> {
    if min_fd < 0 {
        return Err(StarryError::InvalidInput);
    }
    let f = get_file_like(old_fd)?;
    let rlimit = current
        .as_thread()
        .proc_data
        .rlimit_current(RLIMIT_NOFILE)
        .min(crate::task::NR_OPEN as u64);
    // Linux `f_dupfd()` distinguishes a start at or beyond RLIMIT_NOFILE
    // (EINVAL) from a full [start, limit) range (EMFILE).
    if min_fd as u64 >= rlimit {
        return Err(StarryError::InvalidInput);
    }
    let current_fd_table = crate::file::current_fd_table();
    let fd = insert_in_range(
        &current_fd_table,
        min_fd as usize,
        rlimit as usize,
        FileDescriptor { inner: f, cloexec },
    )?;
    Ok(fd as isize)
}

pub fn sys_dup(old_fd: c_int) -> StarryResult<isize> {
    debug!("sys_dup <= {old_fd}");
    dup_fd(old_fd, false)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_dup2(old_fd: c_int, new_fd: c_int) -> StarryResult<isize> {
    if old_fd == new_fd {
        get_file_like(new_fd)?;
        return Ok(new_fd as _);
    }
    sys_dup3(old_fd, new_fd, 0)
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Dup3Flags: c_int {
        const O_CLOEXEC = O_CLOEXEC as _; // Close on exec
    }
}

pub fn sys_dup3(old_fd: c_int, new_fd: c_int, flags: c_int) -> StarryResult<isize> {
    let flags = Dup3Flags::from_bits(flags).ok_or(StarryError::InvalidInput)?;
    debug!("sys_dup3 <= old_fd: {old_fd}, new_fd: {new_fd}, flags: {flags:?}");

    if old_fd == new_fd {
        return Err(StarryError::InvalidInput);
    }

    // Linux `ksys_dup3()` rejects a target at or above the soft
    // RLIMIT_NOFILE before installing the file, while `dup2(1, 1)` keeps
    // returning success through the equal-fd branch above.
    let max_nofile = crate::task::current_user_task()
        .as_thread()
        .proc_data
        .rlimit_current(RLIMIT_NOFILE);
    if new_fd < 0 || new_fd as u64 >= max_nofile {
        return Err(StarryError::BadFileDescriptor);
    }

    // The table-level operation prepares capacity outside the lock and then
    // validates the source, interprets the growth result and swaps the target
    // under one guard. A failed replacement leaves the target installation
    // untouched.
    let displaced = dup_at(
        &current_fd_table(),
        old_fd as usize,
        new_fd as usize,
        flags.contains(Dup3Flags::O_CLOEXEC),
    )?;
    // `release_locks_on_close()` walks all fd tables via
    // `fd_tables_contain_file()` (acquiring `FD_TABLE`), so it must run AFTER
    // the write lock is released — otherwise every dup2()/dup3() that replaces
    // an open fd self-deadlocks (shell pipeline redirection, etc.).
    // The displaced slot also carries its `/proc` installation identity out of
    // the table lock, so both are released here.
    if let Some(displaced) = displaced.into_descriptor() {
        crate::file::release_locks_on_close(displaced);
    }

    Ok(new_fd as _)
}

pub fn sys_fcntl(
    current: &crate::task::UserTaskRef,
    fd: c_int,
    cmd: c_int,
    arg: usize,
) -> crate::StarryResult<isize> {
    debug!("sys_fcntl <= fd: {fd} cmd: {cmd} arg: {arg}");

    if let Some(r) = super::lock::dispatch_fcntl(current, fd, cmd, arg) {
        return r;
    }

    match cmd as u32 {
        F_DUPFD => dup_fd_min(current, fd, arg as _, false),
        F_DUPFD_CLOEXEC => dup_fd_min(current, fd, arg as _, true),
        F_SETFL => {
            let f = get_file_like(fd)?;
            let flags = arg as u32;
            // linux-raw-sys exposes the O_ASYNC file status bit as FASYNC.
            let async_mode = flags & FASYNC != 0;
            let async_mode_changed = async_mode != f.async_mode();
            loop {
                let status = f.mutable_status_flags();
                if flags & O_NOATIME != 0 && status.is_some_and(|old| old & O_NOATIME == 0) {
                    check_noatime_owner(&current.as_thread().cred(), f.stat()?.uid)?;
                }
                if async_mode_changed && !f.supports_async_mode() {
                    return Err(StarryError::NotATty);
                }
                // A concurrent clear can turn retention into a new enable.
                if let Some(old) = status
                    && !f.try_set_status_flags(flags, old & O_NOATIME != 0)?
                {
                    continue;
                }
                f.set_nonblocking(flags & O_NONBLOCK != 0)?;
                if status.is_none() {
                    f.set_append(flags & O_APPEND != 0)?;
                }
                break;
            }
            if async_mode_changed {
                f.set_async_mode(async_mode)?;
            }
            Ok(0)
        }
        F_GETFL => {
            let f = get_file_like(fd)?;

            let mut ret = f.mutable_status_flags().unwrap_or_else(|| {
                let flags = f.open_flags() & !O_APPEND;
                if f.append() { flags | O_APPEND } else { flags }
            });
            if f.nonblocking() {
                ret |= O_NONBLOCK;
            }
            if f.async_mode() {
                // linux-raw-sys exposes the O_ASYNC file status bit as FASYNC.
                ret |= FASYNC;
            }

            Ok(ret as _)
        }
        F_GETFD => {
            let cloexec = crate::file::current_fd_table()
                .read()
                .get(fd as _)
                .ok_or(StarryError::BadFileDescriptor)?
                .cloexec;
            Ok(if cloexec { FD_CLOEXEC as _ } else { 0 })
        }
        F_SETFD => {
            let cloexec = arg & FD_CLOEXEC as usize != 0;
            crate::file::current_fd_table()
                .write()
                .set_cloexec(fd as _, cloexec)?;
            Ok(0)
        }
        F_SETOWN => {
            let f = get_file_like(fd)?;
            f.set_owner(arg as i32)?;
            Ok(0)
        }
        F_GETOWN => {
            let f = get_file_like(fd)?;
            Ok(f.owner()? as _)
        }
        F_GETPIPE_SZ => {
            let pipe = Pipe::from_fd(fd)?;
            Ok(pipe.capacity() as _)
        }
        F_SETPIPE_SZ => {
            let pipe = Pipe::from_fd(fd)?;
            set_pipe_size(&pipe, arg)
        }
        F_GET_SEALS => {
            let memfd = Memfd::from_fd(fd)?;
            Ok(memfd.get_seals() as _)
        }
        F_ADD_SEALS => {
            let memfd = Memfd::from_fd(fd)?;
            memfd.add_seals(arg as u32)?;
            Ok(0)
        }
        // F_GET_RW_HINT (1035), F_SET_RW_HINT (1036), F_GET_FILE_RW_HINT (1037),
        // F_SET_FILE_RW_HINT (1038) — Linux 4.13+ I/O priority hints. They are
        // advisory and we keep no per-file/inode hint state, but the ABI is not a
        // bare no-op: the `arg` is a user `u64 *`. GET must write the current hint
        // back (so callers read a defined value, and a bad/NULL pointer faults);
        // SET must read the requested hint and reject unknown values with EINVAL.
        // RocksDB/BookKeeper/Pulsar use these for WAL/SST files.
        1035 | 1037 => {
            // No stored hint → report the implicit default RWH_WRITE_LIFE_NOT_SET.
            (arg as *mut u64).vm_write(current, 0u64)?;
            Ok(0)
        }
        1036 | 1038 => {
            let hint = (arg as *const u64).vm_read(current)?;
            // Valid hints are RWH_WRITE_LIFE_NOT_SET..=RWH_WRITE_LIFE_EXTREME (0..=5).
            if hint > 5 {
                return Err(StarryError::InvalidInput);
            }
            Ok(0)
        }
        // Advisory fcntl commands with no per-fd state in Starry, reported as
        // no-op success to match common Linux feature-detection usage:
        // F_SETSIG (10) / F_GETSIG (11) / F_SETOWN_EX (15) / F_GETOWN_EX (16).
        // (F_GETLK=5 / F_SETLK=6 are POSIX file locks already handled earlier by
        // `dispatch_fcntl`, and F_GETOWN=8 / F_SETOWN=9 are handled above — none
        // of those reach this arm.)
        10 | 11 | 15 | 16 => Ok(0),
        _ => {
            warn!("unsupported fcntl parameters: cmd: {cmd}");
            Err(StarryError::InvalidInput)
        }
    }
}

fn set_pipe_size(pipe: &Pipe, size: usize) -> StarryResult<isize> {
    pipe.resize(size)?;
    Ok(pipe.capacity() as _)
}

pub fn sys_flock(
    current: &crate::task::UserTaskRef,
    fd: c_int,
    operation: c_int,
) -> crate::StarryResult<isize> {
    debug!("flock <= fd: {fd}, operation: {operation}");
    super::lock::flock_op(current, fd, operation)
}

#[cfg(all(test, axtest))]
fn fcntl_setpipe_size_returns_capacity_for_test() -> bool {
    let (read_end, _write_end) = Pipe::new();
    matches!(set_pipe_size(&read_end, 4097), Ok(8192))
}

#[cfg(all(test, axtest))]
fn pipe_size_rounding_and_rejection_rules_hold_for_test() -> bool {
    // Sub-page sizes round up to one page (4096).
    let (read_end, _write_end) = Pipe::new();
    matches!(set_pipe_size(&read_end, 1), Ok(4096))
        // Power-of-two page multiples stay unchanged.
        && matches!(set_pipe_size(&read_end, 8192), Ok(8192))
        // Non-power-of-two sizes round up to the next power of two.
        && matches!(set_pipe_size(&read_end, 4097), Ok(8192))
        // Sizes at exactly RING_BUFFER_MAX_SIZE (1 MiB) succeed.
        && matches!(
            set_pipe_size(&read_end, 1024 * 1024),
            Ok(capacity) if capacity == 1024 * 1024
        )
        // Sizes above RING_BUFFER_MAX_SIZE are rejected.
        && set_pipe_size(&read_end, 1024 * 1024 + 1).is_err()
        // Zero rounds up to a single page.
        && matches!(set_pipe_size(&read_end, 0), Ok(4096))
}

#[cfg(all(test, axtest))]
mod tests {
    use linux_raw_sys::general::{
        CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, CAP_FOWNER, O_ACCMODE, O_NOATIME, O_RDONLY, O_TRUNC,
    };
    use syscalls::Errno;

    use super::{Pipe, check_proc_pipe_reopen_permissions};
    use crate::task::Cred;

    fn unprivileged_cred(uid: u32, gid: u32, caps: u64) -> Cred {
        let mut cred = Cred::root();
        cred.uid = uid;
        cred.gid = gid;
        cred.euid = uid;
        cred.egid = gid;
        cred.suid = uid;
        cred.sgid = gid;
        cred.fsuid = uid;
        cred.fsgid = gid;
        cred.cap_permitted = caps;
        cred.cap_effective = caps;
        cred
    }

    #[cfg(axtest)]
    #[axtest::axtest]
    fn fcntl_setpipe_size_returns_capacity() {
        assert!(super::fcntl_setpipe_size_returns_capacity_for_test());
    }

    #[cfg(axtest)]
    #[axtest::axtest]
    fn pipe_size_rounding_and_rejection_rules_hold() {
        assert!(super::pipe_size_rounding_and_rejection_rules_hold_for_test());
    }

    #[cfg(axtest)]
    #[axtest::axtest]
    fn proc_pipe_reopen_permission_checks_match_linux() {
        let (read_end, _write_end) =
            Pipe::new_owned((1234, 1235)).expect("test pipe allocation failed");
        let path = read_end.anonymous_path();
        let stat = path.stat();

        let owner = unprivileged_cred(1234, 1235, 0);
        let non_owner = unprivileged_cred(65534, 65534, 0);
        let read_search_only = unprivileged_cred(65534, 65534, 1u64 << CAP_DAC_READ_SEARCH);
        let dac_override_only = unprivileged_cred(65534, 65534, 1u64 << CAP_DAC_OVERRIDE);
        let dac_and_fowner = unprivileged_cred(
            65534,
            65534,
            (1u64 << CAP_DAC_OVERRIDE) | (1u64 << CAP_FOWNER),
        );

        // O_TRUNC adds MAY_WRITE, so CAP_DAC_READ_SEARCH alone is insufficient.
        assert!(check_proc_pipe_reopen_permissions(&read_search_only, &stat, O_RDONLY).is_ok());
        assert_eq!(
            check_proc_pipe_reopen_permissions(&read_search_only, &stat, O_RDONLY | O_TRUNC)
                .unwrap_err()
                .linux_errno(),
            Errno::EACCES
        );
        assert!(check_proc_pipe_reopen_permissions(&owner, &stat, O_RDONLY | O_TRUNC).is_ok());

        // Access mode 3 (O_ACCMODE) checks read+write DAC before open rejects it with EINVAL.
        assert_eq!(
            check_proc_pipe_reopen_permissions(&non_owner, &stat, O_ACCMODE)
                .unwrap_err()
                .linux_errno(),
            Errno::EACCES
        );
        assert_eq!(
            check_proc_pipe_reopen_permissions(&read_search_only, &stat, O_ACCMODE)
                .unwrap_err()
                .linux_errno(),
            Errno::EACCES
        );
        assert!(check_proc_pipe_reopen_permissions(&owner, &stat, O_ACCMODE).is_ok());
        assert_eq!(
            path.reopen(O_ACCMODE).err().map(|e| e.linux_errno()),
            Some(Errno::EINVAL)
        );

        // O_NOATIME requires ownership or CAP_FOWNER even when DAC passes.
        assert_eq!(
            check_proc_pipe_reopen_permissions(&dac_override_only, &stat, O_RDONLY | O_NOATIME)
                .unwrap_err()
                .linux_errno(),
            Errno::EPERM
        );
        assert!(
            check_proc_pipe_reopen_permissions(&dac_and_fowner, &stat, O_RDONLY | O_NOATIME)
                .is_ok()
        );
        assert!(check_proc_pipe_reopen_permissions(&owner, &stat, O_RDONLY | O_NOATIME).is_ok());
    }
}
