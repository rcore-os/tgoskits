use alloc::{sync::Arc, vec, vec::Vec};
use core::ffi::{c_char, c_int};

use ax_fs_ng::{
    file::{WriteAppendMode, WriteOptions, WriteSyncMode},
    vfs::{FileFlags, OpenOptions},
};
use ax_io::{IoBuf, Read, Seek, SeekFrom};
use axfs_ng_vfs::{
    DirectoryCursor, FileRangeOperation, NodePermission, NodeType, PreallocationMode,
};
use axpoll::{IoEvents, Pollable};
use linux_raw_sys::general::{
    __kernel_off_t, FALLOC_FL_COLLAPSE_RANGE, FALLOC_FL_INSERT_RANGE, FALLOC_FL_KEEP_SIZE,
    FALLOC_FL_PUNCH_HOLE, FALLOC_FL_ZERO_RANGE, O_PATH,
};

use super::memfd::memfd_checks_before_stream_write;
use crate::{
    Errno, StarryError, StarryResult,
    file::{Directory, File, FileLike, MountTableFile, Pipe, get_file_like, memfd::Memfd},
    ipc::mqueue::MqDescriptor,
    mm::{
        IoVec, IoVectorBuf, UserConstPtr, VmBytes, VmBytesMut, VmMutPtr, VmPtr, check_access,
        prepare_user_read, vm_load_path_string,
    },
    task::UserTaskRef,
};

/// Like `file_or_espipe`, but resolves from an already fetched descriptor and
/// verifies that the file descriptor is writable. Directories cannot be opened
/// for writing, so `IsADirectory` is reported as `BadFileDescriptor`.
fn file_or_espipe_write(file_like: &Arc<dyn FileLike>) -> StarryResult<Arc<File>> {
    let f = File::from_file_like(file_like).map_err(|e| match e {
        StarryError::IsADirectory | StarryError::BadFileDescriptor => {
            StarryError::BadFileDescriptor
        }
        _ => StarryError::from(Errno::ESPIPE),
    })?;
    let _ = f.inner().access(FileFlags::WRITE)?;
    Ok(f)
}

/// Resolve the regular-file backend for a positioned write.
///
/// Linux rejects nonseekable objects with `ESPIPE`, but a seekable file that
/// is not open for writing must report `EBADF` before user-buffer import. An
/// `O_PATH` description also reports `EBADF`, not `ESPIPE`: Linux's `fdget()`
/// drops `FMODE_PATH` descriptors before the positioned-write capability
/// check that would otherwise reject them with `ESPIPE`.
fn positioned_write_file(file_like: &Arc<dyn FileLike>) -> StarryResult<Arc<File>> {
    if file_like.open_flags() & O_PATH != 0 {
        return Err(StarryError::BadFileDescriptor);
    }
    if file_like.is::<Directory>() {
        return Err(StarryError::BadFileDescriptor);
    }
    let file = File::from_file_like(file_like).map_err(|_| StarryError::from(Errno::ESPIPE))?;
    file.validate_write_access()?;
    Ok(file)
}

/// Target resolved for a positioned read (`pread64` / `preadv2` with a
/// non-negative offset).
enum PositionedReadTarget<'a> {
    File(&'a File),
    Directory,
}

/// Resolve the backend for a positioned read.
///
/// Linux's `fdget()` rejects `O_PATH` (`FMODE_PATH`) descriptions before the
/// positioned capability check, so they report `EBADF` rather than `ESPIPE`.
/// A non-`O_PATH` directory keeps its own branch: a read-only directory is
/// `FMODE_PREAD | FMODE_READ` in Linux and is only rejected by the actual
/// read with `EISDIR`. Nonseekable objects (including both pipe endpoints)
/// report `ESPIPE`; the pipe write end must not run `validate_read_access`,
/// which would turn its positioned read into `EBADF`.
fn positioned_read_target(file_like: &Arc<dyn FileLike>) -> StarryResult<PositionedReadTarget<'_>> {
    if file_like.open_flags() & O_PATH != 0 {
        return Err(StarryError::BadFileDescriptor);
    }
    if let Some(file) = file_like.downcast_ref::<File>() {
        file.validate_read_access()?;
        Ok(PositionedReadTarget::File(file))
    } else if let Some(memfd) = file_like.downcast_ref::<Memfd>() {
        memfd.inner().as_ref().validate_read_access()?;
        Ok(PositionedReadTarget::File(memfd.inner().as_ref()))
    } else if let Some(mount_table) = file_like.downcast_ref::<MountTableFile>() {
        mount_table.inner().as_ref().validate_read_access()?;
        Ok(PositionedReadTarget::File(mount_table.inner().as_ref()))
    } else if file_like.is::<Directory>() {
        Ok(PositionedReadTarget::Directory)
    } else {
        Err(StarryError::from(Errno::ESPIPE))
    }
}

fn offset_from_hilo(pos_l: __kernel_off_t, _pos_h: usize) -> __kernel_off_t {
    #[cfg(target_pointer_width = "32")]
    {
        let offset = ((_pos_h as u64) << 32) | (pos_l as u32 as u64);
        offset as i64 as __kernel_off_t
    }

    #[cfg(target_pointer_width = "64")]
    {
        pos_l
    }
}

fn do_stream_readv(
    current: &UserTaskRef,
    file_like: Arc<dyn FileLike>,
    iov: *const IoVec,
    iovcnt: usize,
    flags: Option<u32>,
) -> StarryResult<isize> {
    file_like.validate_read_access()?;
    let destination = IoVectorBuf::new(current, iov, iovcnt)?;
    file_like.validate_vectored_io(destination.byte_len())?;
    if destination.byte_len() == 0 {
        return Ok(0);
    }
    let file = File::from_file_like(&file_like).ok();
    let mut cursor = file.as_ref().and_then(|f| f.inner().lock_cursor());
    if let (Some(file), Some(reader)) = (&file, &cursor)
        && !file.inner().location().node_type().is_device()
    {
        check_positioned_range(reader.position(), destination.byte_len())?;
    }
    if let Some(flags) = flags {
        validate_rwf_flags(flags)?;
    }
    if let (Some(file), Some(reader)) = (&file, cursor.as_mut()) {
        return file
            .read_with_cursor(&mut destination.into_io(), Some(reader))
            .map(|n| n as _);
    }
    file_like.read(&mut destination.into_io()).map(|n| n as _)
}

