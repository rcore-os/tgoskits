use alloc::{ffi::CString, string::ToString, vec, vec::Vec};
use core::{
    ffi::{c_char, c_int},
    mem::{offset_of, size_of},
    time::Duration,
};

use ax_fs_ng::vfs::{current_fs_context, sync_all_cached_files};
use ax_runtime::hal::time::wall_time;
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DeviceId, DirectoryCursor, FileExtentTarget, Location, Metadata,
    MetadataUpdate, NodePermission, NodeType, PinnedLocation, RemoveEffect, RenameOptions,
    VfsError, path::Path,
};
use linux_raw_sys::{
    general::*,
    ioctl::{FIOASYNC, FIONBIO, FS_IOC_FIEMAP},
};

use crate::{
    Errno, StarryError, StarryResult,
    file::{
        Directory, FileLike, current_fd_table, fd_is_path, fs_snapshot, get_file_like, resolve_at,
        with_fs_snapshot,
    },
    mm::{VmMutPtr, VmPtr, vm_load_path_string, vm_load_string, vm_write_slice},
    task::{Cred, UserTaskRef},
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

    let context = current_fs_context();
    let snapshot = fs_snapshot(AT_FDCWD)?;
    let cred = current.as_thread().cred();
    let search = |dir: &axfs_ng_vfs::Location| cred.check_search(dir);
    let entry = snapshot.resolve_checked(path, search)?;
    entry.check_is_dir()?;
    search(&entry)?;
    let cwd = entry.absolute_path()?.to_string();
    let target = PinnedLocation::new(entry)?;
    let mut fs = context.lock();
    let previous = fs.commit_current_dir(&snapshot, &target)?;
    current.as_thread().proc_data.set_cwd_path(cwd);
    drop(fs);
    drop(previous);
    Ok(0)
}

