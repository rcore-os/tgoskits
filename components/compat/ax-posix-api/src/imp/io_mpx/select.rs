use core::ffi::c_int;

use ax_time::monotonic_time;
use axpoll::IoEvents;

use super::{normal_events, temporary};
use crate::{PosixError, ctypes, imp::fd_ops::get_file_like};

const FD_SETSIZE: usize = 1024;
const BITS_PER_USIZE: usize = usize::BITS as usize;
const FD_SETSIZE_USIZES: usize = FD_SETSIZE.div_ceil(BITS_PER_USIZE);

const READ: IoEvents = IoEvents::IN
    .union(IoEvents::RDNORM)
    .union(IoEvents::RDBAND)
    .union(IoEvents::ERR)
    .union(IoEvents::HUP);
const WRITE: IoEvents = IoEvents::OUT
    .union(IoEvents::WRNORM)
    .union(IoEvents::WRBAND)
    .union(IoEvents::ERR);

/// Monitor multiple file descriptors, waiting until one or more of the file descriptors become "ready" for some class of I/O operation
pub unsafe fn sys_select(
    nfds: c_int,
    readfds: *mut ctypes::fd_set,
    writefds: *mut ctypes::fd_set,
    exceptfds: *mut ctypes::fd_set,
    timeout: *mut ctypes::timeval,
) -> c_int {
    debug!(
        "sys_select <= {} {:#x} {:#x} {:#x}",
        nfds, readfds as usize, writefds as usize, exceptfds as usize
    );
    syscall_body!(sys_select, {
        if nfds < 0 {
            return Err(PosixError::EINVAL);
        }
        let nfds = (nfds as usize).min(FD_SETSIZE);
        let deadline = unsafe { timeout.as_ref().map(|t| monotonic_time() + (*t).into()) };
        let sets = [readfds, writefds, exceptfds];
        let mut requested = [[0usize; FD_SETSIZE_USIZES]; 3];
        let words = nfds.div_ceil(BITS_PER_USIZE);
        for (saved, ptr) in requested.iter_mut().zip(sets) {
            if let Some(set) = unsafe { ptr.as_mut() } {
                for (dst, src) in saved.iter_mut().zip(&mut set.fds_bits[..words]) {
                    *dst = *src as usize;
                    *src = 0;
                }
            }
        }

        temporary::wait(deadline, |q| {
            let mut count = 0;
            let classes = [READ, WRITE, IoEvents::PRI];
            let mut report = |fd: usize, ready: IoEvents| {
                let word = fd / BITS_PER_USIZE;
                let bit = 1usize << (fd % BITS_PER_USIZE);
                let mut n = 0usize;
                for i in 0..3 {
                    if requested[i][word] & bit != 0 && ready.intersects(classes[i]) {
                        // A requested bit implies the corresponding set is non-null.
                        unsafe { (*sets[i]).fds_bits[word] |= bit as core::ffi::c_ulong };
                        n += 1;
                    }
                }
                n
            };
            for fd in 0..nfds {
                let word = fd / BITS_PER_USIZE;
                let bit = 1usize << (fd % BITS_PER_USIZE);
                let mut mask = IoEvents::empty();
                for i in 0..3 {
                    if requested[i][word] & bit != 0 {
                        mask |= classes[i];
                    }
                }
                if !mask.is_empty() {
                    let file = get_file_like(fd as c_int)?;
                    let ready = q
                        .with_interests(normal_events(mask), |q| normal_events(file.poll_ready(q)))
                        & mask;
                    if !ready.is_empty() {
                        q.stop_registering();
                    }
                    count += report(fd, ready);
                }
            }
            Ok(count)
        })
    })
}