fn do_stream_writev(
    current: &UserTaskRef,
    file_like: Arc<dyn FileLike>,
    iov: *const IoVec,
    iovcnt: usize,
    flags: Option<u32>,
) -> StarryResult<isize> {
    file_like.validate_write_access()?;
    // Check length invariants (e.g. eventfd count) before importing segment
    // data, so a count error (EINVAL) takes precedence over a bad segment
    // pointer (EFAULT), matching Linux vfs_writev / eventfd_write ordering.
    let source = IoVectorBuf::new_with_len_validator(current, iov, iovcnt, |len| {
        if len == 0 {
            Ok(())
        } else {
            file_like.validate_write_len(len)
        }
    })?;
    file_like.validate_vectored_io(source.byte_len())?;
    if source.byte_len() == 0 {
        return Ok(0);
    }
    let file = File::from_file_like(&file_like).ok();
    let mut cursor = file.as_ref().and_then(|file| file.inner().lock_cursor());
    if let (Some(file), Some(writer)) = (&file, &cursor)
        && !file.inner().location().node_type().is_device()
    {
        check_positioned_range(writer.position(), source.byte_len())?;
    }
    if let Some(flags) = flags {
        validate_rwf_flags(flags)?;
    }
    let options = flags.map(write_options_from_rwf).unwrap_or_default();
    if let Some(pipe) = file_like.downcast_ref::<Pipe>() {
        // Pipe writes account for committed chunks before reporting copy faults.
        // Let available capacity bound user-memory access, including fault-in.
        return pipe.write(&mut source.into_io()).map(|n| n as _);
    }
    if let Some(file) = &file {
        file.check_write_seal()?;
        let data = copy_user_iov_read_buf(source)?;
        let n = file.write_with_cursor_options(&mut data.as_slice(), cursor.as_mut(), options)?;
        return Ok(n as _);
    }
    // Other backends still require a stable payload before publishing state.
    let data = copy_user_iov_read_buf(source)?;
    file_like.write(&mut data.as_slice()).map(|n| n as _)
}

/// Read data from the file indicated by `fd`.
///
/// Return the read size if success.
pub fn sys_read(current: &UserTaskRef, fd: i32, buf: *mut u8, len: usize) -> StarryResult<isize> {
    debug!("sys_read <= fd: {fd}, buf: {buf:p}, len: {len}");
    let f = get_file_like(fd)?;
    f.validate_read_access()?;
    Ok(f.read(&mut VmBytesMut::new(current, buf, len))? as _)
}

pub fn sys_readv(
    current: &UserTaskRef,
    fd: i32,
    iov: *const IoVec,
    iovcnt: usize,
) -> StarryResult<isize> {
    debug!("sys_readv <= fd: {fd}, iovcnt: {iovcnt}");
    let f = get_file_like(fd)?;
    do_stream_readv(current, f, iov, iovcnt, None)
}

/// Write data to the file indicated by `fd`.
///
/// Return the written size if success.
pub fn sys_write(current: &UserTaskRef, fd: i32, buf: *mut u8, len: usize) -> StarryResult<isize> {
    debug!("sys_write <= fd: {fd}, buf: {buf:p}, len: {len}");
    let file_like = get_file_like(fd)?;
    file_like.validate_write_access()?;
    file_like.validate_write_len(len)?;
    if len != 0 {
        check_access(buf as usize, len)?;
    }
    Ok(file_like.write(&mut VmBytes::new(current, buf.cast_const(), len))? as _)
}

pub fn sys_writev(
    current: &UserTaskRef,
    fd: i32,
    iov: *const IoVec,
    iovcnt: usize,
) -> StarryResult<isize> {
    debug!("sys_writev <= fd: {fd}, iovcnt: {iovcnt}");
    let file_like = get_file_like(fd)?;
    do_stream_writev(current, file_like, iov, iovcnt, None)
}

pub fn sys_lseek(fd: c_int, offset: __kernel_off_t, whence: c_int) -> StarryResult<isize> {
    debug!("sys_lseek <= {fd} {offset} {whence}");
    let any_file = get_file_like(fd)?;
    let pos = match whence {
        0 => {
            if offset < 0 {
                return Err(StarryError::InvalidInput);
            }
            SeekFrom::Start(offset as _)
        }
        1 => SeekFrom::Current(offset as _),
        2 => SeekFrom::End(offset as _),
        _ => return Err(StarryError::InvalidInput),
    };

    if let Ok(f) = File::from_file_like(&any_file) {
        let off = f.inner().seek(pos)?;
        return Ok(off as _);
    }

    if let Ok(mq) = any_file.clone().downcast_arc::<MqDescriptor>() {
        return Ok(mq.seek_status(pos)? as _);
    }

    if let Ok(d) = any_file.clone().downcast_arc::<Directory>() {
        let mut position = d.position.lock();
        let new_pos = match pos {
            SeekFrom::Start(pos) => pos,
            SeekFrom::End(delta) => d
                .inner()
                .directory_end_cursor()?
                .offset()
                .checked_add_signed(delta)
                .ok_or(StarryError::InvalidInput)?,
            SeekFrom::Current(delta) => position
                .cursor
                .offset()
                .checked_add_signed(delta)
                .ok_or(StarryError::InvalidInput)?,
        };
        if new_pos > i64::MAX as u64 {
            return Err(StarryError::InvalidInput);
        }
        position.cursor = DirectoryCursor::new(new_pos);
        position.read_state = None;
        return Ok(new_pos as _);
    }

    Ok(any_file.seek(pos)? as _)
}

pub fn sys_truncate(
    current: &UserTaskRef,
    path: *const c_char,
    length: __kernel_off_t,
) -> StarryResult<isize> {
    let path = vm_load_path_string(current, path)?;
    debug!("sys_truncate <= {path:?} {length}");
    if path.is_empty() {
        return Err(StarryError::from(Errno::ENOENT));
    }
    if length < 0 {
        return Err(StarryError::InvalidInput);
    }
    let cred = current.as_thread().cred();
    let location =
        crate::file::current_fs_snapshot().resolve_checked(&path, |dir| cred.check_search(dir))?;
    if location.node_type() == axfs_ng_vfs::NodeType::Directory {
        return Err(StarryError::IsADirectory);
    }
    if location.node_type() != axfs_ng_vfs::NodeType::RegularFile {
        return Err(StarryError::InvalidInput);
    }
    if location.is_readonly() {
        return Err(StarryError::ReadOnlyFilesystem);
    }
    if (length as u64) > u32::MAX as u64 * 4096 {
        return Err(StarryError::from(Errno::EFBIG));
    }
    axfs_ng_vfs::AccessPolicy::check_access(cred.as_ref(), &location, NodePermission::OTHER_WRITE)?;
    // Linux checks write permission before acquiring inode write access.
    let file = OpenOptions::new()
        .write(true)
        .open_loc(location)?
        .into_file()?;
    file.set_len(length as _)?;
    Ok(0)
}