pub fn sys_fchdir(dirfd: i32) -> StarryResult<isize> {
    debug!("sys_fchdir <= dirfd: {dirfd}");

    let entry = with_fs_snapshot(dirfd, |fs| Ok(fs.current_dir().clone()))?;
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
    let context = current_fs_context();
    let snapshot = fs_snapshot(AT_FDCWD)?;
    let check_search = |dir: &axfs_ng_vfs::Location| credentials.check_search(dir);
    let loc = snapshot.resolve_checked(path, check_search)?;
    loc.check_is_dir()?;
    check_search(&loc)?;
    if !credentials.has_cap_sys_chroot() {
        return Err(StarryError::OperationNotPermitted);
    }
    let root = loc.absolute_path()?.to_string();
    let target = PinnedLocation::new(loc)?;
    let mut fs = context.lock();
    let previous = fs.commit_root_dir(&snapshot, &target)?;
    thread.proc_data.set_root_path(root);
    drop(fs);
    drop(previous);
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

    // call tp:trace_sys_mkdirat
    trace_sys_mkdirat(&path, mode.bits());

    let resolve_dirfd = if path.starts_with('/') {
        AT_FDCWD
    } else {
        dirfd
    };
    let created = fs_snapshot(resolve_dirfd)?.create_dir(&path, mode, uid, gid, cred.as_ref())?;
    if let Ok(path) = created.absolute_path() {
        crate::file::inotify::notify_create_path(path.as_str(), true);
    }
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
    let attr = CreateAttr::new(
        NodePermission::from_bits_truncate(perm as u16),
        cred.fsuid,
        cred.fsgid,
    );
    let resolve_dirfd = if path.starts_with('/') {
        AT_FDCWD
    } else {
        dirfd
    };
    with_fs_snapshot(resolve_dirfd, |fs| {
        fs.create_node(Path::new(&path), spec, attr, cred.as_ref())?;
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

    let cred = current.as_thread().cred();
    let old = old_path.as_deref().filter(|path| !path.is_empty());
    let new_dirfd = if new_path.starts_with('/') {
        AT_FDCWD
    } else {
        new_dirfd
    };
    let destination_path = Path::new(&new_path);
    if let Some(old) = old {
        let old_dirfd = if old.starts_with('/') {
            AT_FDCWD
        } else {
            old_dirfd
        };
        let source = fs_snapshot(old_dirfd)?;
        fs_snapshot(new_dirfd)?.link_from_path(
            &source,
            Path::new(old),
            flags & AT_SYMLINK_FOLLOW != 0,
            destination_path,
            cred.as_ref(),
        )?;
    } else {
        // AT_EMPTY_PATH uses the actual fd only when the pathname is empty.
        if flags & AT_EMPTY_PATH == 0 || !cred.has_cap_dac_read_search() {
            return Err(StarryError::NotFound);
        }
        let source = resolve_at(old_dirfd, None, AT_EMPTY_PATH, &cred)?
            .into_file()
            .ok_or(StarryError::BadFileDescriptor)?;
        if source.is_dir() {
            return Err(StarryError::OperationNotPermitted);
        }
        fs_snapshot(new_dirfd)?.link_from_location(&source, destination_path, cred.as_ref())?;
    }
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
    let is_dir = flags & AT_REMOVEDIR as i32 != 0;
    let (outcome, spelling) = fs_snapshot(resolve_dirfd)?.remove_path_with_effect(
        Path::new(&path),
        is_dir,
        cred.as_ref(),
    )?;
    if matches!(outcome.effect, RemoveEffect::Removed)
        && let Some(path) = spelling
    {
        crate::file::inotify::notify_delete_path(path.as_str(), is_dir);
    }
    outcome.status?;
    Ok(0)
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
        let fs = fs_snapshot(AT_FDCWD)?;
        let display = fs.current_dir().display_path(Some(fs.root_dir()))?;
        if display.deleted {
            return Err(VfsError::NotFound.into());
        }
        if display.unreachable {
            alloc::format!("(unreachable){}", display.path).into()
        } else {
            display.path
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
    let resolve_dirfd = if linkpath.starts_with('/') {
        AT_FDCWD
    } else {
        new_dirfd
    };
    with_fs_snapshot(resolve_dirfd, |fs| {
        fs.symlink(target, linkpath, uid, gid, cred.as_ref())?;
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

    let entry = if path.is_empty() {
        if dirfd == AT_FDCWD {
            return Err(StarryError::NotFound);
        }
        let entry = crate::file::resolve_fd(dirfd)?
            .into_file()
            .ok_or(StarryError::NotFound)?;
        if entry.node_type() != NodeType::Symlink {
            return Err(StarryError::NotFound);
        }
        entry
    } else {
        let dirfd = if path.starts_with('/') {
            AT_FDCWD
        } else {
            dirfd
        };
        let cred = current.as_thread().cred();
        fs_snapshot(dirfd)?.resolve_no_follow_checked(path, |dir| cred.check_search(dir))?
    };
    let link = entry.read_link()?;
    ax_fs_ng::file::touch_location_atime(&entry);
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
    let cred = current.as_thread().cred();
    let loc = resolve_at(dirfd, path.as_deref(), flags, &cred)?
        .into_file()
        .ok_or(StarryError::BadFileDescriptor)?;

    loc.with_inode_lock(|guard| {
        let meta = loc.metadata()?;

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
        loc.update_metadata_locked(
            guard,
            MetadataUpdate {
                owner: Some((uid, gid)),
                mode: Some(mode),
                ..Default::default()
            },
        )?;
        Ok(0)
    })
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

    let cred = current.as_thread().cred();
    let loc = resolve_at(dirfd, path.as_deref(), flags, &cred)?
        .into_file()
        .ok_or(StarryError::BadFileDescriptor)?;

    // Only the file owner or a process with CAP_FOWNER may change mode bits.
    loc.with_inode_lock(|guard| {
        if !cred.has_cap_fowner() {
            let meta = loc.metadata()?;
            if cred.fsuid != meta.uid {
                return Err(StarryError::OperationNotPermitted);
            }
        }

        loc.update_metadata_locked(
            guard,
            MetadataUpdate {
                mode: Some(NodePermission::from_bits_truncate(mode as u16)),
                ..Default::default()
            },
        )?;
        Ok(0)
    })
}

fn check_utime_permissions(
    cred: &Cred,
    meta: &Metadata,
    write_permission_suffices: bool,
) -> StarryResult<()> {
    if cred.has_cap_fowner() || cred.fsuid == meta.uid {
        return Ok(());
    }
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
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UtimeValue {
    Omit,
    Now,
    Set(Duration),
}

impl UtimeValue {
    const fn is_omit(self) -> bool {
        matches!(self, Self::Omit)
    }

    fn resolve(
        self,
        sampled_now: &mut Option<Duration>,
        clock: &mut impl FnMut() -> Duration,
    ) -> Option<Duration> {
        match self {
            Self::Omit => None,
            Self::Now => Some(*sampled_now.get_or_insert_with(clock)),
            Self::Set(time) => Some(time),
        }
    }
}

fn update_location_times_with<W, C>(
    cred: &Cred,
    loc: &Location,
    atime: UtimeValue,
    mtime: UtimeValue,
    write_permission_suffices: bool,
    writeback: W,
    mut clock: C,
) -> StarryResult<()>
where
    W: FnOnce(&Location) -> StarryResult<()>,
    C: FnMut() -> Duration,
{
    loc.with_inode_lock(|guard| {
        if loc.is_readonly() {
            return Err(StarryError::ReadOnlyFilesystem);
        }
        let meta = loc.metadata()?;
        check_utime_permissions(cred, &meta, write_permission_suffices)?;
        if !mtime.is_omit() {
            writeback(loc)?;
        }
        let mut sampled_now = None;
        let atime = atime.resolve(&mut sampled_now, &mut clock);
        let mtime = mtime.resolve(&mut sampled_now, &mut clock);
        loc.update_metadata_locked(
            guard,
            MetadataUpdate {
                atime,
                mtime,
                ..Default::default()
            },
        )?;
        Ok(())
    })
}

fn update_location_times(
    current: &UserTaskRef,
    loc: &Location,
    atime: UtimeValue,
    mtime: UtimeValue,
    write_permission_suffices: bool,
) -> StarryResult<()> {
    let cred = current.as_thread().cred();
    update_location_times_with(
        &cred,
        loc,
        atime,
        mtime,
        write_permission_suffices,
        |target| {
            ax_fs_ng::file::CachedFile::writeback_location(target)?;
            Ok(())
        },
        wall_time,
    )
}

#[cfg(target_arch = "x86_64")]
fn update_times(
    current: &UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    atime: UtimeValue,
    mtime: UtimeValue,
    flags: u32,
    write_permission_suffices: bool,
) -> StarryResult<()> {
    let path = path
        .nullable()
        .map(|path| vm_load_string(current, path))
        .transpose()?;
    let loc = resolve_at(dirfd, path.as_deref(), flags, &current.as_thread().cred())?
        .into_file()
        .ok_or(StarryError::BadFileDescriptor)?;
    update_location_times(current, &loc, atime, mtime, write_permission_suffices)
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
    let write_permission_suffices = times.is_null();
    let (atime, mtime) = if let Some(times) = times.nullable() {
        // SAFETY: `utimbuf` is #[repr(C)] with only integer fields;
        // any bit pattern is a valid value.
        let times = unsafe { times.vm_read_uninit(current)?.assume_init() };
        if times.actime < 0 || times.modtime < 0 {
            return Err(StarryError::InvalidInput);
        }
        let actime = u64::try_from(times.actime).map_err(|_| StarryError::InvalidInput)?;
        let modtime = u64::try_from(times.modtime).map_err(|_| StarryError::InvalidInput)?;
        (
            UtimeValue::Set(Duration::from_secs(actime)),
            UtimeValue::Set(Duration::from_secs(modtime)),
        )
    } else {
        (UtimeValue::Now, UtimeValue::Now)
    };
    update_times(
        current,
        AT_FDCWD,
        path,
        atime,
        mtime,
        0,
        write_permission_suffices,
    )?;
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_utimes(
    current: &UserTaskRef,
    path: *const c_char,
    times: *const [linux_raw_sys::general::timeval; 2],
) -> StarryResult<isize> {
    let write_permission_suffices = times.is_null();
    let (atime, mtime) = if let Some(times) = times.nullable() {
        // SAFETY: `timeval` is #[repr(C)] with only integer fields;
        // any bit pattern is a valid value.
        let [atime, mtime] = unsafe { times.vm_read_uninit(current)?.assume_init() };
        (
            UtimeValue::Set(atime.try_into_time_value()?),
            UtimeValue::Set(mtime.try_into_time_value()?),
        )
    } else {
        (UtimeValue::Now, UtimeValue::Now)
    };
    update_times(
        current,
        AT_FDCWD,
        path,
        atime,
        mtime,
        0,
        write_permission_suffices,
    )?;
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
    let is_futimens = path.is_null() && dirfd != AT_FDCWD;
    if is_futimens {
        flags |= AT_EMPTY_PATH;
    }
    fn utime_to_value(time: &timespec) -> StarryResult<UtimeValue> {
        match time.tv_nsec {
            val if val == UTIME_OMIT as _ => Ok(UtimeValue::Omit),
            val if val == UTIME_NOW as _ => Ok(UtimeValue::Now),
            _ => Ok(UtimeValue::Set(time.try_into_time_value()?)),
        }
    }

    let (atime, mtime, write_permission_suffices) = if let Some(times) = times.nullable() {
        // SAFETY: `timespec` is #[repr(C)] with only integer fields;
        // any bit pattern is a valid value.
        let [atime, mtime] = unsafe { times.vm_read_uninit(current)?.assume_init() };
        let write_permission_suffices =
            atime.tv_nsec == UTIME_NOW as _ && mtime.tv_nsec == UTIME_NOW as _;
        (
            utime_to_value(&atime)?,
            utime_to_value(&mtime)?,
            write_permission_suffices,
        )
    } else {
        (UtimeValue::Now, UtimeValue::Now, true)
    };
    if atime.is_omit() && mtime.is_omit() {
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
    if is_futimens && fd_is_path(dirfd) {
        return Err(StarryError::BadFileDescriptor);
    }
    let path = path
        .nullable()
        .map(|path| vm_load_path_string(current, path))
        .transpose()?;
    let cred = current.as_thread().cred();
    let loc = resolve_at(dirfd, path.as_deref(), flags, &cred)?
        .into_file()
        .ok_or(StarryError::BadFileDescriptor)?;

    update_location_times(current, &loc, atime, mtime, write_permission_suffices)?;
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
    let cred = current.as_thread().cred();
    let source = fs_snapshot(old_dirfd)?;
    // Two names relative to the same directory must see one cwd/root snapshot.
    let destination = if old_dirfd == new_dirfd {
        source.clone()
    } else {
        fs_snapshot(new_dirfd)?
    };
    source
        .rename_paths_with_effect(
            Path::new(&old_path),
            (&destination, Path::new(&new_path)),
            options,
            cred.as_ref(),
        )?
        .status?;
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

    fn unprivileged_cred(uid: u32, gid: u32) -> Cred {
        let mut cred = Cred::root();
        cred.uid = uid;
        cred.gid = gid;
        cred.euid = uid;
        cred.egid = gid;
        cred.suid = uid;
        cred.sgid = gid;
        cred.fsuid = uid;
        cred.fsgid = gid;
        cred.cap_permitted = 0;
        cred.cap_effective = 0;
        cred.cap_ambient = 0;
        cred
    }

    fn make_test_file(mode: u16, uid: u32, gid: u32) -> Location {
        let fs = axfs_backends::memory::tmpfs();
        let root = axfs_ng_vfs::Mountpoint::new_root(&fs).root_location();
        let loc = root
            .create(
                "target",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(mode), uid, gid),
            )
            .expect("create test file");
        loc.update_metadata(MetadataUpdate {
            atime: Some(Duration::from_secs(100)),
            mtime: Some(Duration::from_secs(200)),
            ..Default::default()
        })
        .expect("set baseline timestamps");
        loc
    }

    #[test]
    fn unprivileged_explicit_mtime_denied_before_writeback() {
        let loc = make_test_file(0o644, 0, 0);
        let cred = unprivileged_cred(1000, 1000);
        let calls = Cell::new(0usize);

        let err = update_location_times_with(
            &cred,
            &loc,
            UtimeValue::Set(Duration::from_secs(300)),
            UtimeValue::Set(Duration::from_secs(400)),
            false,
            |_| {
                calls.set(calls.get() + 1);
                Err(StarryError::Io)
            },
            || Duration::from_secs(999),
        )
        .unwrap_err();

        assert!(matches!(err, StarryError::OperationNotPermitted));
        assert_eq!(calls.get(), 0);
        let meta = loc.metadata().unwrap();
        assert_eq!(meta.atime, Duration::from_secs(100));
        assert_eq!(meta.mtime, Duration::from_secs(200));
    }

    #[test]
    fn unprivileged_utime_now_without_write_permission_denied_before_writeback() {
        let loc = make_test_file(0o644, 0, 0);
        let cred = unprivileged_cred(1000, 1000);
        let calls = Cell::new(0usize);

        let err = update_location_times_with(
            &cred,
            &loc,
            UtimeValue::Now,
            UtimeValue::Now,
            true,
            |_| {
                calls.set(calls.get() + 1);
                Err(StarryError::Io)
            },
            || Duration::from_secs(999),
        )
        .unwrap_err();

        assert!(matches!(err, StarryError::PermissionDenied));
        assert_eq!(calls.get(), 0);
        let meta = loc.metadata().unwrap();
        assert_eq!(meta.atime, Duration::from_secs(100));
        assert_eq!(meta.mtime, Duration::from_secs(200));
    }

    #[test]
    fn authorized_utime_runs_writeback_only_for_mtime_and_propagates_errors() {
        // Owner with mtime: Omit skips writeback and updates atime.
        let loc = make_test_file(0o644, 1000, 1000);
        let owner = unprivileged_cred(1000, 1000);
        let calls = Cell::new(0usize);
        update_location_times_with(
            &owner,
            &loc,
            UtimeValue::Set(Duration::from_secs(300)),
            UtimeValue::Omit,
            false,
            |_| {
                calls.set(calls.get() + 1);
                Ok(())
            },
            || Duration::from_secs(999),
        )
        .unwrap();
        assert_eq!(calls.get(), 0);
        let meta = loc.metadata().unwrap();
        assert_eq!(meta.atime, Duration::from_secs(300));
        assert_eq!(meta.mtime, Duration::from_secs(200));

        // Owner with mtime: Set invokes writeback once and updates metadata.
        update_location_times_with(
            &owner,
            &loc,
            UtimeValue::Set(Duration::from_secs(350)),
            UtimeValue::Set(Duration::from_secs(450)),
            false,
            |_| {
                calls.set(calls.get() + 1);
                Ok(())
            },
            || Duration::from_secs(999),
        )
        .unwrap();
        assert_eq!(calls.get(), 1);
        let meta = loc.metadata().unwrap();
        assert_eq!(meta.atime, Duration::from_secs(350));
        assert_eq!(meta.mtime, Duration::from_secs(450));

        // Non-owner with write permission + write_permission_suffices succeeds.
        let writable = make_test_file(0o666, 0, 0);
        let other = unprivileged_cred(1000, 1000);
        let writable_calls = Cell::new(0usize);
        update_location_times_with(
            &other,
            &writable,
            UtimeValue::Set(Duration::from_secs(500)),
            UtimeValue::Set(Duration::from_secs(600)),
            true,
            |_| {
                writable_calls.set(writable_calls.get() + 1);
                Ok(())
            },
            || Duration::from_secs(999),
        )
        .unwrap();
        assert_eq!(writable_calls.get(), 1);
        let meta = writable.metadata().unwrap();
        assert_eq!(meta.atime, Duration::from_secs(500));
        assert_eq!(meta.mtime, Duration::from_secs(600));

        // CAP_FOWNER propagates writeback failure without updating metadata.
        let root = Cred::root();
        let fail_calls = Cell::new(0usize);
        let err = update_location_times_with(
            &root,
            &loc,
            UtimeValue::Set(Duration::from_secs(700)),
            UtimeValue::Set(Duration::from_secs(800)),
            false,
            |_| {
                fail_calls.set(fail_calls.get() + 1);
                Err(StarryError::Io)
            },
            || Duration::from_secs(999),
        )
        .unwrap_err();
        assert!(matches!(err, StarryError::Io));
        assert_eq!(fail_calls.get(), 1);
        let meta = loc.metadata().unwrap();
        assert_eq!(meta.atime, Duration::from_secs(350));
        assert_eq!(meta.mtime, Duration::from_secs(450));
    }

    #[test]
    fn readonly_location_skips_writeback_and_preserves_permission_precedence() {
        let loc = make_test_file(0o644, 0, 0);
        loc.mountpoint().set_readonly(true).unwrap();

        // Authorized caller gets ReadOnlyFilesystem without calling writeback.
        let root = Cred::root();
        let calls = Cell::new(0usize);
        let err = update_location_times_with(
            &root,
            &loc,
            UtimeValue::Set(Duration::from_secs(300)),
            UtimeValue::Set(Duration::from_secs(400)),
            false,
            |_| {
                calls.set(calls.get() + 1);
                Ok(())
            },
            || Duration::from_secs(999),
        )
        .unwrap_err();
        assert!(matches!(err, StarryError::ReadOnlyFilesystem));
        assert_eq!(calls.get(), 0);

        // Read-only mount check precedes permission checks (Linux mnt_want_write),
        // returning EROFS and skipping writeback for unauthorized callers too.
        let cred = unprivileged_cred(1000, 1000);
        let err = update_location_times_with(
            &cred,
            &loc,
            UtimeValue::Set(Duration::from_secs(300)),
            UtimeValue::Set(Duration::from_secs(400)),
            false,
            |_| {
                calls.set(calls.get() + 1);
                Ok(())
            },
            || Duration::from_secs(999),
        )
        .unwrap_err();
        assert!(matches!(err, StarryError::ReadOnlyFilesystem));
        assert_eq!(calls.get(), 0);

        let err = update_location_times_with(
            &cred,
            &loc,
            UtimeValue::Now,
            UtimeValue::Now,
            true,
            |_| {
                calls.set(calls.get() + 1);
                Ok(())
            },
            || Duration::from_secs(999),
        )
        .unwrap_err();
        assert!(matches!(err, StarryError::ReadOnlyFilesystem));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn utime_now_samples_clock_once_after_writeback() {
        let loc = make_test_file(0o644, 1000, 1000);
        let owner = unprivileged_cred(1000, 1000);
        let writeback_done = Cell::new(false);
        let clock_calls = Cell::new(0usize);
        let sampled_after_writeback = Cell::new(false);

        update_location_times_with(
            &owner,
            &loc,
            UtimeValue::Now,
            UtimeValue::Now,
            true,
            |_| {
                assert_eq!(clock_calls.get(), 0);
                writeback_done.set(true);
                Ok(())
            },
            || {
                sampled_after_writeback.set(writeback_done.get());
                let call = clock_calls.get() + 1;
                clock_calls.set(call);
                Duration::from_secs(1000 + call as u64)
            },
        )
        .unwrap();

        assert!(writeback_done.get());
        assert!(sampled_after_writeback.get());
        assert_eq!(clock_calls.get(), 1);
        let meta = loc.metadata().unwrap();
        assert_eq!(meta.atime, Duration::from_secs(1001));
        assert_eq!(meta.mtime, Duration::from_secs(1001));
    }
}
