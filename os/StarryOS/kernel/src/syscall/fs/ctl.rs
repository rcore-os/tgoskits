use alloc::{
    ffi::CString,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::{
    ffi::{c_char, c_int},
    mem::{offset_of, size_of},
    time::Duration,
};

use ax_fs_ng::vfs::{FsContext, current_fs_context, sync_all_cached_files};
use ax_runtime::hal::time::wall_time;
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DeviceId, DirectoryCursor, FileExtentTarget, MetadataUpdate, NodePermission, NodeType,
    RenameOptions, VfsError, path::Path,
};
use linux_raw_sys::{
    general::*,
    ioctl::{FIOASYNC, FIONBIO, FS_IOC_FIEMAP},
};

use super::PosixCredPolicy;
use crate::{
    Errno, StarryError, StarryResult,
    file::{
        Directory, File, FileLike, InodeKey, current_fd_table, fd_is_path, get_file_like,
        inotify::{ReplacedTarget, RenameEvent},
        resolve_at, resolve_at_with_boundary_checked, with_fs,
    },
    mm::{VmMutPtr, VmPtr, vm_load_path_string, vm_load_string, vm_write_slice},
    task::UserTaskRef,
    time::TimeValueLike,
};

/// `FIOCLEX` / `FIONCLEX`: set / clear the close-on-exec flag on a file descriptor
/// via `ioctl` (the ioctl spelling of `fcntl(fd, F_SETFD, ...)`). libc/musl and CPython
/// use these on freshly-opened fds; Linux implements them generically for any fd.
pub const FIOCLEX: u32 = 0x5451;
pub const FIONCLEX: u32 = 0x5450;

// These values are architecture-independent Linux FIEMAP UAPI flags. Keep
// them at the syscall boundary because linux-raw-sys does not generate the
// fiemap.h constants for every architecture (including LoongArch64).
const FIEMAP_FLAG_SYNC: u32 = 0x0000_0001;
const FIEMAP_FLAG_XATTR: u32 = 0x0000_0002;
const FIEMAP_FLAG_CACHE: u32 = 0x0000_0004;
const FIEMAP_FLAGS_COMPAT: u32 = FIEMAP_FLAG_SYNC | FIEMAP_FLAG_XATTR;
const FIEMAP_EXTENT_LAST: u32 = 0x0000_0001;
const FIEMAP_EXTENT_NOT_ALIGNED: u32 = 0x0000_0100;
const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x0000_0200;
const FIEMAP_EXTENT_UNWRITTEN: u32 = 0x0000_0800;
const FIEMAP_EXTENT_MERGED: u32 = 0x0000_1000;

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::AnyBitPattern, bytemuck::NoUninit)]
struct FiemapHeader {
    start: u64,
    length: u64,
    flags: u32,
    mapped_extents: u32,
    extent_count: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::NoUninit)]
struct FiemapExtent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

const _: () = {
    assert!(size_of::<FiemapHeader>() == 32);
    assert!(size_of::<FiemapExtent>() == 56);
    assert!(offset_of!(FiemapExtent, flags) == 40);
};

fn join_child_path(dir_path: &str, name: &str) -> String {
    if dir_path == "/" {
        alloc::format!("/{name}")
    } else {
        alloc::format!("{dir_path}/{name}")
    }
}

/// The ioctl() system call manipulates the underlying device parameters
/// of special files.
pub fn sys_ioctl(current: &UserTaskRef, fd: i32, cmd: u32, arg: usize) -> StarryResult<isize> {
    debug!("sys_ioctl <= fd: {fd}, cmd: {cmd}, arg: {arg}");
    let f = get_file_like(fd)?;
    if cmd == FIONBIO {
        let val: i32 = (arg as *const i32).vm_read(current)?;
        f.set_nonblocking(val != 0)?;
        return Ok(0);
    }
    if cmd == FIOASYNC {
        let val: i32 = (arg as *const i32).vm_read(current)?;
        f.set_async_mode(val != 0)?;
        return Ok(0);
    }
    if cmd == FS_IOC_FIEMAP {
        return ioctl_fiemap(current, fd, arg).map(|()| 0);
    }
    // FIOCLEX/FIONCLEX are fd-table operations (close-on-exec), not device commands —
    // handle them here so any fd (not just ttys) accepts them, as Linux does. Without
    // this, curses/CPython (glances) hit "Unsupported ioctl command".
    if cmd == FIOCLEX || cmd == FIONCLEX {
        current_fd_table()
            .write()
            .set_cloexec(fd as _, cmd == FIOCLEX)?;
        return Ok(0);
    }
    f.ioctl(current, cmd, arg)
        .map(|result| result as isize)
        .inspect_err(|err| {
            if matches!(err, StarryError::NotATty) {
                // `NotATty` is a legitimate negative answer to the isatty/termios/winsize/
                // console probes (TCGETS, KDGKBTYPE, TIOCGPGRP, ...) that libc, ncurses and
                // CPython fire at every fd — not an unimplemented command. Log at debug
                // only: a warn per probe spams the serial console and visibly corrupts
                // full-screen TUIs (htop/glances) drawing on that same console.
                debug!("ioctl {cmd} on non-tty fd {fd} -> ENOTTY (probe)");
            }
        })
}

