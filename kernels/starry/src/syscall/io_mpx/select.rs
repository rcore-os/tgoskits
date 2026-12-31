use alloc::vec::Vec;
#[cfg(target_arch = "x86_64")]
use core::time::Duration;

use axpoll::IoEvents;
use linux_raw_sys::general::*;

use super::{Timeout, poll_fd, read_mask, wait_for_fds};
use crate::{
    StarryError, StarryResult,
    file::current_fd_table,
    mm::{UserConstPtr, UserPtr, vm_read_slice, vm_write_slice},
    task::{UserTaskRef, with_blocked_signals},
};

#[repr(C)]
#[derive(Clone, Copy, bytemuck::AnyBitPattern)]
pub struct SignalSetWithSize {
    set: usize,
    sigsetsize: usize,
}

type SetPtr = UserPtr<__kernel_fd_set>;
const BITS: usize = usize::BITS as usize;

#[cfg(target_arch = "x86_64")]
pub fn sys_select(
    current: &UserTaskRef,
    nfds: u32,
    readfds: SetPtr,
    writefds: SetPtr,
    exceptfds: SetPtr,
    timeout: UserConstPtr<timeval>,
) -> StarryResult<isize> {
    let duration = if timeout.is_null() {
        None
    } else {
        // SAFETY: timeval contains only signed integers.
        let tv = unsafe { timeout.read_abi(current)? };
        if tv.tv_sec < 0 || tv.tv_usec < 0 {
            return Err(StarryError::InvalidInput);
        }
        // Linux accepts excess microseconds and carries them into tv_sec.
        let seconds = tv
            .tv_sec
            .checked_add(tv.tv_usec / 1_000_000)
            .ok_or(StarryError::InvalidInput)?;
        Some(Duration::new(
            seconds as u64,
            (tv.tv_usec % 1_000_000) as u32 * 1000,
        ))
    };
    let wait = Timeout::new(duration);
    let result = do_select(current, nfds, [readfds, writefds, exceptfds], wait);
    wait.finish(current, timeout.as_ptr().addr(), true);
    result
}

pub fn sys_pselect6(
    current: &UserTaskRef,
    nfds: u32,
    readfds: SetPtr,
    writefds: SetPtr,
    exceptfds: SetPtr,
    timeout: UserConstPtr<timespec>,
    sigmask: UserConstPtr<SignalSetWithSize>,
) -> StarryResult<isize> {
    let args = if sigmask.is_null() {
        None
    } else {
        // SAFETY: the packed syscall arguments are two machine words.
        Some(unsafe { sigmask.read_abi(current)? })
    };
    let wait = Timeout::read(current, timeout)?;
    let mask = match args {
        Some(args) => read_mask(current, args.set.into(), args.sigsetsize)?,
        None => None,
    };
    let result = with_blocked_signals(mask, || {
        do_select(current, nfds, [readfds, writefds, exceptfds], wait)
    });
    wait.finish(current, timeout.as_ptr().addr(), false);
    result
}

fn do_select(
    current: &UserTaskRef,
    nfds: u32,
    pointers: [SetPtr; 3],
    timeout: Timeout,
) -> StarryResult<isize> {
    if nfds > i32::MAX as u32 {
        return Err(StarryError::InvalidInput);
    }
    let nfds = (nfds as usize).min(current_fd_table().read().capacity());
    let words = nfds.div_ceil(BITS);
    let mut sets = Vec::<usize>::new();
    sets.try_reserve_exact(6 * words)
        .map_err(|_| StarryError::NoMemory)?;
    sets.resize(6 * words, 0);
    let (input, output) = sets.split_at_mut(3 * words);
    if words != 0 {
        for (ptr, set) in pointers.iter().zip(input.chunks_exact_mut(words)) {
            if !ptr.is_null() {
                // SAFETY: every copied bit pattern is a valid usize.
                let dst =
                    unsafe { core::slice::from_raw_parts_mut(set.as_mut_ptr().cast(), words) };
                vm_read_slice::<usize>(current, ptr.as_ptr().cast(), dst)?;
                set[words - 1] &= usize::MAX >> (words * BITS - nfds);
            }
        }
    }

    // Validate before polling; never hold the table lock across a file callback.
    {
        let owner = current_fd_table();
        let table = owner.read();
        if selected_fds(input, words).any(|fd| table.get(fd).is_none()) {
            return Err(StarryError::BadFileDescriptor);
        }
    }
    let masks = [
        IoEvents::IN
            | IoEvents::RDNORM
            | IoEvents::RDBAND
            | IoEvents::HUP
            | IoEvents::ERR
            | IoEvents::NVAL,
        IoEvents::OUT | IoEvents::WRNORM | IoEvents::WRBAND | IoEvents::ERR | IoEvents::NVAL,
        IoEvents::PRI | IoEvents::NVAL,
    ];
    let count = wait_for_fds(current, timeout, |files| {
        output.fill(0);
        let mut count = 0;
        for fd in selected_fds(input, words) {
            let bit = 1usize << (fd % BITS);
            let offsets = [fd / BITS, words + fd / BITS, 2 * words + fd / BITS];
            let mut interest = IoEvents::empty();
            for (offset, mask) in offsets.into_iter().zip(masks) {
                if input[offset] & bit != 0 {
                    interest |= mask;
                }
            }
            // O_PATH passes the open-fd bitmap check but select_poll_one
            // returns NVAL, which satisfies each requested set.
            let ready = poll_fd(files, fd as i32, interest)
                .unwrap_or(IoEvents::NVAL);
            for (offset, mask) in offsets.into_iter().zip(masks) {
                if input[offset] & bit != 0 && ready.intersects(mask) {
                    files.stop_registering();
                    output[offset] |= bit;
                    count += 1;
                }
            }
        }
        count
    })?;
    if words != 0 {
        for (ptr, set) in pointers.iter().zip(output.chunks_exact(words)) {
            if !ptr.is_null() {
                vm_write_slice(current, ptr.as_ptr().cast(), set)?;
            }
        }
    }
    Ok(count)
}

fn selected_fds(input: &[usize], words: usize) -> impl Iterator<Item = usize> + '_ {
    (0..words).flat_map(move |word| {
        let mut bits = input[word] | input[words + word] | input[2 * words + word];
        core::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let fd = word * BITS + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            Some(fd)
        })
    })
}
