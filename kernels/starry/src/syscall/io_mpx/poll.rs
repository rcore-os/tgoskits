use alloc::vec::Vec;
use core::mem::{MaybeUninit, offset_of};
#[cfg(target_arch = "x86_64")]
use core::time::Duration;

use axpoll::IoEvents;
use linux_raw_sys::general::{POLLNVAL, RLIMIT_NOFILE, pollfd, timespec};

use super::{Timeout, poll_fd, read_mask, wait_for_fds};
use crate::{
    StarryError, StarryResult,
    mm::{UserConstPtr, UserPtr, vm_read_slice, vm_write_slice},
    signal::SignalSet,
    task::{UserTaskRef, with_blocked_signals},
};

#[cfg(target_arch = "x86_64")]
pub fn sys_poll(
    current: &UserTaskRef,
    fds: UserPtr<pollfd>,
    nfds: u32,
    timeout: i32,
) -> StarryResult<isize> {
    let duration = (timeout >= 0).then(|| Duration::from_millis(timeout as u64));
    do_poll(current, fds, nfds as usize, Timeout::new(duration))
}

pub fn sys_ppoll(
    current: &UserTaskRef,
    fds: UserPtr<pollfd>,
    nfds: u32,
    timeout: UserConstPtr<timespec>,
    sigmask: UserConstPtr<SignalSet>,
    sigsetsize: usize,
) -> StarryResult<isize> {
    let wait = Timeout::read(current, timeout)?;
    let mask = read_mask(current, sigmask, sigsetsize)?;
    let result = with_blocked_signals(mask, || do_poll(current, fds, nfds as usize, wait));
    wait.finish(current, timeout.as_ptr().addr(), false);
    result
}

fn do_poll(
    current: &UserTaskRef,
    fds: UserPtr<pollfd>,
    nfds: usize,
    timeout: Timeout,
) -> StarryResult<isize> {
    let nofile = current.as_thread().proc_data.rlimit_current(RLIMIT_NOFILE);
    if !nfds_within_limit(nfds, nofile) {
        return Err(StarryError::InvalidInput);
    }
    let mut entries = Vec::<pollfd>::new();
    if nfds != 0 {
        entries
            .try_reserve_exact(nfds)
            .map_err(|_| StarryError::NoMemory)?;
        let buf: &mut [MaybeUninit<pollfd>] = &mut entries.spare_capacity_mut()[..nfds];
        vm_read_slice(current, fds.as_ptr(), buf)?;
        // SAFETY: all nfds entries were copied and contain only integer fields.
        unsafe { entries.set_len(nfds) };
    }
    let result = wait_for_fds(current, timeout, |files| {
        let mut count = 0;
        for entry in &mut entries {
            entry.revents = if entry.fd < 0 {
                0
            } else {
                let interest = IoEvents::from_bits_truncate(u32::from(entry.events as u16));
                match poll_fd(files, entry.fd, interest | IoEvents::ALWAYS_POLL) {
                    Some(ready) => mask_poll_revents(ready, interest).bits() as _,
                    None => POLLNVAL as _,
                }
            };
            if entry.revents != 0 {
                files.stop_registering();
                count += 1;
            }
        }
        count
    });
    // Even on EINTR, copy only revents. A fault takes precedence over EINTR.
    for (index, entry) in entries.iter().enumerate() {
        let ptr = fds
            .as_ptr()
            .wrapping_add(index)
            .cast::<u8>()
            .wrapping_add(offset_of!(pollfd, revents))
            .cast();
        vm_write_slice(current, ptr, core::slice::from_ref(&entry.revents))?;
    }
    result
}

fn nfds_within_limit(nfds: usize, nofile: u64) -> bool {
    nfds as u64 <= nofile
}

fn mask_poll_revents(ready: IoEvents, requested: IoEvents) -> IoEvents {
    ready & (requested | IoEvents::ALWAYS_POLL)
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::{boxed::Box, sync::Arc, task::Wake};
    use core::{
        cell::RefCell,
        future::Future,
        sync::atomic::{AtomicBool, Ordering},
        task::{Context, Waker},
    };

    use axpoll::{IoEvents, Query, Readiness, Source};

    use super::{mask_poll_revents, nfds_within_limit};

    #[test]
    fn poll_accepts_exactly_the_descriptor_limit() {
        assert!(nfds_within_limit(0, 0));
        assert!(nfds_within_limit(1024, 1024));
        assert!(!nfds_within_limit(1025, 1024));
    }

    #[test]
    fn peer_half_close_is_opt_in_even_alongside_an_unrequested_error() {
        let ready = IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP | IoEvents::ERR;
        assert_eq!(
            mask_poll_revents(ready | IoEvents::HUP, IoEvents::empty()),
            IoEvents::ERR | IoEvents::HUP
        );
        assert_eq!(
            mask_poll_revents(ready, IoEvents::IN | IoEvents::OUT),
            IoEvents::IN | IoEvents::OUT | IoEvents::ERR
        );
        assert_eq!(
            mask_poll_revents(ready, IoEvents::IN | IoEvents::RDHUP),
            IoEvents::IN | IoEvents::RDHUP | IoEvents::ERR
        );
    }

    #[test]
    fn only_registered_files_survive_close_until_their_waiter_detaches() {
        let slot = RefCell::new(Some(Arc::new(Endpoint(Source::new()))));
        let filtered = RefCell::new(Some(Arc::new(Endpoint(Source::new()))));
        let first = Arc::downgrade(slot.borrow().as_ref().unwrap());
        let unwatched = Arc::downgrade(filtered.borrow().as_ref().unwrap());
        let mut wait = Box::pin(axpoll::FileScan::<Endpoint>::wait(|files| {
            if let Some(file) = slot.borrow().clone() {
                files.poll_file(file, IoEvents::IN);
            }
            if let Some(file) = filtered.borrow().clone() {
                files.poll_file(file, IoEvents::OUT);
            }
            core::task::Poll::<()>::Pending
        }));
        let old = Arc::new(WakeFlag::default());
        let new = Arc::new(WakeFlag::default());
        let old_waker = Waker::from(old.clone());
        let new_waker = Waker::from(new.clone());
        let mut cx = Context::from_waker(&old_waker);
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        drop(filtered.take());
        assert!(unwatched.upgrade().is_none());

        // Replace the slot. A probe sees its new owner without retiring the old lease.
        let replacement = Arc::new(Endpoint(Source::new()));
        let second = Arc::downgrade(&replacement);
        drop(slot.replace(Some(replacement)));
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        assert!(first.upgrade().is_some());
        assert!(
            wait.as_mut()
                .poll(&mut Context::from_waker(&new_waker))
                .is_pending()
        );
        assert!(first.upgrade().is_none());
        assert!(!old.0.load(Ordering::Relaxed));

        drop(slot.take());
        assert!(second.upgrade().is_some());
        drop(wait);
        assert!(second.upgrade().is_none());
        assert!(!new.0.load(Ordering::Relaxed));
    }

    struct Endpoint(Source);

    impl Readiness for Endpoint {
        fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
            q.watch(&self.0, IoEvents::IN);
            IoEvents::empty()
        }
    }

    impl Drop for Endpoint {
        fn drop(&mut self) {
            // A release before unsubscribe would still reach the previous waker.
            self.0.notify_all(IoEvents::IN);
        }
    }

    #[derive(Default)]
    struct WakeFlag(AtomicBool);

    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}
