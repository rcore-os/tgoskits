use alloc::{format, sync::Arc};
use core::{
    ffi::{c_char, c_int},
    mem::size_of,
    ops::ControlFlow,
};

use ax_fs_ng::vfs::{OpenOptions, OpenResult};
use ax_memory_addr::PAGE_SIZE_4K;
use axfs_ng_vfs::{Location, NodeType, VfsError};
use bitflags::bitflags;
use linux_raw_sys::general::*;

use super::PosixCredPolicy;
use crate::{
    StarryError, StarryResult,
    device::{DeviceOpen, DeviceOpenAction, driver_at},
    file::{
        Directory, FD_TABLE, File, FileLike, MountTableFile, MountTableSource,
        NsFd, Pipe, add_file_like, close_file_like, get_file_like, memfd::Memfd, with_fs_snapshot,
    },
    mm::{VmMutPtr, VmPtr, vm_load, vm_load_path_string},
    pseudofs::{dev::tty, proc::ProcFdLink},
    sync::RawSpinRwLock,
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
        options.truncate(true);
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
) -> StarryResult<i32> {
    let mut controlling_terminal = None;
    let f: Arc<dyn FileLike> = match result {
        OpenResult::File(file) => {
            let namespace = file.location().user_data().get::<NsFd>();
            if let Some(namespace) = namespace {
                return add_file_like(namespace, flags & O_CLOEXEC != 0);
            }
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
                    DeviceOpenAction::Session(file) => return install_open_file(file, flags),
                };
                let device = DeviceOpen::new(driver, flags & O_EXCL != 0)?;
                if flags & O_NOCTTY == 0 && flags & O_ACCMODE != O_WRONLY {
                    controlling_terminal = Some(file.location().clone());
                }
                Arc::new(File::new_device(file, flags, device)?)
            } else {
                Arc::new(File::new(file, flags)?)
            }
        }
        OpenResult::Dir(dir) => Arc::new(Directory::new(dir, flags)?),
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

enum ProcOpen {
    Location(Location),
    Pipe(Arc<dyn FileLike>),
}

fn proc_fd_target(
    current: &crate::task::UserTaskRef,
    location: &Location,
) -> axfs_ng_vfs::VfsResult<Option<ProcOpen>> {
    let source = location.user_data().get::<ProcFdLink>();
    let Some(source) = source else {
        return Ok(None);
    };
    let Some(file) = source.file_in_process(current)? else {
        return Ok(None);
    };
    if let Some(pipe) = file.downcast_ref::<Pipe>() {
        return Ok(Some(match pipe.named_file() {
            Some(named) => ProcOpen::Location(named.inner().location().clone()),
            None => ProcOpen::Pipe(file),
        }));
    }
    if let Some(dir) = file.downcast_ref::<Directory>() {
        return Ok(Some(ProcOpen::Location(dir.inner().clone())));
    }
    let target = file
        .downcast_ref::<File>()
        .map(|file| file.inner().location());
    Ok(target
        .filter(|location| location.node_type() == NodeType::RegularFile)
        .map(|location| ProcOpen::Location(location.clone())))
}

