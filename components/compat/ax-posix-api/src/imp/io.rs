use core::ffi::{c_int, c_void};

#[cfg(not(feature = "fd"))]
use ax_io::prelude::*;

#[cfg(feature = "fd")]
use crate::imp::fd_ops::get_file_like;
use crate::{PosixError, PosixResult, ctypes};

/// Read data from the file indicated by `fd`.
///
/// Return the read size if success.
pub fn sys_read(fd: c_int, buf: *mut c_void, count: usize) -> ctypes::ssize_t {
    debug!("sys_read <= {} {:#x} {}", fd, buf as usize, count);
    syscall_body!(sys_read, {
        if buf.is_null() {
            return Err(PosixError::EFAULT);
        }
        let dst = unsafe { core::slice::from_raw_parts_mut(buf as *mut u8, count) };
        #[cfg(feature = "fd")]
        {
            Ok(get_file_like(fd)?.read(dst)? as ctypes::ssize_t)
        }
        #[cfg(not(feature = "fd"))]
        match fd {
            0 => Ok(super::stdio::stdin().read(dst)? as ctypes::ssize_t),
            1 | 2 => Err(PosixError::EPERM),
            _ => Err(PosixError::EBADF),
        }
    })
}

/// Write data to the file indicated by `fd`.
///
/// Return the written size if success.
pub fn sys_write(fd: c_int, buf: *const c_void, count: usize) -> ctypes::ssize_t {
    debug!("sys_write <= {} {:#x} {}", fd, buf as usize, count);
    syscall_body!(sys_write, write_impl(buf, count, writer(fd)))
}

/// Write a vector.
pub unsafe fn sys_writev(fd: c_int, iov: *const ctypes::iovec, iocnt: c_int) -> ctypes::ssize_t {
    debug!("sys_writev <= fd: {fd}");
    syscall_body!(sys_writev, {
        if !(0..=1024).contains(&iocnt) {
            return Err(PosixError::EINVAL);
        }

        let iovs = unsafe { core::slice::from_raw_parts(iov, iocnt as usize) };
        let write = writer(fd);
        let mut ret = 0;
        for iov in iovs.iter() {
            if iov.iov_len == 0 {
                continue;
            }
            let result = write_impl(iov.iov_base, iov.iov_len, &write)?;
            if result < 0 {
                return Ok(result);
            }
            ret += result;

            if result < iov.iov_len as isize {
                break;
            }
        }

        Ok(ret)
    })
}

fn write_impl(
    buf: *const c_void,
    count: usize,
    write: impl FnOnce(&[u8]) -> PosixResult<usize>,
) -> PosixResult<ctypes::ssize_t> {
    if buf.is_null() {
        return Err(PosixError::EFAULT);
    }
    // SAFETY: the write ABI supplies a readable byte range for each segment,
    // borrowed immutably only for the synchronous write.
    let src = unsafe { core::slice::from_raw_parts(buf.cast::<u8>(), count) };
    Ok(write(src)? as ctypes::ssize_t)
}

// Resolve the descriptor on the first valid segment, then retain that open
// file across the whole writev, even if a concurrent dup2 reuses the slot.
fn writer(fd: c_int) -> impl Fn(&[u8]) -> PosixResult<usize> {
    #[cfg(feature = "fd")]
    let file = core::cell::LazyCell::new(move || get_file_like(fd));

    move |src| {
        #[cfg(feature = "fd")]
        {
            file.as_ref().map_err(|error| *error)?.write(src)
        }
        #[cfg(not(feature = "fd"))]
        match fd {
            0 => Err(PosixError::EPERM),
            1 | 2 => Ok(super::stdio::stdout().write(src)?),
            _ => Err(PosixError::EBADF),
        }
    }
}
