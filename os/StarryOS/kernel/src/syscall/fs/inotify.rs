use alloc::string::ToString;
use core::ffi::{c_char, c_int};

use axfs_ng_vfs::{AccessPolicy, NodePermission};
use linux_raw_sys::general::{
    AT_FDCWD, AT_SYMLINK_NOFOLLOW, IN_ALL_EVENTS, IN_CLOEXEC, IN_DONT_FOLLOW, IN_EXCL_UNLINK,
    IN_IGNORED, IN_ISDIR, IN_MASK_ADD, IN_MASK_CREATE, IN_NONBLOCK, IN_ONESHOT, IN_ONLYDIR,
    IN_Q_OVERFLOW, IN_UNMOUNT,
};

use super::PosixCredPolicy;
use crate::{
    StarryError, StarryResult,
    file::{
        FileLike, InodeKey, add_file_like, get_file_like, inotify::Inotify, resolve_at_checked,
    },
    mm::vm_load_path_string,
};

const ALL_INOTIFY_BITS: u32 = IN_ALL_EVENTS
    | IN_UNMOUNT
    | IN_Q_OVERFLOW
    | IN_IGNORED
    | IN_ONLYDIR
    | IN_DONT_FOLLOW
    | IN_EXCL_UNLINK
    | IN_MASK_ADD
    | IN_MASK_CREATE
    | IN_ISDIR
    | IN_ONESHOT;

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
    if (mask & !ALL_INOTIFY_BITS) != 0 || (mask & ALL_INOTIFY_BITS) == 0 {
        return Err(StarryError::InvalidInput);
    }

    let inotify = get_file_like(fd)?
        .downcast_arc::<Inotify>()
        .map_err(|_| StarryError::InvalidInput)?;

    if mask & IN_MASK_ADD != 0 && mask & IN_MASK_CREATE != 0 {
        return Err(StarryError::InvalidInput);
    }

    let path = vm_load_path_string(current, path)?;
    debug!("sys_inotify_add_watch <= fd: {fd}, path: {path}, mask: {mask}");

    let resolve_flags = if mask & IN_DONT_FOLLOW != 0 {
        AT_SYMLINK_NOFOLLOW
    } else {
        0
    };
    let cred = current.as_thread().cred();
    let access_policy = PosixCredPolicy(&cred);
    let loc = resolve_at_checked(AT_FDCWD, Some(&path), resolve_flags, |directory| {
        access_policy.check_access(directory, NodePermission::OTHER_EXEC)
    })?
        .into_file()
        .ok_or(StarryError::InvalidInput)?;
    if mask & IN_ONLYDIR != 0 {
        loc.check_is_dir()?;
    }
    // Linux inotify_find_inode() additionally requires MAY_READ on the target.
    access_policy.check_access(&loc, NodePermission::OTHER_READ)?;
    let inode = InodeKey::for_location(&loc);
    let resolved_path = loc
        .absolute_path()
        .map(|path| path.to_string())
        .unwrap_or_default();

    inotify
        .add_watch(inode, resolved_path, mask)
        .map(|wd| wd as isize)
}

pub fn sys_inotify_rm_watch(fd: c_int, wd: c_int) -> StarryResult<isize> {
    debug!("sys_inotify_rm_watch <= fd: {fd}, wd: {wd}");

    let inotify = get_file_like(fd)?
        .downcast_arc::<Inotify>()
        .map_err(|_| StarryError::InvalidInput)?;
    inotify.rm_watch(wd).map(|()| 0)
}