pub fn sys_ftruncate(fd: c_int, length: __kernel_off_t) -> StarryResult<isize> {
    debug!("sys_ftruncate <= {fd} {length}");
    if length < 0 {
        return Err(StarryError::InvalidInput);
    }
    let f_like = get_file_like(fd)?;
    if f_like.open_flags() & O_PATH != 0 {
        return Err(StarryError::BadFileDescriptor);
    }
    let f = File::from_file_like(&f_like).map_err(|e| {
        if matches!(e, StarryError::IsADirectory) {
            StarryError::from(Errno::EINVAL)
        } else {
            e
        }
    })?;
    // O_PATH handles do not permit file operations and must report EBADF
    // before length validation. Other non-path files opened read-only report
    // EINVAL on Linux.
    if f.inner().is_path() {
        return Err(StarryError::BadFileDescriptor);
    }
    if !f.inner().flags().contains(FileFlags::WRITE) {
        return Err(StarryError::from(Errno::EINVAL));
    }
    if let Some(memfd) = Memfd::from_ax_file(f.inner()) {
        memfd.set_len_sealed(f.inner(), length as u64)?;
        return Ok(0);
    }
    if (length as u64) > u32::MAX as u64 * 4096 {
        return Err(StarryError::from(Errno::EFBIG));
    }
    f.inner().access(FileFlags::WRITE)?.set_len(length as _)?;
    Ok(0)
}

pub fn sys_fallocate(
    fd: c_int,
    mode: u32,
    offset: __kernel_off_t,
    len: __kernel_off_t,
) -> StarryResult<isize> {
    debug!("sys_fallocate <= fd: {fd}, mode: {mode}, offset: {offset}, len: {len}");
    // Linux resolves the descriptor before entering vfs_fallocate, but range
    // and mode checks precede write access and inode-type checks after that.
    let f_like = get_file_like(fd)?;
    if offset < 0 || len <= 0 {
        return Err(StarryError::InvalidInput);
    }
    let keep_size = mode & FALLOC_FL_KEEP_SIZE != 0;
    let operation = mode & !FALLOC_FL_KEEP_SIZE;
    let supported_mode = operation == 0
        || operation == FALLOC_FL_ZERO_RANGE
        || operation == FALLOC_FL_PUNCH_HOLE && keep_size
        || operation == FALLOC_FL_COLLAPSE_RANGE && !keep_size
        || operation == FALLOC_FL_INSERT_RANGE && !keep_size;
    if !supported_mode {
        return Err(StarryError::OperationNotSupported);
    }
    let f = file_or_espipe_write(&f_like)?;
    if let Some(memfd) = Memfd::from_ax_file(f.inner()) {
        memfd.fallocate_sealed(f.inner(), operation, offset as u64, len as u64, keep_size)?;
        return Ok(0);
    }
    let end = (offset as u64)
        .checked_add(len as u64)
        .ok_or(StarryError::from(Errno::EFBIG))?;
    // Reject sizes beyond what ext4 can represent (u32 block numbers × 4 KiB blocks).
    if end > u32::MAX as u64 * 4096 {
        return Err(StarryError::from(Errno::EFBIG));
    }
    let inner = f.inner();
    let file = inner.access(FileFlags::WRITE)?;
    let old_len = file.location().len()?;
    let new_len = match operation {
        FALLOC_FL_COLLAPSE_RANGE => old_len
            .checked_sub(len as u64)
            .ok_or(StarryError::InvalidInput)?,
        FALLOC_FL_INSERT_RANGE => old_len
            .checked_add(len as u64)
            .ok_or(StarryError::from(Errno::EFBIG))?,
        _ if keep_size => old_len,
        _ => old_len.max(end),
    };
    if new_len > u32::MAX as u64 * 4096 {
        return Err(StarryError::from(Errno::EFBIG));
    }

    match operation {
        0 => {
            let mode = if keep_size {
                PreallocationMode::KeepSize
            } else {
                PreallocationMode::ExtendSize
            };
            file.preallocate(offset as u64, len as u64, mode)?;
        }
        FALLOC_FL_ZERO_RANGE => {
            let mode = if keep_size {
                PreallocationMode::KeepSize
            } else {
                PreallocationMode::ExtendSize
            };
            file.operate_range(
                offset as u64,
                len as u64,
                FileRangeOperation::ZeroRange(mode),
            )?;
        }
        FALLOC_FL_PUNCH_HOLE => {
            file.operate_range(offset as u64, len as u64, FileRangeOperation::PunchHole)?;
        }
        FALLOC_FL_COLLAPSE_RANGE => {
            file.operate_range(offset as u64, len as u64, FileRangeOperation::CollapseRange)?;
        }
        FALLOC_FL_INSERT_RANGE => {
            file.operate_range(offset as u64, len as u64, FileRangeOperation::InsertRange)?;
        }
        _ => unreachable!(),
    }
    Ok(0)
}

pub fn sys_fsync(fd: c_int) -> StarryResult<isize> {
    debug!("sys_fsync <= {fd}");
    let any_file = get_file_like(fd)?;
    if let Ok(memfd) = any_file.clone().downcast_arc::<Memfd>() {
        // Linux treats memfd as a regular file for fsync: a successful
        // no-op (the contents are already in memory). Forward to the
        // inner File so any future backing-store changes still hook
        // through one path.
        memfd.inner().inner().sync(false)?;
        return Ok(0);
    }
    if let Ok(f) = any_file.clone().downcast_arc::<File>() {
        f.inner().sync(false)?;
        return Ok(0);
    } else if let Ok(d) = any_file.downcast_arc::<Directory>() {
        d.inner().sync(false)?;
        return Ok(0);
    }
    Err(StarryError::from(Errno::EINVAL))
}

pub fn sys_fdatasync(fd: c_int) -> StarryResult<isize> {
    debug!("sys_fdatasync <= {fd}");
    let any_file = get_file_like(fd)?;
    if let Ok(memfd) = any_file.clone().downcast_arc::<Memfd>() {
        memfd.inner().inner().sync(true)?;
        return Ok(0);
    }
    if let Ok(f) = any_file.clone().downcast_arc::<File>() {
        f.inner().sync(true)?;
        return Ok(0);
    } else if let Ok(d) = any_file.downcast_arc::<Directory>() {
        d.inner().sync(true)?;
        return Ok(0);
    }
    Err(StarryError::from(Errno::EINVAL))
}

pub fn sys_sync_file_range(fd: c_int, offset: i64, nbytes: i64, flags: u32) -> StarryResult<isize> {
    debug!("sys_sync_file_range <= fd: {fd}, flags: {flags:#x}");
    const SYNC_FILE_RANGE_WAIT_BEFORE: u32 = 1;
    const SYNC_FILE_RANGE_WRITE: u32 = 2;
    const SYNC_FILE_RANGE_WAIT_AFTER: u32 = 4;
    const SYNC_FILE_RANGE_ALL: u32 =
        SYNC_FILE_RANGE_WAIT_BEFORE | SYNC_FILE_RANGE_WRITE | SYNC_FILE_RANGE_WAIT_AFTER;
    // Linux resolves the descriptor before validating range arguments and
    // flags, so an invalid descriptor takes precedence over EINVAL.
    let any = get_file_like(fd)?;
    if offset < 0 || nbytes < 0 || offset.checked_add(nbytes).is_none() {
        return Err(StarryError::from(Errno::EINVAL));
    }
    if (flags & !SYNC_FILE_RANGE_ALL) != 0 {
        return Err(StarryError::from(Errno::EINVAL));
    }
    // A VFS File can also wrap a character device such as /dev/null.
    let supports_range = match any.downcast_ref::<File>() {
        Some(file) => matches!(
            file.inner().location().node_type(),
            NodeType::RegularFile | NodeType::BlockDevice
        ),
        None => any.downcast_ref::<Directory>().is_some() || any.downcast_ref::<Memfd>().is_some(),
    };
    if !supports_range {
        return Err(StarryError::from(Errno::ESPIPE));
    }

    // Range writeback is not implemented yet.
    Ok(0)
}

