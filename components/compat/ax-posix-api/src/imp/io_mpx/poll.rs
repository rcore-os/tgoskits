use core::ffi::c_int;

use ax_time::monotonic_time;
use axpoll::IoEvents;

use super::temporary::InterestSet;
use crate::{PosixError, ctypes, imp::fd_ops::get_file_like};

/// Poll file descriptors for I/O readiness (POSIX `poll` semantics).
///
/// Returns the number of ready descriptors on success, 0 on timeout,
/// or a negative errno value on error.
pub fn sys_poll(fds: *mut ctypes::pollfd, nfds: ctypes::nfds_t, timeout: c_int) -> c_int {
    debug!(
        "sys_poll <= fds:{:#x} nfds:{} timeout:{}",
        fds as usize, nfds, timeout
    );
    syscall_body!(sys_poll, {
        if fds.is_null() && nfds > 0 {
            return Err(PosixError::EFAULT);
        }

        let fds_slice = if nfds > 0 {
            unsafe { core::slice::from_raw_parts_mut(fds, nfds as _) }
        } else {
            &mut []
        };

        let deadline = (timeout >= 0)
            .then(|| monotonic_time() + core::time::Duration::from_millis(timeout as u64));
        let mut interests = InterestSet::new(deadline);
        let mut count = 0;
        for (index, pfd) in fds_slice.iter_mut().enumerate() {
            pfd.revents = 0;
            if pfd.fd < 0 {
                continue;
            }
            let mask =
                IoEvents::from_bits_truncate(pfd.events as u16 as u32) | IoEvents::ALWAYS_POLL;
            let ready = match get_file_like(pfd.fd) {
                Ok(file) => interests.observe(index, file, mask, count == 0)?,
                Err(_) => IoEvents::NVAL,
            };
            pfd.revents = ready.bits() as i16;
            count += usize::from(!ready.is_empty());
        }
        if count != 0 {
            return Ok(count);
        }
        interests.wait(|index, ready| {
            fds_slice[index].revents = ready.bits() as i16;
            1
        })
    })
}