fn ioctl_fiemap(current: &UserTaskRef, fd: i32, arg: usize) -> StarryResult<()> {
    let (file, directory) = match crate::file::File::from_fd(fd) {
        Ok(file) => (Some(file), None),
        Err(StarryError::IsADirectory) => (None, Some(Directory::from_fd(fd)?)),
        Err(StarryError::InvalidInput) => return Err(StarryError::OperationNotSupported),
        Err(error) => return Err(error),
    };
    let header_ptr = arg as *mut FiemapHeader;
    let mut header = header_ptr.vm_read(current)?;
    if header.extent_count > u32::MAX / size_of::<FiemapExtent>() as u32 {
        return Err(StarryError::InvalidInput);
    }

    // ext4 consumes CACHE before generic compatibility checking. rsext4 has no
    // separate extent-status cache; this query warms its checked metadata cache.
    header.flags &= !FIEMAP_FLAG_CACHE;
    let incompatible = header.flags & !(FIEMAP_FLAGS_COMPAT | FIEMAP_FLAG_SYNC);
    let mut result: StarryResult<_> = if incompatible != 0 {
        header.flags = incompatible;
        Err(StarryError::from(Errno::EBADR))
    } else {
        (|| -> StarryResult<_> {
            if header.flags & FIEMAP_FLAG_SYNC != 0 {
                if let Some(file) = &file {
                    file.inner().sync(false)?;
                } else if let Some(directory) = &directory {
                    directory.inner().sync(false)?;
                }
            }
            let target = if header.flags & FIEMAP_FLAG_XATTR != 0 {
                header.flags &= !FIEMAP_FLAG_XATTR;
                FileExtentTarget::ExtendedAttributes
            } else {
                FileExtentTarget::Data
            };
            let mappings = if let Some(file) = &file {
                file.inner().map_extents(
                    header.start,
                    header.length,
                    target,
                    header.extent_count as usize,
                )?
            } else {
                directory
                    .as_ref()
                    .ok_or(StarryError::OperationNotSupported)?
                    .inner()
                    .entry()
                    .as_dir()?
                    .inner()
                    .map_extents(
                        header.start,
                        header.length,
                        target,
                        header.extent_count as usize,
                    )?
            };
            Ok(mappings)
        })()
    };

    let mut copied = 0u32;
    if let Ok(mappings) = &result {
        if header.extent_count == 0 {
            copied = u32::try_from(mappings.mapped_extents)
                .map_err(|_| StarryError::from(Errno::EOVERFLOW))?;
        } else {
            let extent_address = arg
                .checked_add(size_of::<FiemapHeader>())
                .ok_or(StarryError::BadAddress)?;
            for (index, mapping) in mappings.extents.iter().enumerate() {
                let mut flags = 0;
                if mapping.state == axfs_ng_vfs::FileExtentState::Unwritten {
                    flags |= FIEMAP_EXTENT_UNWRITTEN;
                }
                if mapping.state == axfs_ng_vfs::FileExtentState::Inline {
                    flags |= FIEMAP_EXTENT_DATA_INLINE | FIEMAP_EXTENT_NOT_ALIGNED;
                }
                if mapping.merged {
                    flags |= FIEMAP_EXTENT_MERGED;
                }
                if mappings.complete && index + 1 == mappings.extents.len() {
                    flags |= FIEMAP_EXTENT_LAST;
                }
                let extent = FiemapExtent {
                    logical: mapping.logical_start,
                    physical: mapping.physical_start,
                    length: mapping.length,
                    flags,
                    ..Default::default()
                };
                let byte_offset = index
                    .checked_mul(size_of::<FiemapExtent>())
                    .and_then(|offset| extent_address.checked_add(offset))
                    .ok_or(StarryError::BadAddress)?;
                if let Err(error) = (byte_offset as *mut FiemapExtent).vm_write(current, extent) {
                    result = Err(error.into());
                    break;
                }
                copied += 1;
            }
        }
    }
    header.mapped_extents = copied;
    header_ptr.vm_write(current, header)?;
    result.map(|_| ())
}

#[ddebug::named]
pub fn sys_chdir(current: &UserTaskRef, path: *const c_char) -> StarryResult<isize> {
    let path = vm_load_path_string(current, path)?;
    debug_fn!("sys_chdir <= path: {path}");

    let fs_context = current_fs_context();
    let mut fs = fs_context.lock();
    let entry = fs.resolve(path)?;
    fs.set_current_dir(entry)?;
    let cwd = fs.current_dir().absolute_path()?.to_string();
    current.as_thread().proc_data.set_cwd_path(cwd);
    Ok(0)
}