pub fn sys_fadvise64(
    fd: c_int,
    offset: __kernel_off_t,
    len: __kernel_off_t,
    advice: u32,
) -> StarryResult<isize> {
    debug!("sys_fadvise64 <= fd: {fd}, offset: {offset}, len: {len}, advice: {advice}");
    // Like Linux fdget(), reject path-only descriptors before checking
    // the file type or advice.
    let f = get_file_like(fd)?;
    if f.open_flags() & O_PATH != 0 {
        return Err(StarryError::BadFileDescriptor);
    }
    if f.downcast_ref::<File>().is_none()
        && f.downcast_ref::<Directory>().is_none()
        && f.downcast_ref::<Memfd>().is_none()
    {
        return Err(StarryError::from(Errno::ESPIPE));
    }
    if len < 0 {
        return Err(StarryError::InvalidInput);
    }
    if advice > 5 {
        return Err(StarryError::InvalidInput);
    }
    Ok(0)
}

pub fn sys_pread64(
    current: &UserTaskRef,
    fd: c_int,
    buf: *mut u8,
    len: usize,
    offset: __kernel_off_t,
) -> StarryResult<isize> {
    // Linux validates the signed offset before resolving the descriptor.  In
    // particular, pread64(-1, ..., -1) returns EINVAL rather than EBADF.
    if offset < 0 {
        return Err(StarryError::InvalidInput);
    }
    // Resolve the descriptor once. O_PATH descriptions, a write-only regular
    // file, and nonseekable objects are decided here before the user buffer.
    let file_like = get_file_like(fd)?;
    match positioned_read_target(&file_like)? {
        PositionedReadTarget::File(file) => {
            // Read mode precedes the user buffer so a write-only descriptor
            // reports EBADF even for a zero-length read.
            check_user_address_ceiling(buf as usize, 0)?;
            if len == 0 {
                return Ok(0);
            }
            check_access(buf as usize, len)?;
            check_positioned_range(offset as u64, len)?;
            let read = file
                .inner()
                .read_at(VmBytesMut::new(current, buf, len), offset as _)?;
            Ok(read as _)
        }
        PositionedReadTarget::Directory => {
            // A read-only directory passes the access checks and only fails
            // the actual read with EISDIR. The user buffer must still lie
            // inside the user address space, and the offset range is checked
            // for a non-zero length.
            check_user_address_ceiling(buf as usize, len)?;
            if len > 0 {
                check_positioned_range(offset as u64, len)?;
            }
            Err(StarryError::IsADirectory)
        }
    }
}

pub fn sys_pwrite64(
    current: &UserTaskRef,
    fd: c_int,
    buf: *const u8,
    len: usize,
    offset: __kernel_off_t,
) -> StarryResult<isize> {
    // Linux validates the signed offset before resolving the descriptor
    // (pwrite64 returns EINVAL for a negative offset even on a bad,
    // read-only, or nonseekable descriptor).
    if offset < 0 {
        return Err(StarryError::InvalidInput);
    }
    // Resolve the descriptor once. `positioned_write_file` distinguishes a
    // nonseekable object (ESPIPE) from a directory / O_PATH / read-only
    // description (EBADF) before any user-buffer access. O_PATH reports EBADF
    // rather than ESPIPE because Linux's fdget() rejects the FMODE_PATH
    // description before its positioned-write capability check.
    let file_like = get_file_like(fd)?;
    let file = positioned_write_file(&file_like)?;
    check_user_address_ceiling(buf as usize, 0)?;
    if len == 0 {
        // Linux: 0-byte pwrite is a no-op and must not fail with F_SEAL_WRITE.
        return Ok(0);
    }
    check_access(buf as usize, len)?;
    check_positioned_range(offset as u64, len)?;
    // F_SEAL_WRITE/F_SEAL_FUTURE_WRITE reject before importing user data,
    // matching sys_pwritev2 and Linux's EPERM-after-address-check order.
    file.check_write_seal()?;
    let data = copy_user_read_buf(current, buf, len)?;
    Ok(file.write_at_with_options(data.as_slice(), offset as u64, WriteOptions::default())? as _)
}

pub fn sys_preadv(
    current: &UserTaskRef,
    fd: c_int,
    iov: *const IoVec,
    iovcnt: usize,
    pos_l: __kernel_off_t,
    pos_h: usize,
) -> StarryResult<isize> {
    let offset = offset_from_hilo(pos_l, pos_h);
    // preadv (unlike preadv2) does not accept offset=-1; reject negative offsets.
    if offset < 0 {
        return Err(StarryError::InvalidInput);
    }
    sys_preadv2(current, fd, iov, iovcnt, offset, 0, 0)
}

pub fn sys_pwritev(
    current: &UserTaskRef,
    fd: c_int,
    iov: *const IoVec,
    iovcnt: usize,
    pos_l: __kernel_off_t,
    pos_h: usize,
) -> StarryResult<isize> {
    let offset = offset_from_hilo(pos_l, pos_h);
    // pwritev (unlike pwritev2) does not accept offset=-1; reject negative offsets.
    if offset < 0 {
        return Err(StarryError::InvalidInput);
    }
    sys_pwritev2(current, fd, iov, iovcnt, offset, 0, 0)
}

// RWF_* flags shared by preadv2/pwritev2 (uapi/linux/fs.h).
const RWF_HIPRI: u32 = 0x01;
const RWF_DSYNC: u32 = 0x02;
const RWF_SYNC: u32 = 0x04;
const RWF_NOWAIT: u32 = 0x08;
const RWF_APPEND: u32 = 0x10;
const RWF_NOAPPEND: u32 = 0x20;