fn reopen_proc_pipe(file: &dyn FileLike, flags: u32) -> StarryResult<i32> {
    let pipe = file.downcast_ref::<Pipe>().ok_or(StarryError::BadState)?;
    if flags & O_DIRECTORY != 0 {
        return Err(StarryError::NotADirectory);
    }
    if flags & O_PATH != 0 {
        return Err(StarryError::OperationNotSupported);
    }
    let expected = if pipe.is_read() { O_RDONLY } else { O_WRONLY };
    if flags & O_ACCMODE != expected {
        return Err(StarryError::PermissionDenied);
    }
    let opened = Arc::new(pipe.reopen(flags & O_NONBLOCK != 0));
    add_file_like(opened, flags & O_CLOEXEC != 0)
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

    let curr = current;
    let thread = curr.as_thread();
    let path = vm_load_path_string(current, path)?;
    debug!("sys_openat <= {dirfd} {path:?} {flags:#o} {mode:#o}");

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
    let dirfd = if path.starts_with('/') {
        AT_FDCWD as _
    } else {
        dirfd
    };

    let mode = mode & !thread.proc_data.umask();

    let cred = thread.cred();
    let mutation_cred = PosixCredPolicy(&cred);
    let options = flags_to_options(flags, mode, (cred.fsuid, cred.fsgid));
    let should_notify_create = uflags & O_CREAT != 0
        && uflags & O_PATH == 0
        && with_fs_snapshot(dirfd, |fs| match fs.resolve_no_follow(&path) {
            Ok(_) => Ok(false),
            Err(VfsError::NotFound) => Ok(true),
            Err(err) => Err(err.into()),
        })?;

    let result = with_fs_snapshot(dirfd, |fs| {
        Ok(
            options.open_with_link_resolver(fs, &path, &mutation_cred, |location| {
                proc_fd_target(current, location)
            })?,
        )
    })?;
    let fd = match result {
        ControlFlow::Continue(opened) => add_to_fd(current, opened, uflags)?,
        ControlFlow::Break(ProcOpen::Location(location)) => {
            let opened = options.open_loc_with_credentials(location, &mutation_cred)?;
            add_to_fd(current, opened, uflags)?
        }
        ControlFlow::Break(ProcOpen::Pipe(pipe)) => reopen_proc_pipe(pipe.as_ref(), uflags)?,
    };
    if should_notify_create {
        let file = get_file_like(fd)?;
        crate::file::inotify::notify_create_path(file.path().as_ref(), false);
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
    const NIX_RESTORE_RESOLVE: u64 = (RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS) as u64;
    if how_value.resolve != 0 && how_value.resolve != NIX_RESTORE_RESOLVE {
        return Err(StarryError::OperationNotSupported);
    }

    let flags: i32 = how_value
        .flags
        .try_into()
        .map_err(|_| StarryError::InvalidInput)?;
    let mode: __kernel_mode_t = how_value
        .mode
        .try_into()
        .map_err(|_| StarryError::InvalidInput)?;
    let uflags = flags as u32;

    if uflags & O_CREAT != 0 && uflags & O_DIRECTORY != 0 && uflags & O_PATH == 0 {
        return Err(StarryError::InvalidInput);
    }
    if uflags & O_TMPFILE == O_TMPFILE && uflags & 0b11 == O_RDONLY && uflags & O_PATH == 0 {
        return Err(StarryError::InvalidInput);
    }

    if how_value.resolve == 0 {
        return sys_openat(current, dirfd, path, flags, mode);
    }

    let path = vm_load_path_string(current, path)?;
    if path.is_empty() {
        return Err(StarryError::NotFound);
    }
    if path.starts_with('/') {
        return Err(StarryError::CrossesDevices);
    }

    let curr = current;
    let thread = curr.as_thread();
    let mode = mode & !thread.proc_data.umask();
    let cred = thread.cred();
    let mutation_cred = PosixCredPolicy(&cred);
    let mut options = flags_to_options(flags, mode, (cred.fsuid, cred.fsgid));
    let result = with_fs_snapshot(dirfd, |fs| {
        let path_ref = axfs_ng_vfs::path::Path::new(&path);
        let must_be_dir = path_ref.has_trailing_slash();
        let (parent, name) = fs
            .resolve_parent_beneath_no_symlinks_checked(path.as_ref(), |directory| {
                fs.check_search_path(directory, fs.permission_boundary(), &mutation_cred)
            })?;
        options.no_follow(true);
        match parent.lookup_no_follow(name.as_ref()) {
            Ok(location) => {
                if uflags & (O_CREAT | O_EXCL | O_PATH) == (O_CREAT | O_EXCL) {
                    return Err(StarryError::AlreadyExists);
                }
                if location.node_type() == NodeType::Symlink
                    && (must_be_dir || uflags & (O_PATH | O_NOFOLLOW) != (O_PATH | O_NOFOLLOW))
                {
                    return Err(StarryError::FilesystemLoop);
                }
                if must_be_dir {
                    location.check_is_dir()?;
                }
                return Ok(options.open_loc_with_credentials(location, &mutation_cred)?);
            }
            Err(VfsError::NotFound) if !must_be_dir => {}
            Err(error) => return Err(error.into()),
        }
        let fs = fs.with_current_dir(parent)?;
        Ok(options.open_with_credentials(&fs, name.as_ref(), &mutation_cred)?)
    })?;
    add_to_fd(current, result, flags as u32).map(|fd| fd as isize)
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
    let cloexec = flags.contains(CloseRangeFlags::CLOEXEC);
    let end = last as usize;
    if flags.contains(CloseRangeFlags::UNSHARE)
        && let Some(shared) = crate::file::current_shared_fd_table()
    {
        // Only copy the table when it is actually shared. For close mode
        // (without CLOSE_RANGE_CLOEXEC), punch out `[first, last]` during the
        // copy so descriptors being closed do not inflate the new table.
        let exclude = (!cloexec).then_some((first as usize, end));
        let new_files = Arc::new(RawSpinRwLock::new(
            crate::file::clone_file_table_excluding(&shared, exclude)?,
        ));
        let retired = current.as_thread().with_current_scope_mut(|scope| {
            FD_TABLE
                .scope_mut(scope)
                .replace(crate::file::new_file_table_scope(new_files))
        });
        drop(shared);
        // Releasing the last task owner of the old table closes its descriptors.
        if let Some(retired) = retired {
            crate::file::release_file_table_scope(retired);
        }
        if !cloexec {
            return Ok(0);
        }
    }

    let current_fd_table = crate::file::current_fd_table();
    if cloexec {
        let mut fd_table = current_fd_table.write();
        let mut cursor = first as usize;
        while let Some(fd) = fd_table.next_installed_in_range(cursor, end) {
            let _ = fd_table.set_cloexec(fd, true);
            cursor = fd + 1;
            if cursor > end {
                break;
            }
        }
    } else {
        // Detach one descriptor at a time under the table lock and run
        // `release_locks_on_close` outside it so no temporary Vec allocation
        // or lock self-deadlock occurs under the write guard.
        let mut cursor = first as usize;
        loop {
            let closing = {
                let mut fd_table = current_fd_table.write();
                let Some(fd) = fd_table.next_installed_in_range(cursor, end) else {
                    break;
                };
                cursor = fd + 1;
                fd_table.remove(fd)
            };
            if let Some(f) = closing {
                crate::file::release_locks_on_close(f);
            }
            if cursor > end {
                break;
            }
        }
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
    let max_nofile = current.as_thread().proc_data.rlimit_current(RLIMIT_NOFILE);
    // Linux `f_dupfd()` distinguishes a start at or beyond RLIMIT_NOFILE
    // (EINVAL) from a full [start, limit) range (EMFILE).
    if min_fd as u64 >= max_nofile {
        return Err(StarryError::InvalidInput);
    }
    let new_fd = crate::file::add_file_like_from(f, min_fd as usize, max_nofile, cloexec)?;
    Ok(new_fd as isize)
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
    if new_fd < 0 || new_fd as u64 >= max_nofile || new_fd as usize >= crate::task::NR_OPEN {
        return Err(StarryError::BadFileDescriptor);
    }

    let current_fd_table = crate::file::current_fd_table();
    // Validate `old_fd` before expanding the table so an invalid source cannot
    // trigger a large backing-store allocation for a high `new_fd`.
    if current_fd_table.read().get(old_fd as _).is_none() {
        return Err(StarryError::BadFileDescriptor);
    }
    crate::file::ensure_fd_capacity(&current_fd_table, new_fd as usize)?;

    let mut fd_table = current_fd_table.write();
    if fd_table.get(old_fd as _).is_none() {
        return Err(StarryError::BadFileDescriptor);
    }
    // Linux returns EBUSY when dup2/dup3 races an fd allocation that has
    // reserved this number but has not installed its file yet.
    if fd_table.is_reserved(new_fd as _) {
        return Err(StarryError::ResourceBusy);
    }
    let mut f = fd_table
        .get(old_fd as _)
        .cloned()
        .ok_or(StarryError::BadFileDescriptor)?;
    f.cloexec = flags.contains(Dup3Flags::O_CLOEXEC);

    let prev = fd_table.remove(new_fd as _);
    fd_table
        .add_at(new_fd as _, f)
        .map_err(|_| StarryError::BadFileDescriptor)?;
    drop(fd_table);
    // `release_locks_on_close()` walks all fd tables via
    // `fd_tables_contain_file()` (acquiring `FD_TABLE`), so it must run AFTER
    // the write lock is released — otherwise every dup2()/dup3() that replaces
    // an open fd self-deadlocks (shell pipeline redirection, etc.).
    if let Some(prev) = prev {
        crate::file::release_locks_on_close(prev);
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
            // linux-raw-sys exposes the O_ASYNC file status bit as FASYNC.
            let async_mode = arg & (FASYNC as usize) != 0;
            let async_mode_changed = async_mode != f.async_mode();
            if async_mode_changed && !f.supports_async_mode() {
                return Err(StarryError::NotATty);
            }
            f.set_nonblocking(arg & (O_NONBLOCK as usize) > 0)?;
            f.set_append(arg & (O_APPEND as usize) > 0)?;
            if async_mode_changed {
                f.set_async_mode(async_mode)?;
            }
            Ok(0)
        }
        F_GETFL => {
            let f = get_file_like(fd)?;

            let mut ret = f.open_flags() & !O_APPEND;
            if f.nonblocking() {
                ret |= O_NONBLOCK;
            }
            if f.append() {
                ret |= O_APPEND;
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
        // Advisory fcntl commands with no per-fd state in StarryOS, reported as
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
}