pub fn sys_fchdir(dirfd: i32) -> StarryResult<isize> {
    debug!("sys_fchdir <= dirfd: {dirfd}");

    let entry = with_fs(dirfd, |fs| Ok(fs.current_dir().clone()))?;
    current_fs_context().lock().set_current_dir(entry)?;
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_mkdir(current: &UserTaskRef, path: *const c_char, mode: u32) -> StarryResult<isize> {
    sys_mkdirat(current, AT_FDCWD, path, mode)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_mknod(
    current: &UserTaskRef,
    path: *const c_char,
    mode: u32,
    dev: u64,
) -> StarryResult<isize> {
    sys_mknodat(current, AT_FDCWD, path, mode, dev)
}

pub fn sys_chroot(current: &UserTaskRef, path: *const c_char) -> StarryResult<isize> {
    let path = vm_load_path_string(current, path)?;
    debug!("sys_chroot <= path: {path}");

    let thread = current.as_thread();
    let credentials = thread.cred();
    let mutation = PosixCredPolicy(&credentials);
    let fs_context = current_fs_context();
    let mut fs = fs_context.lock();
    let check_search = |dir: &axfs_ng_vfs::Location| {
        FsContext::check_permission(dir, &mutation, NodePermission::OTHER_EXEC)
    };
    let loc = fs.resolve_checked(path, check_search)?;
    loc.check_is_dir()?;
    check_search(&loc)?;
    if !credentials.has_cap_sys_chroot() {
        return Err(StarryError::OperationNotPermitted);
    }
    let root = loc.absolute_path()?.to_string();
    fs.set_root_dir(loc)?;
    thread.proc_data.set_root_path(root);
    Ok(0)
}

ax_tracepoint::define_event_trace!(
    sys_mkdirat,
    TP_kops(crate::tracepoint::KernelTraceAux),
    TP_system(syscalls),
    TP_PROTO(path: &str, mode: u16),
    TP_STRUCT__entry {
        mode: u16,
        path: [u8; 64],
    },
    TP_fast_assign {
        mode: mode,
        path: {
            let mut buf = [0u8; 64];
            let bytes = path.as_bytes();
            let mut len = bytes.len().min(63);
            while !path.is_char_boundary(len) {
                len -= 1;
            }
            buf[..len].copy_from_slice(&bytes[..len]);
            buf[len] = 0; // null-terminate
            buf
        },
    },
    TP_ident(__entry),
    TP_printk({
        let nul = __entry
            .path
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(__entry.path.len());
        let path = core::str::from_utf8(&__entry.path[..nul]).unwrap_or("invalid utf8");
        let mode = __entry.mode;
        let mode = NodePermission::from_bits_truncate(mode);
        alloc::format!("mkdir at {path} with mode {mode:?}")
    })
);

pub fn sys_mkdirat(
    current: &UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    mode: u32,
) -> StarryResult<isize> {
    let thread = current.as_thread();
    let path = vm_load_path_string(current, path)?;
    debug!("sys_mkdirat <= dirfd: {dirfd}, path: {path}, mode: {mode}");

    let mode = mode & !thread.proc_data.umask();
    let mode = NodePermission::from_bits_truncate(mode as u16);
    let cred = thread.cred();
    let uid = cred.fsuid;
    let gid = cred.fsgid;
    let mutation_cred = PosixCredPolicy(&cred);

    // call tp:trace_sys_mkdirat
    trace_sys_mkdirat(&path, mode.bits());

    let resolve_dirfd = if path.starts_with('/') {
        AT_FDCWD
    } else {
        dirfd
    };
    let location = with_fs(resolve_dirfd, |fs| {
        match fs.create_dir(&path, mode, uid, gid, &mutation_cred) {
            Ok(location) => Ok(location),
            // mkdir on an existing path should report EEXIST.
            // Use no-follow lookup so dangling symlinks are treated as existing
            // entries, and avoid converting empty-path invalid input.
            Err(VfsError::InvalidInput)
                if !path.is_empty() && fs.resolve_no_follow(&path).is_ok() =>
            {
                Err(StarryError::AlreadyExists)
            }
            Err(err) => Err(err.into()),
        }
    })?;
    crate::file::inotify::notify_create_location(&location, true);
    Ok(0)
}

pub fn sys_mknodat(
    current: &UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    mode: u32,
    dev: u64,
) -> Result<isize, StarryError> {
    let thread = current.as_thread();
    let path = vm_load_path_string(current, path)?;
    debug!(
        "sys_mknodat <= dirfd: {}, path: {:?}, mode: {}, dev: {}",
        dirfd, path, mode, dev
    );

    // Split type and permission bits
    let ftype = mode & S_IFMT;
    let mut perm = mode & !S_IFMT;
    // apply umask like mkdir
    perm &= !thread.proc_data.umask();

    let device = DeviceId(u64::from(dev as u32));
    let spec = match ftype {
        0 | S_IFREG => CreateSpec::Regular,
        S_IFCHR => CreateSpec::CharacterDevice(device),
        S_IFBLK => CreateSpec::BlockDevice(device),
        S_IFIFO => CreateSpec::Fifo,
        S_IFSOCK => CreateSpec::Socket,
        S_IFDIR => return Err(StarryError::OperationNotPermitted),
        _ => return Err(StarryError::InvalidInput),
    };

    let cred = thread.cred();
    let is_whiteout = spec == CreateSpec::CharacterDevice(DeviceId::default());
    if spec.device().is_some() && !is_whiteout && !cred.has_cap_mknod() {
        return Err(StarryError::OperationNotPermitted);
    }
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(perm as u16), cred.fsuid, cred.fsgid);
    let mutation_cred = PosixCredPolicy(&cred);
    let resolve_dirfd = if path.starts_with('/') {
        AT_FDCWD
    } else {
        dirfd
    };
    with_fs(resolve_dirfd, |fs| {
        fs.create_node(Path::new(&path), spec, attr, &mutation_cred)?;
        Ok(0)
    })
}

// Directory buffer for getdents64 syscall.
//
// Linux serializes directory entries directly into user memory. StarryOS needs
// a temporary representation while iterating the VFS, so keep that allocation
// bounded independently of the userspace `count` argument.
const GETDENTS_BUFFER_SIZE: usize = 4096;

struct DirBuffer {
    buf: Vec<u8>,
    offset: usize,
}

impl DirBuffer {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0; len],
            offset: 0,
        }
    }

    fn remaining_space(&self) -> usize {
        self.buf.len().saturating_sub(self.offset)
    }

    fn write_entry(&mut self, d_ino: u64, d_off: i64, d_type: NodeType, name: &[u8]) -> bool {
        const NAME_OFFSET: usize = offset_of!(linux_dirent64, d_name);

        let len = NAME_OFFSET + name.len() + 1;
        // alignment
        let len = len.next_multiple_of(align_of::<linux_dirent64>());
        if self.remaining_space() < len {
            return false;
        }

        // FIXME: safety
        unsafe {
            let entry_ptr = self.buf.as_mut_ptr().add(self.offset);
            entry_ptr.cast::<linux_dirent64>().write(linux_dirent64 {
                d_ino,
                d_off,
                d_reclen: len as _,
                d_type: d_type as _,
                d_name: Default::default(),
            });

            let name_ptr = entry_ptr.add(NAME_OFFSET);
            name_ptr.copy_from_nonoverlapping(name.as_ptr(), name.len());
            name_ptr.add(name.len()).write(0);
        }

        self.offset += len;
        true
    }
}

pub fn sys_getdents64(
    current: &UserTaskRef,
    fd: i32,
    buf: *mut u8,
    len: u32,
) -> StarryResult<isize> {
    debug!("sys_getdents64 <= fd: {fd}, buf: {buf:?}, len: {len}");

    // Resolve the descriptor before allocating any user-controlled amount of
    // kernel memory. A bad fd must return EBADF rather than consume `len` bytes.
    let dir = Directory::from_fd(fd)?;
    let mut buffer = DirBuffer::new((len as usize).min(GETDENTS_BUFFER_SIZE));
    let mut position = dir.position.lock();
    let mut next_cursor = position.cursor;
    if position.read_state.is_none() {
        position.read_state = Some(dir.inner().open_directory_read_state()?);
    }

    let mut has_remaining = false;

    dir.inner().read_dir_with_state(
        position
            .read_state
            .as_deref_mut()
            .ok_or(StarryError::BadState)?,
        next_cursor,
        &mut |name: &[u8], ino, node_type, cursor: DirectoryCursor| {
            has_remaining = true;
            if !buffer.write_entry(ino, cursor.offset() as _, node_type, name) {
                return false;
            }
            next_cursor = cursor;
            true
        },
    )?;

    if has_remaining && buffer.offset == 0 {
        return Err(StarryError::InvalidInput);
    }

    // The rest of the bounded scratch buffer is not part of this getdents
    // result and must not overwrite bytes beyond the returned record stream.
    vm_write_slice(current, buf, &buffer.buf[..buffer.offset])?;
    position.cursor = next_cursor;

    Ok(buffer.offset as _)
}