/// Validate preadv2/pwritev2 flags.
///
/// Linux accepts HIPRI, DSYNC, SYNC, APPEND and NOAPPEND from the generic
/// read/write paths (APPEND and NOAPPEND affect only writes; HIPRI and the
/// read-path flags are tolerated no-ops here, while DSYNC/SYNC trigger a
/// sync of the file backend after a non-empty write). RWF_NOWAIT is a
/// per-call request that Linux honors only for files marked FMODE_NOWAIT;
/// Starry has no per-call nonblocking I/O, so it is rejected with
/// EOPNOTSUPP together with unknown bits; the contradictory APPEND|NOAPPEND
/// pair is EINVAL, matching kiocb_set_rw_flags.
fn validate_rwf_flags(flags: u32) -> StarryResult<()> {
    let supported = RWF_HIPRI | RWF_DSYNC | RWF_SYNC | RWF_NOWAIT | RWF_APPEND | RWF_NOAPPEND;
    if flags & !supported != 0 || flags & RWF_NOWAIT != 0 {
        return Err(StarryError::OperationNotSupported);
    }
    if flags & RWF_APPEND != 0 && flags & RWF_NOAPPEND != 0 {
        return Err(StarryError::InvalidInput);
    }
    Ok(())
}

/// Resolves the write options for one pwritev2 call from its RWF flags.
/// Inherit leaves the O_APPEND decision to the writer at execution time.
/// The APPEND|NOAPPEND pair is rejected by `validate_rwf_flags` first.
fn write_options_from_rwf(flags: u32) -> WriteOptions {
    let append = if flags & RWF_APPEND != 0 {
        WriteAppendMode::Force
    } else if flags & RWF_NOAPPEND != 0 {
        WriteAppendMode::Disable
    } else {
        WriteAppendMode::Inherit
    };
    let sync = if flags & RWF_SYNC != 0 {
        WriteSyncMode::Full
    } else if flags & RWF_DSYNC != 0 {
        WriteSyncMode::Data
    } else {
        WriteSyncMode::None
    };
    WriteOptions { append, sync }
}

/// Rejects a positioned read/write whose end exceeds the signed file offset
/// range, matching Linux's `offset + len` overflow check before any append
/// relocation or seal decision.
fn check_positioned_range(offset: u64, len: usize) -> StarryResult<()> {
    let end = offset
        .checked_add(len as u64)
        .ok_or(StarryError::InvalidInput)?;
    if end > i64::MAX as u64 {
        return Err(StarryError::InvalidInput);
    }
    Ok(())
}

/// Ensures a user buffer range lies below the userspace address ceiling.
fn check_user_address_ceiling(start: usize, len: usize) -> StarryResult<()> {
    let end = crate::mm::UserVirtualAddressLayout::platform_default()?
        .range()
        .end
        .as_usize();
    if start >= end || end - start < len {
        return Err(StarryError::from(Errno::EFAULT));
    }
    Ok(())
}

pub fn sys_preadv2(
    current: &UserTaskRef,
    fd: c_int,
    iov: *const IoVec,
    iovcnt: usize,
    pos_l: __kernel_off_t,
    pos_h: usize,
    flags: u32,
) -> StarryResult<isize> {
    let offset = offset_from_hilo(pos_l, pos_h);
    debug!("sys_preadv2 <= fd: {fd}, iovcnt: {iovcnt}, offset: {offset}, flags: {flags}");
    // Linux do_preadv rejects offsets below -1 before resolving the
    // descriptor; offset -1 routes through stream readv.
    if offset < -1 {
        return Err(StarryError::InvalidInput);
    }
    if offset == -1 {
        // offset == -1: use current file position (like readv)
        let file_like = get_file_like(fd)?;
        do_stream_readv(current, file_like, iov, iovcnt, Some(flags))
    } else {
        // Resolve the descriptor once and reject O_PATH / nonseekable objects
        // before importing the iovec; a read-only directory then follows the
        // shared positioned-read order and fails the actual read with EISDIR.
        let file_like = get_file_like(fd)?;
        let target = positioned_read_target(&file_like)?;
        let destination = IoVectorBuf::new(current, iov, iovcnt)?;
        if destination.byte_len() == 0 {
            return Ok(0);
        }
        check_positioned_range(offset as u64, destination.byte_len())?;
        validate_rwf_flags(flags)?;
        match target {
            PositionedReadTarget::File(file) => Ok(file
                .inner()
                .read_at(destination.into_io(), offset as _)
                .map(|n| n as _)?),
            PositionedReadTarget::Directory => Err(StarryError::IsADirectory),
        }
    }
}

pub fn sys_pwritev2(
    current: &UserTaskRef,
    fd: c_int,
    iov: *const IoVec,
    iovcnt: usize,
    pos_l: __kernel_off_t,
    pos_h: usize,
    flags: u32,
) -> StarryResult<isize> {
    let offset = offset_from_hilo(pos_l, pos_h);
    debug!("sys_pwritev2 <= fd: {fd}, iovcnt: {iovcnt}, offset: {offset}, flags: {flags}");
    // Linux do_pwritev rejects offsets below -1 before resolving the
    // descriptor; offset -1 routes through stream writev.
    if offset < -1 {
        return Err(StarryError::InvalidInput);
    }
    let file_like = get_file_like(fd)?;
    if offset == -1 {
        // offset == -1: use current file position (like writev)
        do_stream_writev(current, file_like, iov, iovcnt, Some(flags))
    } else {
        let file = positioned_write_file(&file_like)?;
        let source = IoVectorBuf::new(current, iov, iovcnt)?;
        if source.byte_len() == 0 {
            return Ok(0);
        }
        check_positioned_range(offset as u64, source.byte_len())?;
        validate_rwf_flags(flags)?;
        file.check_write_seal()?;
        let data = copy_user_iov_read_buf(source)?;
        file.write_at_with_options(
            data.as_slice(),
            offset as u64,
            write_options_from_rwf(flags),
        )
        .map(|n| n as _)
    }
}

fn copy_user_read_buf(current: &UserTaskRef, buf: *const u8, len: usize) -> StarryResult<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    prepare_user_read(current, buf as usize, len)?;
    UserConstPtr::<u8>::from(buf).read_slice(current, len)
}

fn copy_user_iov_read_buf(source: IoVectorBuf<'_>) -> StarryResult<Vec<u8>> {
    source.prepare_read()?;
    let mut src = source.into_io();
    let len = src.remaining();
    let mut data = Vec::new();
    data.try_reserve_exact(len)
        .map_err(|_| StarryError::NoMemory)?;
    data.resize(len, 0);
    src.read_exact(&mut data)?;
    Ok(data)
}

/// Input side of an in-kernel file transfer.
enum SendFileSource<'a> {
    /// A regular file whose position must stay owned until the write completes.
    Implicit(Arc<File>),
    Pipe(Arc<Pipe>),
    Direct(Arc<dyn FileLike>),
    Offset {
        file: Arc<File>,
        position: &'a mut u64,
        /// Some callers copy the position out as each chunk is written.
        writeback: Option<*mut u64>,
    },
}

/// Output side of an in-kernel file transfer.
enum SendFileDestination {
    Direct(Arc<dyn FileLike>),
    /// `*mut u64` is the user offset pointer; the `u64` is the kernel file position (not written
    /// back to userspace until a corresponding destination write succeeds).
    Offset {
        file: Arc<File>,
        user: *mut u64,
        pos: u64,
    },
}

