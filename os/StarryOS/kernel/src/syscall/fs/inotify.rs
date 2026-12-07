use alloc::string::ToString;
use core::ffi::{c_char, c_int};

use axfs_ng_vfs::{AccessPolicy, NodePermission};
use linux_raw_sys::general::{
    AT_FDCWD, AT_SYMLINK_NOFOLLOW, IN_CLOEXEC, IN_DONT_FOLLOW, IN_MASK_ADD, IN_MASK_CREATE,
    IN_NONBLOCK, IN_ONLYDIR,
};

use crate::{
    StarryError, StarryResult,
    file::{
        FileLike, add_file_like, get_file_like,
        inotify::{ALL_INOTIFY_BITS, Inotify},
        resolve_at,
    },
    mm::vm_load_path_string,
};

pub fn sys_inotify_init1(flags: u32) -> StarryResult<isize> {
    debug!("sys_inotify_init1 <= flags: {flags}");

    let valid_flags = IN_CLOEXEC | IN_NONBLOCK;
    if flags & !valid_flags != 0 {
        return Err(StarryError::InvalidInput);
    }

    let inotify = Inotify::new();
    inotify.set_nonblocking(flags & IN_NONBLOCK != 0)?;
    add_file_like(inotify as _, flags & IN_CLOEXEC != 0).map(|fd| fd as _)
}

pub fn sys_inotify_add_watch(
    current: &crate::task::UserTaskRef,
    fd: c_int,
    path: *const c_char,
    mask: u32,
) -> crate::StarryResult<isize> {
    // Match Linux SYSCALL_DEFINE3(inotify_add_watch) validation order:
    // validate mask bits before resolving fd, then verify fd and flag conflicts
    // before touching the user pathname.
    if mask == 0 || (mask & !ALL_INOTIFY_BITS) != 0 {
        return Err(StarryError::InvalidInput);
    }

    let file = get_file_like(fd)?;
    if (mask & IN_MASK_ADD != 0) && (mask & IN_MASK_CREATE != 0) {
        return Err(StarryError::InvalidInput);
    }
    let inotify = file
        .downcast_arc::<Inotify>()
        .map_err(|_| StarryError::InvalidInput)?;

    let path = vm_load_path_string(current, path)?;
    debug!("sys_inotify_add_watch <= fd: {fd}, path: {path}, mask: {mask:#x}");

    let cred = current.as_thread().cred();
    let resolve_flags = if mask & IN_DONT_FOLLOW != 0 {
        AT_SYMLINK_NOFOLLOW
    } else {
        0
    };
    let location = resolve_at(AT_FDCWD, Some(&path), resolve_flags, &cred)?
        .into_file()
        .ok_or(StarryError::InvalidInput)?;
    if mask & IN_ONLYDIR != 0 {
        location.check_is_dir()?;
    }
    // Match Linux inotify_find_inode(): caller must have MAY_READ on the target.
    cred.check_access(&location, NodePermission::OTHER_READ)?;

    let resolved_path = location
        .absolute_path()
        .map(|path| path.to_string())
        .map_err(|_| StarryError::InvalidInput)?;

    inotify.add_watch(resolved_path, mask).map(|wd| wd as isize)
}

pub fn sys_inotify_rm_watch(fd: c_int, wd: c_int) -> StarryResult<isize> {
    debug!("sys_inotify_rm_watch <= fd: {fd}, wd: {wd}");

    let inotify = get_file_like(fd)?
        .downcast_arc::<Inotify>()
        .map_err(|_| StarryError::InvalidInput)?;
    inotify.rm_watch(wd).map(|()| 0)
}