/// create a link from new_path to old_path
/// old_path: old file path
/// new_path: new file path
/// flags: link flags
/// return value: return 0 when success, else return -1.
pub fn sys_linkat(
    current: &UserTaskRef,
    old_dirfd: c_int,
    old_path: *const c_char,
    new_dirfd: c_int,
    new_path: *const c_char,
    flags: u32,
) -> StarryResult<isize> {
    const LINKAT_VALID_FLAGS: u32 = AT_SYMLINK_FOLLOW | AT_EMPTY_PATH;
    if flags & !LINKAT_VALID_FLAGS != 0 {
        return Err(StarryError::InvalidInput);
    }

    let old_path = old_path
        .nullable()
        .map(|path| vm_load_path_string(current, path))
        .transpose()?;
    let new_path = vm_load_path_string(current, new_path)?;
    debug!(
        "sys_linkat <= old_dirfd: {old_dirfd}, old_path: {old_path:?}, new_dirfd: {new_dirfd}, \
         new_path: {new_path}, flags: {flags}"
    );

    // Unlike most *at syscalls, linkat() does not follow old_path when flags
    // is 0. It follows the final symlink only with AT_SYMLINK_FOLLOW.
    let resolve_flags = if flags & AT_SYMLINK_FOLLOW != 0 {
        flags & AT_EMPTY_PATH
    } else {
        (flags & AT_EMPTY_PATH) | AT_SYMLINK_NOFOLLOW
    };

    let cred = current.as_thread().cred();
    let mutation_cred = PosixCredPolicy(&cred);
    // AT_EMPTY_PATH changes `olddirfd` into an object fd only for the
    // genuinely empty pathname. With a non-empty pathname it is ignored by
    // linkat(), so ordinary path-based linking remains unprivileged.
    if flags & AT_EMPTY_PATH != 0 && old_path.as_deref().is_none_or(|path| path.is_empty()) {
        // Linux requires CAP_DAC_READ_SEARCH for AT_EMPTY_PATH and reports
        // ENOENT when the caller does not have it.
        if !cred.has_cap_dac_read_search() {
            return Err(StarryError::NotFound);
        }
    }
    let (old, old_boundary, old_search) = resolve_at_with_boundary_checked(
        old_dirfd,
        old_path.as_deref(),
        resolve_flags,
        |fs, directory| fs.check_search_path(directory, fs.permission_boundary(), &mutation_cred),
    )?;
    let old = old.into_file().ok_or(StarryError::BadFileDescriptor)?;
    // Linux rejects hard links to directories before checking the source
    // parent or the destination. Keep this check at the syscall boundary as
    // well as in the VFS helper, because dirfd/`.` resolution is allowed to
    // return an already-open directory without a normal parent walk.
    if old.is_dir() {
        return Err(StarryError::OperationNotPermitted);
    }
    // An absolute destination path is rooted at the process filesystem and
    // ignores new_dirfd, including an invalid or non-directory descriptor.
    let new_dirfd = if new_path.starts_with('/') {
        AT_FDCWD
    } else {
        new_dirfd
    };
    let (new_dir, new_name, new_boundary, new_search) = with_fs(new_dirfd, |fs| {
        let (new_dir, new_name, searched) = fs
            .resolve_parent_with_search_checked(Path::new(&new_path), |directory| {
                fs.check_search_path(directory, fs.permission_boundary(), &mutation_cred)
            })?;
        Ok((
            new_dir,
            new_name,
            fs.permission_boundary().cloned(),
            searched,
        ))
    })?;
    with_fs(AT_FDCWD, |fs| {
        fs.link_locations_with_boundaries_and_search(
            (&old, &old_search),
            (&new_dir, &new_name, &new_search),
            (old_boundary.as_ref(), new_boundary.as_ref()),
            &mutation_cred,
        )?;
        Ok(())
    })?;
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_link(
    current: &UserTaskRef,
    old_path: *const c_char,
    new_path: *const c_char,
) -> StarryResult<isize> {
    sys_linkat(current, AT_FDCWD, old_path, AT_FDCWD, new_path, 0)
}

/// remove link of specific file (can be used to delete file)
/// dir_fd: the directory of link to be removed
/// path: the name of link to be removed
/// flags: can be 0 or AT_REMOVEDIR
/// return 0 when success, else return -1
pub fn sys_unlinkat(
    current: &UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    flags: i32,
) -> StarryResult<isize> {
    let path = vm_load_path_string(current, path)?;
    let cred = current.as_thread().cred();
    let mutation_cred = PosixCredPolicy(&cred);

    debug!("sys_unlinkat <= dirfd: {dirfd}, path: {path:?}, flags: {flags}");

    // Linux kernel (fs/namei.c) rejects any flag bit other than AT_REMOVEDIR
    // with EINVAL. Silently ignoring unknown bits would mask caller bugs and
    // diverge from POSIX semantics (see man 2 unlinkat).
    if flags & !(AT_REMOVEDIR as i32) != 0 {
        return Err(StarryError::InvalidInput);
    }

    let resolve_dirfd = if path.starts_with('/') {
        AT_FDCWD
    } else {
        dirfd
    };
    let target_loc = with_fs(resolve_dirfd, |fs| Ok(fs.resolve_no_follow(&path)?)).ok();
    let target_info = target_loc.as_ref().map(|loc| {
        let (inode, parent_inode, name, abs_path) = crate::file::inotify::location_info(loc);
        let is_dir = loc
            .metadata()
            .map(|metadata| metadata.node_type == NodeType::Directory)
            .unwrap_or(false);
        (inode, parent_inode, name, abs_path, is_dir)
    });
    let result = with_fs(resolve_dirfd, |fs| {
        if flags & AT_REMOVEDIR as i32 != 0 {
            fs.remove_dir(&path, &mutation_cred)?;
        } else {
            fs.remove_file(&path, &mutation_cred)?;
        }
        Ok(0)
    });
    let delete_notification = match (result.is_ok(), target_loc, target_info) {
        (true, Some(loc), Some((inode, parent_inode, name, abs_path, is_dir))) => {
            let target_destroyed = is_dir
                || loc
                    .metadata()
                    .map(|metadata| metadata.nlink == 0)
                    .unwrap_or(true);
            drop(loc);
            Some((inode, parent_inode, name, abs_path, is_dir, target_destroyed))
        }
        _ => None,
    };
    if let Some((inode, parent_inode, name, abs_path, is_dir, target_destroyed)) =
        delete_notification
    {
        // Notify watchers only after the filesystem deletion has succeeded.
        crate::file::inotify::notify_delete_location(
            inode,
            parent_inode,
            name.as_deref(),
            &abs_path,
            is_dir,
            target_destroyed,
        );
    }
    result
}

#[cfg(target_arch = "x86_64")]
pub fn sys_rmdir(current: &UserTaskRef, path: *const c_char) -> StarryResult<isize> {
    sys_unlinkat(current, AT_FDCWD, path, AT_REMOVEDIR as _)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_unlink(current: &UserTaskRef, path: *const c_char) -> StarryResult<isize> {
    sys_unlinkat(current, AT_FDCWD, path, 0)
}

pub fn sys_getcwd(current: &UserTaskRef, buf: *mut u8, size: usize) -> StarryResult<isize> {
    let cwd = {
        let fs_context = current_fs_context();
        let fs = fs_context.lock();
        let current_dir = fs.current_dir();
        match current_dir.path_from(fs.root_dir()) {
            Ok(path) => path,
            Err(VfsError::InvalidInput) => {
                let absolute_path = current_dir.absolute_path()?;
                alloc::format!("(unreachable){absolute_path}").into()
            }
            Err(error) => return Err(error.into()),
        }
    };
    debug!("sys_getcwd => cwd: {cwd}");

    let cwd = CString::new(cwd.as_str()).map_err(|_| StarryError::InvalidInput)?;
    let cwd = cwd.as_bytes_with_nul();

    if cwd.len() <= size {
        vm_write_slice(current, buf, cwd)?;
        Ok(cwd.len() as _)
    } else {
        Err(StarryError::OutOfRange)
    }
}

#[cfg(target_arch = "x86_64")]
pub fn sys_symlink(
    current: &UserTaskRef,
    target: *const c_char,
    linkpath: *const c_char,
) -> StarryResult<isize> {
    sys_symlinkat(current, target, AT_FDCWD, linkpath)
}

pub fn sys_symlinkat(
    current: &UserTaskRef,
    target: *const c_char,
    new_dirfd: i32,
    linkpath: *const c_char,
) -> StarryResult<isize> {
    let target = vm_load_string(current, target)?;
    let linkpath = vm_load_path_string(current, linkpath)?;
    debug!("sys_symlinkat <= target: {target:?}, new_dirfd: {new_dirfd}, linkpath: {linkpath:?}");

    let cred = current.as_thread().cred();
    let uid = cred.fsuid;
    let gid = cred.fsgid;
    let mutation_cred = PosixCredPolicy(&cred);
    let resolve_dirfd = if linkpath.starts_with('/') {
        AT_FDCWD
    } else {
        new_dirfd
    };
    with_fs(resolve_dirfd, |fs| {
        fs.symlink(target, linkpath, uid, gid, &mutation_cred)?;
        Ok(0)
    })
}

#[cfg(target_arch = "x86_64")]
pub fn sys_readlink(
    current: &UserTaskRef,
    path: *const c_char,
    buf: *mut u8,
    size: usize,
) -> StarryResult<isize> {
    sys_readlinkat(current, AT_FDCWD, path, buf, size)
}

pub fn sys_readlinkat(
    current: &UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    buf: *mut u8,
    size: usize,
) -> StarryResult<isize> {
    if size == 0 {
        return Err(StarryError::InvalidInput);
    }

    let path = vm_load_path_string(current, path)?;

    debug!("sys_readlinkat <= dirfd: {dirfd}, path: {path:?}");

    let link = if path.is_empty() {
        if dirfd == AT_FDCWD {
            return Err(StarryError::NotFound);
        }

        // An empty path names the open object, including an O_PATH symlink.
        let file_like = get_file_like(dirfd)?;
        let file = file_like
            .downcast_ref::<File>()
            .ok_or(StarryError::NotFound)?;
        let entry = file.inner().location();
        if entry.node_type() != NodeType::Symlink {
            return Err(StarryError::NotFound);
        }
        entry.read_link()?
    } else {
        let resolve_dirfd = if path.starts_with('/') {
            AT_FDCWD
        } else {
            dirfd
        };
        with_fs(resolve_dirfd, |fs| {
            let entry = fs.resolve_no_follow(path)?;
            Ok(entry.read_link()?)
        })?
    };
    let read = size.min(link.len());
    vm_write_slice(current, buf, &link.as_bytes()[..read])?;
    Ok(read as isize)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_chown(
    current: &UserTaskRef,
    path: *const c_char,
    uid: i32,
    gid: i32,
) -> StarryResult<isize> {
    sys_fchownat(current, AT_FDCWD, path, uid, gid, 0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_lchown(
    current: &UserTaskRef,
    path: *const c_char,
    uid: i32,
    gid: i32,
) -> StarryResult<isize> {
    use linux_raw_sys::general::AT_SYMLINK_NOFOLLOW;
    sys_fchownat(current, AT_FDCWD, path, uid, gid, AT_SYMLINK_NOFOLLOW)
}

pub fn sys_fchown(current: &UserTaskRef, fd: i32, uid: i32, gid: i32) -> StarryResult<isize> {
    if fd < 0 {
        return Err(StarryError::BadFileDescriptor);
    }
    sys_fchownat(current, fd, core::ptr::null(), uid, gid, AT_EMPTY_PATH)
}

pub fn sys_fchownat(
    current: &UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    uid: i32,
    gid: i32,
    flags: u32,
) -> StarryResult<isize> {
    const FCHOWNAT_VALID_FLAGS: u32 = AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW;
    if flags & !FCHOWNAT_VALID_FLAGS != 0 {
        return Err(StarryError::InvalidInput);
    }

    let path = path
        .nullable()
        .map(|path| vm_load_path_string(current, path))
        .transpose()?;
    let loc = resolve_at(dirfd, path.as_deref(), flags)?
        .into_file()
        .ok_or(StarryError::BadFileDescriptor)?;
    let meta = loc.metadata()?;

    let cred = current.as_thread().cred();

    // Permission checks following Linux semantics:
    // - Changing the file owner (uid) requires CAP_CHOWN.
    // - Changing the file group (gid) without CAP_CHOWN is allowed only if
    //   the caller owns the file and the target group is one the caller
    //   belongs to.
    let changing_owner = uid != -1 && uid as u32 != meta.uid;
    let changing_group = gid != -1 && gid as u32 != meta.gid;

    if changing_owner && !cred.has_cap_chown() {
        return Err(StarryError::OperationNotPermitted);
    }

    if changing_group && !cred.has_cap_chown() {
        // Non-root: must own the file and target group must be in our groups.
        if cred.fsuid != meta.uid {
            return Err(StarryError::OperationNotPermitted);
        }
        if !cred.in_group(gid as u32) {
            return Err(StarryError::OperationNotPermitted);
        }
    }

    let mut mode = meta.mode;
    // Linux chown_common() semantics for clearing setuid/setgid on
    // non-directory files:
    //   - ATTR_KILL_SUID is set unconditionally for all non-dir chown,
    //     regardless of whether uid/gid participates (i.e. even chown
    //     with -1/-1 clears SUID).
    //   - After SUID clearing adds ATTR_MODE to ia_valid, notify_change()
    //     calls should_remove_sgid() which strips SGID on non-directory
    //     files only when GROUP_EXEC (S_IXGRP) is set.
    // Directories preserve SETGID (used for new-file group inheritance).
    let is_dir = meta.node_type == NodeType::Directory;

    if !is_dir {
        mode.remove(NodePermission::SET_UID);
        if mode.contains(NodePermission::GROUP_EXEC) {
            mode.remove(NodePermission::SET_GID);
        }
    }

    let uid = if uid == -1 { meta.uid } else { uid as _ };
    let gid = if gid == -1 { meta.gid } else { gid as _ };
    loc.update_metadata(MetadataUpdate {
        owner: Some((uid, gid)),
        mode: Some(mode),
        ..Default::default()
    })?;
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_chmod(current: &UserTaskRef, path: *const c_char, mode: u32) -> StarryResult<isize> {
    sys_fchmodat(current, AT_FDCWD, path, mode, 0)
}

pub fn sys_fchmod(current: &UserTaskRef, fd: i32, mode: u32) -> StarryResult<isize> {
    if fd < 0 {
        return Err(StarryError::BadFileDescriptor);
    }
    sys_fchmodat(current, fd, core::ptr::null(), mode, AT_EMPTY_PATH)
}

pub fn sys_fchmodat(
    current: &UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    mode: u32,
    flags: u32,
) -> StarryResult<isize> {
    const FCHMODAT_VALID_FLAGS: u32 = AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW;
    if flags & !FCHMODAT_VALID_FLAGS != 0 {
        return Err(StarryError::InvalidInput);
    }

    let path = path
        .nullable()
        .map(|path| vm_load_path_string(current, path))
        .transpose()?;

    // man 2 open §"O_PATH": "other file operations (e.g., read(2), write(2),
    // fchmod(2), fchown(2), fgetxattr(2), ioctl(2), mmap(2)) fail with the
    // error EBADF." Fixes bug-open-path-fchmod-bypass.
    //
    // Three paths reach fchmod on a PATH fd; all three must be rejected to
    // match Linux:
    //   (1) Direct: SYS_fchmod(fd) — implemented as fchmodat(fd, NULL,
    //       mode, AT_EMPTY_PATH).
    //   (2) musl libc fallback: when (1) returns EBADF, musl re-tries
    //       fchmodat(AT_FDCWD, "/proc/self/fd/<n>", mode, 0). Linux's procfs
    //       propagates the PATH-handle restriction through the symlink.
    //   (3) (theoretical) Direct user use of /proc/self/fd/<n>.
    let path_is_empty = path.as_deref().is_none_or(|s| s.is_empty());
    if path_is_empty && flags & AT_EMPTY_PATH != 0 && fd_is_path(dirfd) {
        return Err(StarryError::BadFileDescriptor); // (1)
    }
    if let Some(p) = path.as_deref()
        && let Some(rest) = p.strip_prefix("/proc/self/fd/")
        && let Ok(n) = rest.parse::<i32>()
        && fd_is_path(n)
    {
        return Err(StarryError::BadFileDescriptor); // (2) and (3)
    }

    let loc = resolve_at(dirfd, path.as_deref(), flags)?
        .into_file()
        .ok_or(StarryError::BadFileDescriptor)?;

    // Only the file owner or a process with CAP_FOWNER may change mode bits.
    let cred = current.as_thread().cred();
    if !cred.has_cap_fowner() {
        let meta = loc.metadata()?;
        if cred.fsuid != meta.uid {
            return Err(StarryError::OperationNotPermitted);
        }
    }

    loc.update_metadata(MetadataUpdate {
        mode: Some(NodePermission::from_bits_truncate(mode as u16)),
        ..Default::default()
    })?;
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
fn update_times(
    current: &UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    atime: Option<Duration>,
    mtime: Option<Duration>,
    flags: u32,
) -> StarryResult<()> {
    let path = path
        .nullable()
        .map(|path| vm_load_string(current, path))
        .transpose()?;
    resolve_at(dirfd, path.as_deref(), flags)?
        .into_file()
        .ok_or(StarryError::BadFileDescriptor)?
        .update_metadata(MetadataUpdate {
            atime,
            mtime,
            ..Default::default()
        })?;
    Ok(())
}

#[cfg(target_arch = "x86_64")]
#[allow(non_camel_case_types)]
#[repr(C)]
#[derive(Clone, Copy, bytemuck::AnyBitPattern)]
pub struct utimbuf {
    actime: linux_raw_sys::general::__kernel_old_time_t,
    modtime: linux_raw_sys::general::__kernel_old_time_t,
}

#[cfg(target_arch = "x86_64")]
pub fn sys_utime(
    current: &UserTaskRef,
    path: *const c_char,
    times: *const utimbuf,
) -> StarryResult<isize> {
    let (atime, mtime) = if let Some(times) = times.nullable() {
        // SAFETY: `utimbuf` is #[repr(C)] with only integer fields;
        // any bit pattern is a valid value.
        let times = unsafe { times.vm_read_uninit(current)?.assume_init() };
        (
            Duration::from_secs(times.actime as _),
            Duration::from_secs(times.modtime as _),
        )
    } else {
        let time = wall_time();
        (time, time)
    };
    update_times(current, AT_FDCWD, path, Some(atime), Some(mtime), 0)?;
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_utimes(
    current: &UserTaskRef,
    path: *const c_char,
    times: *const [linux_raw_sys::general::timeval; 2],
) -> StarryResult<isize> {
    let (atime, mtime) = if let Some(times) = times.nullable() {
        // SAFETY: `timeval` is #[repr(C)] with only integer fields;
        // any bit pattern is a valid value.
        let [atime, mtime] = unsafe { times.vm_read_uninit(current)?.assume_init() };
        (atime.try_into_time_value()?, mtime.try_into_time_value()?)
    } else {
        let time = wall_time();
        (time, time)
    };
    update_times(current, AT_FDCWD, path, Some(atime), Some(mtime), 0)?;
    Ok(0)
}

pub fn sys_utimensat(
    current: &UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    times: *const [timespec; 2],
    mut flags: u32,
) -> StarryResult<isize> {
    const UTIMENSAT_VALID_FLAGS: u32 = AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW;
    if path.is_null() && dirfd != AT_FDCWD {
        flags |= AT_EMPTY_PATH;
    }
    fn utime_to_duration(time: &timespec) -> Option<StarryResult<Duration>> {
        match time.tv_nsec {
            val if val == UTIME_OMIT as _ => None,
            val if val == UTIME_NOW as _ => Some(Ok(wall_time())),
            _ => Some(time.try_into_time_value()),
        }
    }

    let (atime, mtime, write_permission_suffices) = if let Some(times) = times.nullable() {
        // SAFETY: `timespec` is #[repr(C)] with only integer fields;
        // any bit pattern is a valid value.
        let [atime, mtime] = unsafe { times.vm_read_uninit(current)?.assume_init() };
        let write_permission_suffices =
            atime.tv_nsec == UTIME_NOW as _ && mtime.tv_nsec == UTIME_NOW as _;
        (
            utime_to_duration(&atime).transpose()?,
            utime_to_duration(&mtime).transpose()?,
            write_permission_suffices,
        )
    } else {
        let time = wall_time();
        (Some(time), Some(time), true)
    };
    if atime.is_none() && mtime.is_none() {
        // Linux returns this no-op before validating flags.
        return Ok(0);
    }
    if flags & !UTIMENSAT_VALID_FLAGS != 0 {
        return Err(StarryError::InvalidInput);
    }

    // Resolve file and check permissions.
    if path.is_null() && dirfd == AT_FDCWD && flags & AT_EMPTY_PATH == 0 {
        return Err(StarryError::BadAddress);
    }
    let path = path
        .nullable()
        .map(|path| vm_load_path_string(current, path))
        .transpose()?;
    let loc = resolve_at(dirfd, path.as_deref(), flags)?
        .into_file()
        .ok_or(StarryError::BadFileDescriptor)?;

    let cred = current.as_thread().cred();
    if !cred.has_cap_fowner() {
        let meta = loc.metadata()?;
        if cred.fsuid != meta.uid {
            if !write_permission_suffices {
                return Err(StarryError::OperationNotPermitted);
            }
            let has_write = if cred.has_cap_dac_override() {
                true
            } else if cred.in_group(meta.gid) {
                meta.mode.contains(NodePermission::GROUP_WRITE)
            } else {
                meta.mode.contains(NodePermission::OTHER_WRITE)
            };
            if !has_write {
                return Err(StarryError::PermissionDenied);
            }
        }
    }

    loc.update_metadata(MetadataUpdate {
        atime,
        mtime,
        ..Default::default()
    })?;
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_rename(
    current: &UserTaskRef,
    old_path: *const c_char,
    new_path: *const c_char,
) -> StarryResult<isize> {
    sys_renameat(current, AT_FDCWD, old_path, AT_FDCWD, new_path)
}

#[cfg(not(target_arch = "riscv64"))]
pub fn sys_renameat(
    current: &UserTaskRef,
    old_dirfd: i32,
    old_path: *const c_char,
    new_dirfd: i32,
    new_path: *const c_char,
) -> StarryResult<isize> {
    sys_renameat2(current, old_dirfd, old_path, new_dirfd, new_path, 0)
}

// Rename a path with Linux renameat2 flag validation. Filesystems reject
// individually unsupported operations at their typed capability boundary.
pub fn sys_renameat2(
    current: &UserTaskRef,
    old_dirfd: i32,
    old_path: *const c_char,
    new_dirfd: i32,
    new_path: *const c_char,
    flags: u32,
) -> StarryResult<isize> {
    const RENAMEAT2_SUPPORTED_FLAGS: u32 = RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT;
    if flags & !RENAMEAT2_SUPPORTED_FLAGS != 0 {
        return Err(StarryError::InvalidInput);
    }
    let options = match flags {
        0 => RenameOptions::REPLACE,
        RENAME_NOREPLACE => RenameOptions::NO_REPLACE,
        RENAME_EXCHANGE => RenameOptions::EXCHANGE,
        RENAME_WHITEOUT => RenameOptions::WHITEOUT,
        value if value == RENAME_NOREPLACE | RENAME_WHITEOUT => RenameOptions::WHITEOUT_NO_REPLACE,
        _ => return Err(StarryError::InvalidInput),
    };

    let old_path = vm_load_path_string(current, old_path)?;
    let new_path = vm_load_path_string(current, new_path)?;
    debug!(
        "sys_renameat2 <= old_dirfd: {old_dirfd}, old_path: {old_path:?}, new_dirfd: {new_dirfd}, \
         new_path: {new_path}, flags: {flags}"
    );

    let old_dirfd = if old_path.starts_with('/') {
        AT_FDCWD
    } else {
        old_dirfd
    };
    let new_dirfd = if new_path.starts_with('/') {
        AT_FDCWD
    } else {
        new_dirfd
    };
    // Check search permissions while resolving each parent, before a missing
    // entry or dangling symlink target can mask EACCES.
    let cred = current.as_thread().cred();
    let mutation_cred = PosixCredPolicy(&cred);
    let (old_dir, old_name, old_boundary, old_search) = with_fs(old_dirfd, |fs| {
        let (old_dir, old_name, searched) = fs
            .resolve_parent_with_search_checked(Path::new(&old_path), |directory| {
                fs.check_search_path(directory, fs.permission_boundary(), &mutation_cred)
            })?;
        Ok((
            old_dir,
            old_name,
            fs.permission_boundary().cloned(),
            searched,
        ))
    })?;
    let (new_dir, new_name, new_boundary, new_search) = with_fs(new_dirfd, |fs| {
        let (new_dir, new_name, searched) = fs
            .resolve_parent_with_search_checked(Path::new(&new_path), |directory| {
                fs.check_search_path(directory, fs.permission_boundary(), &mutation_cred)
            })?;
        Ok((
            new_dir,
            new_name,
            fs.permission_boundary().cloned(),
            searched,
        ))
    })?;

    let old_dir_inode = InodeKey::for_location(&old_dir);
    let new_dir_inode = InodeKey::for_location(&new_dir);

    let old_location = with_fs(old_dirfd, |fs| Ok(fs.resolve_no_follow(&old_path)?)).ok();
    let old_info = old_location.as_ref().map(|loc| {
        let inode = InodeKey::for_location(loc);
        let abs_path = loc.absolute_path().ok().map(|path| path.to_string());
        let is_dir = loc
            .metadata()
            .map(|metadata| metadata.node_type == NodeType::Directory)
            .unwrap_or(false);
        (inode, abs_path, is_dir)
    });
    drop(old_location);

    let target_loc = with_fs(new_dirfd, |fs| Ok(fs.resolve_no_follow(&new_path)?)).ok();
    let target_info = target_loc.as_ref().map(|loc| {
        let inode = InodeKey::for_location(loc);
        let abs_path = loc.absolute_path().ok().map(|path| path.to_string());
        let is_dir = loc
            .metadata()
            .map(|metadata| metadata.node_type == NodeType::Directory)
            .unwrap_or(false);
        (inode, abs_path, is_dir)
    });
    let new_target_path = new_dir
        .absolute_path()
        .ok()
        .map(|dir| join_child_path(dir.as_ref(), &new_name));

    // Propagate the filesystem errno directly to match renameat2 callers.
    with_fs(AT_FDCWD, |fs| {
        Ok(fs.rename_locations_with_boundaries_and_search(
            (&old_dir, &old_name),
            (&new_dir, &new_name),
            options,
            (old_boundary.as_ref(), new_boundary.as_ref()),
            (&old_search, &new_search),
            &mutation_cred,
        )?)
    })?;

    if let Some((old_inode, old_abs, old_is_dir)) = old_info {
        let same_target = target_info
            .as_ref()
            .is_some_and(|(target_inode, _, _)| *target_inode == old_inode);
        if !same_target && !(old_dir_inode == new_dir_inode && old_name == new_name) {
            let new_abs = target_info
                .as_ref()
                .and_then(|(_, abs_path, _)| abs_path.clone())
                .or(new_target_path);
            if matches!(options, RenameOptions::EXCHANGE) {
                if let Some((target_inode, target_abs, target_is_dir)) = target_info {
                    let first = RenameEvent {
                        old_inode,
                        old_dir_inode,
                        old_name: old_name.as_ref(),
                        old_abs: old_abs.as_deref(),
                        new_dir_inode,
                        new_name: new_name.as_ref(),
                        new_abs: new_abs.as_deref(),
                        is_dir: old_is_dir,
                    };
                    let second = RenameEvent {
                        old_inode: target_inode,
                        old_dir_inode: new_dir_inode,
                        old_name: new_name.as_ref(),
                        old_abs: target_abs.as_deref(),
                        new_dir_inode: old_dir_inode,
                        new_name: old_name.as_ref(),
                        new_abs: old_abs.as_deref(),
                        is_dir: target_is_dir,
                    };
                    drop(target_loc);
                    crate::file::inotify::notify_exchange(&first, &second);
                }
            } else {
                let replaced = target_info.map(|(target_inode, _, target_is_dir)| {
                    let destroyed = target_is_dir
                        || target_loc
                            .as_ref()
                            .map(|loc| {
                                loc.metadata()
                                    .map(|metadata| metadata.nlink == 0)
                                    .unwrap_or(true)
                            })
                            .unwrap_or(true);
                    ReplacedTarget {
                        inode: target_inode,
                        is_dir: target_is_dir,
                        destroyed,
                    }
                });
                drop(target_loc);
                let event = RenameEvent {
                    old_inode,
                    old_dir_inode,
                    old_name: old_name.as_ref(),
                    old_abs: old_abs.as_deref(),
                    new_dir_inode,
                    new_name: new_name.as_ref(),
                    new_abs: new_abs.as_deref(),
                    is_dir: old_is_dir,
                };
                crate::file::inotify::notify_rename(&event, replaced);
            }
        }
    }
    Ok(0)
}

fn run_sync_stages<PageSync, RootSync, BlockSync>(
    page_sync: PageSync,
    root_sync: RootSync,
    block_sync: BlockSync,
) -> StarryResult<isize>
where
    PageSync: FnOnce() -> StarryResult<()>,
    RootSync: FnOnce() -> StarryResult<()>,
    BlockSync: FnOnce() -> StarryResult<()>,
{
    if let Err(error) = page_sync() {
        warn!("sync(2) page-cache writeback failed: {error:?}");
    }
    if let Err(error) = root_sync() {
        warn!("sync(2) root-filesystem writeback failed: {error:?}");
    }
    if let Err(error) = block_sync() {
        warn!("sync(2) block-cache writeback failed: {error:?}");
    }
    // Linux sync(2) is a best-effort global operation and always reports
    // success; writeback errors are observed through other durability APIs.
    Ok(0)
}

pub fn sys_sync() -> StarryResult<isize> {
    // Only syncs root filesystem; does not iterate all mount points like Linux sync(2).
    // Write back ax-fs-ng page cache first, then flush filesystem metadata.
    run_sync_stages(
        || {
            sync_all_cached_files(false)?;
            Ok(())
        },
        || {
            current_fs_context().lock().root_dir().sync(false)?;
            Ok(())
        },
        || {
            // The root sync above only reaches the root filesystem's device path;
            // write back block-cache dirt of every device (other partitions) and
            // issue their flush barriers.
            #[cfg(any(feature = "ext4", feature = "fat"))]
            ax_block::block::sync_all_block_caches()?;
            Ok(())
        },
    )
}

pub fn sys_syncfs(fd: c_int) -> StarryResult<isize> {
    debug!("sys_syncfs <= fd: {fd}");
    let any = get_file_like(fd)?;
    sync_all_cached_files(false)?;
    if let Some(f) = any.downcast_ref::<crate::file::File>() {
        f.inner().location().filesystem().flush()?;
    } else if let Some(d) = any.downcast_ref::<Directory>() {
        d.inner().filesystem().flush()?;
    }
    Ok(0)
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use core::cell::Cell;

    use super::*;

    #[test]
    fn sync_attempts_every_stage_and_returns_success() {
        let page_called = Cell::new(false);
        let root_called = Cell::new(false);
        let block_called = Cell::new(false);

        let result = run_sync_stages(
            || {
                page_called.set(true);
                Err(StarryError::Io)
            },
            || {
                root_called.set(true);
                Err(StarryError::ReadOnlyFilesystem)
            },
            || {
                block_called.set(true);
                Err(StarryError::NoMemory)
            },
        );

        assert!(page_called.get());
        assert!(
            root_called.get(),
            "root sync was skipped after a page-cache error"
        );
        assert!(
            block_called.get(),
            "global block-cache sync was skipped after an earlier error"
        );
        assert!(matches!(result, Ok(0)));
    }
}