/// Build the output-only representation for sendfile / copy_file_range /
/// splice with an explicit offset.
fn send_offset_out(
    fl: &Arc<dyn FileLike>,
    user: *mut u64,
    pos: u64,
) -> StarryResult<SendFileDestination> {
    let file = File::from_file_like(fl)?;
    Ok(SendFileDestination::Offset { file, user, pos })
}

impl SendFileSource<'_> {
    fn has_data(&self) -> bool {
        match self {
            SendFileSource::Direct(file) => file.poll(),
            SendFileSource::Pipe(pipe) => pipe.poll(),
            SendFileSource::Implicit(file) | SendFileSource::Offset { file, .. } => file.poll(),
        }
        .contains(IoEvents::IN)
    }

    fn transfer_chunk(
        &mut self,
        current: &UserTaskRef,
        dst: &mut SendFileDestination,
        mode: &TransferMode,
        buf: &mut [u8],
        already_transferred: bool,
    ) -> StarryResult<(usize, usize)> {
        let nonblock = matches!(mode, TransferMode::Splice { nonblock: true });
        let dst_pipe = match dst {
            SendFileDestination::Direct(out) if nonblock || matches!(self, Self::Pipe(_)) => {
                Arc::clone(out).downcast_arc::<Pipe>().ok()
            }
            _ => None,
        };
        let read = match self {
            Self::Pipe(pipe) => {
                let mut handoff: Option<&Pipe> = None;
                loop {
                    // Do not sleep on the source pipe while holding a writer wake for `out`.
                    let read = match pipe.reserve_front(buf, nonblock || handoff.is_some()) {
                        Ok(n @ 1..) => n,
                        result => {
                            if let Some(out) = handoff.take() {
                                out.finish_writer_handoff();
                                if matches!(result, Err(StarryError::WouldBlock)) {
                                    continue;
                                }
                            }
                            return result.map(|_| (0, 0));
                        }
                    };
                    let result = match &dst_pipe {
                        Some(out) => out.try_write(&buf[..read], handoff.is_some()),
                        None => dst.write(current, &buf[..read]),
                    };
                    let written = result.as_ref().copied().unwrap_or(0);
                    pipe.put_back_front(&buf[written..read]);
                    if let Some(out) = &dst_pipe
                        && matches!(result, Err(StarryError::WouldBlock))
                        && !nonblock
                        && !out.nonblocking()
                        && !already_transferred
                    {
                        out.wait_writable()?;
                        handoff = Some(out);
                        continue;
                    }
                    return result.map(|n| (read, n));
                }
            }
            Self::Implicit(input) => {
                let SendFileDestination::Direct(output) = dst else {
                    return input
                        .inner()
                        .transfer_chunk(None, buf, |data, _| dst.write(current, data));
                };
                // Only file-backed outputs own an ax-fs-ng cursor. Keep the
                // wrapper for pipe/socket I/O and memfd seal enforcement.
                let target = File::from_file_like(output).ok();
                return input.inner().transfer_chunk(
                    target.as_ref().map(|target| target.inner()),
                    buf,
                    |mut data, writer| {
                        if let Some(out) = &dst_pipe {
                            return out.try_write(data, false);
                        }
                        memfd_checks_before_stream_write(output, data.len() as u64)?;
                        match (writer, target.as_ref()) {
                            (Some(writer), Some(target)) => target.write_with_cursor_options(
                                &mut data,
                                Some(writer),
                                WriteOptions::default(),
                            ),
                            (None, _) => output.write(&mut data),
                            (Some(_), None) => Err(StarryError::InvalidInput),
                        }
                    },
                );
            }
            Self::Direct(file) => {
                if let Some(out) = &dst_pipe
                    && !out.poll().intersects(IoEvents::OUT | IoEvents::ERR)
                {
                    return Err(StarryError::WouldBlock);
                }
                let mut remaining = &mut *buf;
                file.read(&mut remaining)?
            }
            Self::Offset { file, position, .. } => {
                if matches!(mode, TransferMode::Sendfile) {
                    file.inner().read_for_io(&mut *buf, **position)?
                } else {
                    file.inner().read_at(&mut *buf, **position)?
                }
            }
        };
        if read == 0 {
            return Ok((0, 0));
        }
        if let Some(out) = dst_pipe {
            return Ok((read, out.try_write(&buf[..read], false)?));
        }
        Ok((read, dst.write(current, &buf[..read])?))
    }
}

impl SendFileDestination {
    fn write(&mut self, current: &UserTaskRef, mut buf: &[u8]) -> StarryResult<usize> {
        match self {
            SendFileDestination::Direct(file) => {
                super::memfd::memfd_checks_before_stream_write(file, buf.len() as u64)?;
                file.write(&mut buf)
            }
            SendFileDestination::Offset { file, user, pos } => {
                let bytes_written = file.write_at_with_options(
                    buf,
                    *pos,
                    WriteOptions {
                        append: WriteAppendMode::Disable,
                        sync: WriteSyncMode::None,
                    },
                )?;
                *pos += bytes_written as u64;
                user.vm_write(current, *pos)?;
                Ok(bytes_written)
            }
        }
    }
}

enum TransferMode {
    Sendfile,
    CopyFileRange,
    Splice { nonblock: bool },
}

fn do_send(
    current: &UserTaskRef,
    mut src: SendFileSource<'_>,
    mut dst: SendFileDestination,
    len: usize,
    mode: TransferMode,
) -> StarryResult<usize> {
    let mut buf = vec![0; 0x1000];
    let mut total_written = 0;
    let mut remaining = len;

    while remaining > 0 {
        if !src.has_data() {
            if total_written > 0 {
                break;
            }
            // splice(2) SPLICE_F_NONBLOCK: if the operation would block on the
            // source (e.g. an empty pipe) and nothing has been transferred yet,
            // fail with EAGAIN instead of blocking on the read below. Without
            // this flag the read blocks, matching Linux's default splice.
            if matches!(mode, TransferMode::Splice { nonblock: true }) {
                return Err(StarryError::WouldBlock);
            }
        }
        let to_read = buf.len().min(remaining);
        let chunk = &mut buf[..to_read];
        let progress = src.transfer_chunk(current, &mut dst, &mode, chunk, total_written > 0);
        let (bytes_read, bytes_written) = match progress {
            Ok((0, _)) => break,
            Ok(progress) => progress,
            // sendfile reports the accepted prefix even if a later chunk fails.
            // Preserve the other callers' existing error and writeback rules.
            Err(e)
                if total_written > 0
                    && (matches!(mode, TransferMode::Sendfile)
                        || matches!(e, StarryError::WouldBlock)) =>
            {
                break;
            }
            Err(e) => return Err(e),
        };
        // Advance source offset by bytes actually transferred (partial dst.write
        // must not skip unread source data).
        if let SendFileSource::Offset {
            position,
            writeback,
            ..
        } = &mut src
        {
            **position += bytes_written as u64;
            if let Some(user) = writeback {
                user.vm_write(current, **position)?;
            }
        }
        total_written += bytes_written;
        remaining -= bytes_written;

        if bytes_written < bytes_read {
            break;
        }
    }

    Ok(total_written)
}

pub fn sys_sendfile(
    current: &UserTaskRef,
    out_fd: c_int,
    in_fd: c_int,
    offset: *mut u64,
    len: usize,
) -> StarryResult<isize> {
    debug!(
        "sys_sendfile <= out_fd: {}, in_fd: {}, offset: {}, len: {}",
        out_fd,
        in_fd,
        !offset.is_null(),
        len
    );
    if offset.is_null() {
        return sendfile(current, out_fd, in_fd, None, len);
    }

    let mut position = offset.vm_read(current)?;
    let result = sendfile(current, out_fd, in_fd, Some(&mut position), len);
    // Linux copies the position out even when the operation failed. A copy
    // fault takes precedence over that result and leaves any data transferred.
    offset.vm_write(current, position)?;
    result
}

fn sendfile(
    current: &UserTaskRef,
    out_fd: c_int,
    in_fd: c_int,
    position: Option<&mut u64>,
    len: usize,
) -> StarryResult<isize> {
    let input = get_file_like(in_fd)?;
    let file = File::from_file_like(&input)?;
    file.inner().access(FileFlags::READ)?;
    if position
        .as_deref()
        .is_some_and(|position| *position > u32::MAX as u64)
    {
        return Err(StarryError::InvalidInput);
    }
    let src = match position {
        Some(position) => SendFileSource::Offset {
            file,
            position,
            writeback: None,
        },
        None if file.inner().location().node_type() == NodeType::RegularFile
            && file.inner().has_position() =>
        {
            SendFileSource::Implicit(file)
        }
        None => SendFileSource::Direct(input),
    };

    let output = get_file_like(out_fd)?;
    output.validate_write_access()?;
    // Pipe output follows the splice-to-pipe path, which accepts O_APPEND.
    if !output.is::<Pipe>() && output.append() {
        return Err(StarryError::InvalidInput);
    }

    let dst = SendFileDestination::Direct(output);

    do_send(current, src, dst, len, TransferMode::Sendfile).map(|n| n as _)
}

pub fn sys_copy_file_range(
    current: &UserTaskRef,
    fd_in: c_int,
    off_in: *mut u64,
    fd_out: c_int,
    off_out: *mut u64,
    len: usize,
    flags: u32,
) -> StarryResult<isize> {
    debug!(
        "sys_copy_file_range <= fd_in: {}, off_in: {}, fd_out: {}, off_out: {}, len: {}, flags: {}",
        fd_in,
        !off_in.is_null(),
        fd_out,
        !off_out.is_null(),
        len,
        flags
    );

    if flags != 0 {
        return Err(StarryError::InvalidInput);
    }

    if len > isize::MAX as usize {
        return Err(StarryError::from(Errno::EOVERFLOW));
    }

    let remap = |e| match e {
        StarryError::BadFileDescriptor | StarryError::IsADirectory => e,
        _ => StarryError::InvalidInput,
    };

    let fl_in = get_file_like(fd_in).map_err(remap)?;
    let file_in = File::from_file_like(&fl_in).map_err(remap)?;
    let fl_out = get_file_like(fd_out).map_err(remap)?;
    let file_out = File::from_file_like(&fl_out).map_err(remap)?;

    let meta_in = file_in.inner().location().metadata()?;
    let meta_out = file_out.inner().location().metadata()?;

    if meta_in.node_type == NodeType::Directory || meta_out.node_type == NodeType::Directory {
        return Err(StarryError::IsADirectory);
    }

    if meta_in.node_type != NodeType::RegularFile || meta_out.node_type != NodeType::RegularFile {
        return Err(StarryError::InvalidInput);
    }

    if file_out.inner().access(FileFlags::APPEND).is_ok() {
        return Err(StarryError::BadFileDescriptor);
    }

    let mut pos_in = if off_in.is_null() {
        file_in.inner().seek(SeekFrom::Current(0))?
    } else {
        off_in.vm_read(current)?
    };

    let pos_out = if off_out.is_null() {
        file_out.inner().seek(SeekFrom::Current(0))?
    } else {
        off_out.vm_read(current)?
    };

    if len > 0 && meta_in.device == meta_out.device && meta_in.inode == meta_out.inode {
        let copy_last = (len as u64)
            .checked_sub(1)
            .ok_or(StarryError::InvalidInput)?;

        let in_end = pos_in
            .checked_add(copy_last)
            .ok_or(StarryError::InvalidInput)?;

        let out_end = pos_out
            .checked_add(copy_last)
            .ok_or(StarryError::InvalidInput)?;

        if in_end >= pos_out && pos_in <= out_end {
            return Err(StarryError::InvalidInput);
        }
    }

    let src: SendFileSource = if !off_in.is_null() {
        SendFileSource::Offset {
            file: file_in,
            position: &mut pos_in,
            writeback: Some(off_in),
        }
    } else {
        SendFileSource::Implicit(file_in)
    };

    let dst: SendFileDestination = if !off_out.is_null() {
        send_offset_out(&fl_out, off_out, pos_out)?
    } else {
        SendFileDestination::Direct(fl_out)
    };

    do_send(current, src, dst, len, TransferMode::CopyFileRange).map(|n: usize| n as isize)
}

pub fn sys_splice(
    current: &UserTaskRef,
    fd_in: c_int,
    off_in: *mut i64,
    fd_out: c_int,
    off_out: *mut i64,
    len: usize,
    flags: u32,
) -> StarryResult<isize> {
    debug!(
        "sys_splice <= fd_in: {}, off_in: {}, fd_out: {}, off_out: {}, len: {}, flags: {}",
        fd_in,
        !off_in.is_null(),
        fd_out,
        !off_out.is_null(),
        len,
        flags
    );

    if len == 0 {
        return Ok(0);
    }

    const SPLICE_F_MOVE: u32 = 0x01;
    const SPLICE_F_NONBLOCK: u32 = 0x02;
    const SPLICE_F_MORE: u32 = 0x04;
    const SPLICE_F_GIFT: u32 = 0x08;
    const SPLICE_F_ALL: u32 = SPLICE_F_MOVE | SPLICE_F_NONBLOCK | SPLICE_F_MORE | SPLICE_F_GIFT;

    // 1. 检查 flags。未知 flag 返回 EINVAL。
    if flags & !SPLICE_F_ALL != 0 {
        return Err(StarryError::InvalidInput);
    }

    // 2. 防止最终 usize -> isize 溢出。
    if len > isize::MAX as usize {
        return Err(StarryError::InvalidInput);
    }

    // 3. 每个描述符只查表一次，先识别 pipe。
    let in_like = get_file_like(fd_in);
    let out_like = get_file_like(fd_out);
    let in_pipe: Option<Arc<Pipe>> = in_like
        .as_ref()
        .ok()
        .and_then(|file_like| Arc::clone(file_like).downcast_arc::<Pipe>().ok());
    let out_pipe: Option<Arc<Pipe>> = out_like
        .as_ref()
        .ok()
        .and_then(|file_like| Arc::clone(file_like).downcast_arc::<Pipe>().ok());

    // 如果不是 pipe，先确认它至少是合法 file_like。
    // 这样 bad fd 会优先返回 EBADF，而不是被下面的 no-pipe 误判成 EINVAL。
    let in_file = if in_pipe.is_none() {
        Some(Arc::clone(
            in_like
                .as_ref()
                .map_err(|_| StarryError::BadFileDescriptor)?,
        ))
    } else {
        None
    };

    let out_file = if out_pipe.is_none() {
        Some(Arc::clone(
            out_like
                .as_ref()
                .map_err(|_| StarryError::BadFileDescriptor)?,
        ))
    } else {
        None
    };
    // splice 要求至少一端是 pipe。
    if in_pipe.is_none() && out_pipe.is_none() {
        return Err(StarryError::InvalidInput);
    }

    // 4. pipe 对应的 offset 必须是 NULL，否则返回 ESPIPE。
    if in_pipe.is_some() && !off_in.is_null() {
        return Err(StarryError::from(Errno::ESPIPE));
    }

    if out_pipe.is_some() && !off_out.is_null() {
        return Err(StarryError::from(Errno::ESPIPE));
    }

    // 5. 检查 pipe 方向。
    match &in_pipe {
        Some(pipe) if !pipe.is_read() => return Err(StarryError::BadFileDescriptor),
        _ => {}
    }

    match &out_pipe {
        Some(pipe) if !pipe.is_write() => return Err(StarryError::BadFileDescriptor),
        _ => {}
    }

    // 6. 同一个 pipe 不能同时作为输入和输出。
    match (&in_pipe, &out_pipe) {
        (Some(src), Some(dst)) if src.shares_buffer(dst) => {
            return Err(StarryError::InvalidInput);
        }
        _ => {}
    }

    // 7. 读取 off_in。到这里时，如果 off_in 非空，fd_in 一定不是 pipe
    let mut in_pos = if !off_in.is_null() {
        let pos = off_in.vm_read(current)?;
        if pos < 0 {
            return Err(StarryError::InvalidInput);
        }
        Some(pos as u64)
    } else {
        None
    };

    // 8. 读取 off_out。
    // 到这里时，如果 off_out 非空，fd_out 一定不是 pipe。
    let out_pos = if !off_out.is_null() {
        let pos = off_out.vm_read(current)?;
        if pos < 0 {
            return Err(StarryError::InvalidInput);
        }
        Some(pos as u64)
    } else {
        None
    };

    // 9. 输出目标不能是 O_APPEND。注意要覆盖 off_out 为 NULL 和非 NULL 两种情况。
    if let Some(file_like) = &out_file
        && let Ok(file) = File::from_file_like(file_like)
        && file.inner().access(FileFlags::APPEND).is_ok()
    {
        return Err(StarryError::InvalidInput);
    }

    if let Some(out) = &out_file {
        out.validate_write_access()?;
        memfd_checks_before_stream_write(out, len as u64)?;
    }

    let src = if let Some(position) = in_pos.as_mut() {
        let file = in_file.as_ref().ok_or(StarryError::BadFileDescriptor)?;
        SendFileSource::Offset {
            file: File::from_file_like(file)?,
            position,
            writeback: Some(off_in.cast()),
        }
    } else if let Some(input) = in_file {
        if let Ok(file) = File::from_file_like(&input)
            && file.inner().location().node_type() == NodeType::RegularFile
            && file.inner().has_position()
        {
            SendFileSource::Implicit(file)
        } else {
            SendFileSource::Direct(input)
        }
    } else {
        SendFileSource::Pipe(in_pipe.ok_or(StarryError::BadFileDescriptor)?)
    };
    let dst = if let Some(pos) = out_pos {
        let out = out_file.as_ref().ok_or(StarryError::BadFileDescriptor)?;
        send_offset_out(out, off_out.cast(), pos)?
    } else if let Some(out) = out_file {
        SendFileDestination::Direct(out)
    } else {
        SendFileDestination::Direct(out_pipe.ok_or(StarryError::BadFileDescriptor)?)
    };

    let n = do_send(
        current,
        src,
        dst,
        len,
        TransferMode::Splice {
            nonblock: flags & SPLICE_F_NONBLOCK != 0,
        },
    )?;

    isize::try_from(n).map_err(|_| StarryError::InvalidInput)
}

#[cfg(all(test, not(axtest)))]
fn io_rwf_flags_validation_rules_hold_for_test() -> bool {
    // NOWAIT and unknown bits are EOPNOTSUPP; APPEND|NOAPPEND together is
    // EINVAL; the remaining flags are accepted.
    let noop = RWF_HIPRI | RWF_DSYNC | RWF_SYNC;
    validate_rwf_flags(0).is_ok()
        && validate_rwf_flags(noop).is_ok()
        && validate_rwf_flags(noop | RWF_APPEND).is_ok()
        && validate_rwf_flags(noop | RWF_NOAPPEND).is_ok()
        && validate_rwf_flags(RWF_APPEND | RWF_NOAPPEND).is_err()
        && validate_rwf_flags(RWF_NOWAIT).is_err()
        && validate_rwf_flags(noop | RWF_NOWAIT).is_err()
        && validate_rwf_flags(u32::MAX).is_err()
        // No explicit RWF flag leaves the O_APPEND decision to the writer.
        && write_options_from_rwf(0).append == WriteAppendMode::Inherit
        && write_options_from_rwf(RWF_APPEND).append == WriteAppendMode::Force
        && write_options_from_rwf(RWF_NOAPPEND).append == WriteAppendMode::Disable
        && write_options_from_rwf(RWF_DSYNC).sync == WriteSyncMode::Data
        && write_options_from_rwf(RWF_SYNC | RWF_DSYNC).sync == WriteSyncMode::Full
}

#[cfg(all(test, not(axtest)))]
fn io_offset_from_hilo_rules_hold_for_test() -> bool {
    // Test offset_from_hilo function
    // On 64-bit, offset_from_hilo should return pos_l directly
    let result = offset_from_hilo(1000, 0);
    assert!(result == 1000);

    let neg_result = offset_from_hilo(-1, 0);
    assert!(neg_result == -1);

    true
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn io_rwf_flags_validation_rules_hold() {
        assert!(super::io_rwf_flags_validation_rules_hold_for_test());
    }

    #[test]
    fn io_offset_from_hilo_rules_hold() {
        assert!(super::io_offset_from_hilo_rules_hold_for_test());
    }
}
